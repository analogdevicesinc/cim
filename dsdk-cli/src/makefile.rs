// Copyright (c) 2026 Analog Devices, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::init_cmd::{compile_match_regex, filtered_sdk_config_for_makefile, parse_group_list};
use dsdk_cli::workspace::{
    load_config_with_extends, require_workspace_config, WorkspaceMarker, WORKSPACE_MARKER_FILE,
};
use dsdk_cli::{config, messages, vscode_tasks_manager};

const WORKSPACE_VARIABLE: &str = "WORKSPACE := $(abspath $(dir $(lastword $(MAKEFILE_LIST))))";

/// Generate a Makefile from the SDK configuration
pub(crate) fn handle_makefile_command(
    no_dividers: bool,
    include_group: Option<String>,
    exclude_group: Option<String>,
) {
    let (workspace_path, config_path) = match require_workspace_config() {
        Ok(paths) => paths,
        Err(e) => {
            messages::error(&e);
            return;
        }
    };

    let output_path = workspace_path.join("Makefile");

    let mut sdk_config = match load_config_with_extends(&config_path) {
        Ok(config) => config,
        Err(e) => {
            messages::error(&format!("Error loading config: {}", e));
            return;
        }
    };

    // Resolve effective no_dividers: CLI flag overrides user config
    let mut effective_no_dividers = false;

    // Load and apply user config overrides if present
    match config::UserConfig::load() {
        Ok(Some(user_config)) => {
            user_config.apply_to_sdk_config(&mut sdk_config, false);
            if let Some(config_no_dividers) = user_config.build.no_dividers {
                effective_no_dividers = config_no_dividers;
            }
        }
        Ok(None) => {}
        Err(e) => {
            messages::error(&format!("Warning: Failed to load user config: {}", e));
        }
    }

    // CLI --no-dividers always wins
    if no_dividers {
        effective_no_dividers = true;
    }

    // Read the marker written by `cim init`/`cim update` once.
    let marker_path = workspace_path.join(WORKSPACE_MARKER_FILE);
    let marker = std::fs::read_to_string(&marker_path)
        .ok()
        .and_then(|content| noyalib::from_str::<WorkspaceMarker>(&content).ok());

    // Determine group selection: CLI flags take precedence over the group
    // selection stored in the marker.
    let (effective_include_groups, effective_exclude_groups): (Option<String>, Option<String>) =
        if include_group.is_some() || exclude_group.is_some() {
            (include_group, exclude_group)
        } else {
            (
                marker.as_ref().and_then(|m| m.include_groups.clone()),
                marker.as_ref().and_then(|m| m.exclude_groups.clone()),
            )
        };

    // The --match pattern is only stored in the marker. An invalid pattern
    // is a warning, not an error.
    let match_regex = marker
        .as_ref()
        .and_then(|m| m.match_pattern.as_deref())
        .and_then(|pattern| match compile_match_regex(pattern) {
            Ok(regex) => Some(regex),
            Err(e) => {
                messages::error(&format!(
                    "Warning: ignoring stored match pattern '{}': {}",
                    pattern, e
                ));
                None
            }
        });

    let include_groups = effective_include_groups
        .as_deref()
        .map(parse_group_list)
        .unwrap_or_default();
    let exclude_groups = effective_exclude_groups
        .as_deref()
        .map(parse_group_list)
        .unwrap_or_default();

    let makefile_sdk_config = filtered_sdk_config_for_makefile(
        &sdk_config,
        &match_regex,
        &include_groups,
        &exclude_groups,
    );

    let dividers = !effective_no_dividers;
    let makefile = generate_makefile_content(&makefile_sdk_config, dividers, Some(&workspace_path));

    match std::fs::write(&output_path, makefile) {
        Ok(_) => messages::success(&format!("Makefile written to {}", output_path.display())),
        Err(e) => messages::error(&format!("Failed to write Makefile: {}", e)),
    }

    // NEW: Generate VS Code tasks.json
    if let Err(e) = vscode_tasks_manager::generate_tasks_json(&workspace_path, &output_path) {
        messages::info(&format!("Could not generate VS Code tasks.json: {}", e));
    }
}

/// Generate a section divider comment banner for a Makefile
fn makefile_divider(title: &str) -> String {
    format!(
        "################################################################################\n\
         # {}\n\
         ################################################################################\n",
        title
    )
}

/// Resolve the `build_folder` value from sdk.yml to an absolute `PathBuf`
/// suitable for probing the file system.
///
/// The raw string may contain:
/// - `${{ WORKSPACE }}` — expanded to the actual workspace path.
/// - Host env-var references (`$HOME`, `~/`, `${VAR}`, `%VAR%`) — expanded
///   by [`dsdk_cli::workspace::expand_env_vars`].
/// - An absolute path — used directly.
/// - A plain relative path — joined with `workspace_path`.
fn resolve_build_folder_for_check(
    workspace_path: &std::path::Path,
    raw: &str,
) -> std::path::PathBuf {
    // Inject WORKSPACE so that ${{ WORKSPACE }} expands to the real path.
    let mut ctx = std::collections::HashMap::new();
    ctx.insert(
        "WORKSPACE".to_string(),
        workspace_path.to_string_lossy().to_string(),
    );
    let expanded = dsdk_cli::workspace::expand_manifest_vars(raw, &ctx);
    let expanded = dsdk_cli::workspace::expand_env_vars(&expanded);
    let path = std::path::PathBuf::from(&expanded);
    if path.is_absolute() {
        path
    } else {
        workspace_path.join(path)
    }
}

/// Discover the `<name>.mk` fragment for each git in the config.
///
/// `folders` are the fragment folders in search order, the one that wins
/// first (see [`config::fragment_folders`]; that is the reverse of the
/// `build_folder:` list, whose later entry wins). For each git, the first
/// folder here that has `<name>.mk` provides it. Each folder may be:
/// - A plain relative path (`"mk-files"`) — resolved relative to the workspace.
/// - An absolute path (`"/opt/sdk/fragments"`) — used directly.
/// - A manifest-variable reference (`"${{ WORKSPACE }}/mk-files"`) — the
///   `${{ WORKSPACE }}` token is expanded to the actual workspace path for the
///   file-system check.  The raw string (with the token still present) is
///   returned in the include paths so that [`render_command_for_makefile`] can
///   later convert it to `$(WORKSPACE)/mk-files/<name>.mk` in the Makefile.
///
/// Returns a list of include-path strings (`<folder>/<name>.mk`) for each git
/// whose corresponding fragment exists on disk.
///
/// `exclude` is the list of repository names whose fragments should be
/// suppressed.  An empty slice means no suppression.
fn discover_git_mk_files(
    workspace_path: &std::path::Path,
    gits: &[config::GitConfig],
    folders: &[String],
    exclude: &[String],
) -> Vec<String> {
    gits.iter()
        .filter(|git| !exclude.iter().any(|n| n == &git.name))
        .filter_map(|git| {
            let candidates = fragment_candidates(workspace_path, folders, &git.name);
            candidates.into_iter().next().map(|(include, _)| include)
        })
        .collect()
}

/// Every existing `<name>.mk` for `git_name` in `folders`, in search
/// order, as (include path as written in the Makefile, path on disk). The
/// first one is the one that is used; the others are shadowed by it.
fn fragment_candidates(
    workspace_path: &std::path::Path,
    folders: &[String],
    git_name: &str,
) -> Vec<(String, std::path::PathBuf)> {
    folders
        .iter()
        .filter_map(|folder| {
            let path = resolve_build_folder_for_check(workspace_path, folder)
                .join(format!("{}.mk", git_name));
            path.exists()
                .then(|| (format!("{}/{}.mk", folder, git_name), path))
        })
        .collect()
}

/// The fragment files that make up `git_name`'s targets: the one in use,
/// plus every shadowed one it `include`s (directly or through another
/// shadowed one). A derived target's fragment can wrap the base's this way
/// and add to it.
fn fragment_files_in_use(
    workspace_path: &std::path::Path,
    folders: &[String],
    git_name: &str,
) -> Vec<std::path::PathBuf> {
    let candidates: Vec<std::path::PathBuf> =
        fragment_candidates(workspace_path, folders, git_name)
            .into_iter()
            .map(|(_, path)| path)
            .collect();
    let Some(first) = candidates.first() else {
        return Vec::new();
    };
    let same = |a: &std::path::Path, b: &std::path::Path| match (a.canonicalize(), b.canonicalize())
    {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    };
    let mut in_use = vec![first.clone()];
    let mut i = 0;
    while i < in_use.len() {
        let content = std::fs::read_to_string(&in_use[i]).unwrap_or_default();
        for included in makefile_includes(&content, workspace_path) {
            let shadowed = candidates.iter().find(|c| same(c, &included));
            if let Some(shadowed) = shadowed {
                if !in_use.iter().any(|u| same(u, shadowed)) {
                    in_use.push(shadowed.clone());
                }
            }
        }
        i += 1;
    }
    in_use
}

/// The build fragments a flattened release has to ship, found in a workspace.
#[derive(Debug, Default)]
pub(crate) struct FragmentExport {
    /// Workspace-relative paths of the fragments in use: for each git, the
    /// one that wins plus the shadowed ones it includes.
    pub files: Vec<std::path::PathBuf>,
    /// Fragments in use that are outside the workspace and so cannot be
    /// shipped.
    pub outside: Vec<std::path::PathBuf>,
    /// (fragment, included file): a fragment includes a file from one of the
    /// fragment repositories that is not itself a fragment in use, so the
    /// release would miss it.
    pub helpers: Vec<(std::path::PathBuf, std::path::PathBuf)>,
}

/// Find the fragments the generated Makefile of `workspace_path` uses, for
/// the gits left in a merged config. `provider_gits` are the gits that hold
/// the fragment folders; `exclude` is the `makefile_include: exclude:` list.
pub(crate) fn export_fragments(
    workspace_path: &std::path::Path,
    gits: &[config::GitConfig],
    folders: &[String],
    provider_gits: &[String],
    exclude: &[String],
) -> FragmentExport {
    let mut export = FragmentExport::default();
    let mut used: Vec<std::path::PathBuf> = Vec::new();
    for git in gits
        .iter()
        .filter(|g| !exclude.iter().any(|n| n == &g.name))
    {
        for path in fragment_files_in_use(workspace_path, folders, &git.name) {
            if !used.contains(&path) {
                used.push(path);
            }
        }
    }
    for path in &used {
        match path.strip_prefix(workspace_path) {
            Ok(rel) => export.files.push(rel.to_path_buf()),
            Err(_) => export.outside.push(path.clone()),
        }
    }
    let provider_dirs: Vec<std::path::PathBuf> = provider_gits
        .iter()
        .map(|g| workspace_path.join(g))
        .collect();
    for path in &used {
        let content = std::fs::read_to_string(path).unwrap_or_default();
        for included in makefile_includes(&content, workspace_path) {
            let in_provider = provider_dirs.iter().any(|d| included.starts_with(d));
            if in_provider && included.exists() && !used.contains(&included) {
                let rel =
                    |p: &std::path::Path| p.strip_prefix(workspace_path).unwrap_or(p).to_path_buf();
                export.helpers.push((rel(path), rel(&included)));
            }
        }
    }
    export
}

/// The files named by `include`/`-include`/`sinclude` lines, with
/// `$(WORKSPACE)` expanded. Relative paths are relative to the workspace,
/// where the generated Makefile runs.
fn makefile_includes(content: &str, workspace_path: &std::path::Path) -> Vec<std::path::PathBuf> {
    let ws = workspace_path.to_string_lossy();
    let mut files = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        let rest = ["include ", "-include ", "sinclude "]
            .iter()
            .find_map(|kw| line.strip_prefix(kw));
        let Some(rest) = rest else { continue };
        for word in rest.split_whitespace() {
            if word.starts_with('#') {
                break;
            }
            let expanded = word
                .replace("$(WORKSPACE)", &ws)
                .replace("${WORKSPACE}", &ws);
            let path = std::path::PathBuf::from(expanded);
            files.push(if path.is_absolute() {
                path
            } else {
                workspace_path.join(path)
            });
        }
    }
    files
}

/// Scan a makefile fragment for a specific target definition.
///
/// Looks for lines that define `target_name:` (before the first colon) or
/// list `target_name` in a `.PHONY:` declaration.
fn makefile_contains_target(content: &str, target_name: &str) -> bool {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(pos) = trimmed.find(':') {
            let before = trimmed[..pos].trim();
            if before == target_name {
                return true;
            }
            if before == ".PHONY" {
                let after = &trimmed[pos + 1..];
                for token in after.split_whitespace() {
                    if token == target_name {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Discover per-repo phase targets inside overlay makefiles.
///
/// For each git that has a `build/<name>.mk` (or equivalent) fragment,
/// scan the fragment in use, and the shadowed ones it includes (see
/// [`fragment_files_in_use`]), for targets named `<name>-<phase>` for every
/// phase in the provided `phases` list.
///
/// Returns a map from phase name to the list of discovered target names.
fn discover_overlay_phase_targets(
    workspace_path: &std::path::Path,
    gits: &[config::GitConfig],
    folders: &[String],
    exclude: &[String],
    phases: &[String],
) -> std::collections::HashMap<String, Vec<String>> {
    let mut phase_deps: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();

    for git in gits
        .iter()
        .filter(|g| !exclude.iter().any(|n| n == &g.name))
    {
        let content: String = fragment_files_in_use(workspace_path, folders, &git.name)
            .iter()
            .filter_map(|path| std::fs::read_to_string(path).ok())
            .collect::<Vec<_>>()
            .join("\n");
        if content.is_empty() {
            continue;
        }

        let repo_basename = git.name.rsplit('/').next().unwrap_or(&git.name);
        for phase in phases {
            let target_name = format!("{}-{}", repo_basename, phase);
            if makefile_contains_target(&content, &target_name) {
                phase_deps
                    .entry(phase.clone())
                    .or_default()
                    .push(target_name);
            }
        }
    }

    phase_deps
}

/// Problems with the build fragments that would otherwise show up only as a
/// `make` failure ("No rule to make target"), or not at all.
///
/// - Fragments are configured (a git marked `fragments: true`, or
///   `build_folder:`) but no git has one. A common cause is that a derived
///   target dropped the git that provides them with `keep:`/`remove:`.
/// - A phase target's `depends_on:` or a git's `build_depends_on:` names a
///   `<git>-<phase>` target that neither a fragment in use nor an explicit
///   `makefile_include:` file defines.
fn fragment_warnings<T: config::SdkConfigCore>(
    workspace_path: &std::path::Path,
    sdk_config: &T,
    folders: &[String],
    exclude: &[String],
    phases: &[String],
) -> Vec<String> {
    let gits: Vec<&config::GitConfig> = sdk_config
        .gits()
        .iter()
        .filter(|g| !exclude.iter().any(|n| n == &g.name))
        .collect();
    let in_use: Vec<Vec<std::path::PathBuf>> = gits
        .iter()
        .map(|g| fragment_files_in_use(workspace_path, folders, &g.name))
        .collect();
    let mut warnings = Vec::new();

    let configured =
        !config::fragment_gits(sdk_config.gits()).is_empty() || sdk_config.build_folder().is_some();
    // With nothing but the fragment git(s) in sight, as in a workspace
    // initialized with --match for them alone, no git could have a fragment.
    let providers = config::build_fragment_gits(sdk_config.gits(), sdk_config.build_folder());
    let could_have_one = gits.iter().any(|g| !providers.contains(&g.name));
    if configured && could_have_one && in_use.iter().all(|files| files.is_empty()) {
        let missing: Vec<&String> = providers
            .iter()
            .filter(|name| !sdk_config.gits().iter().any(|g| &g.name == *name))
            .collect();
        let hint = if missing.is_empty() {
            String::new()
        } else {
            format!(
                "; the git that provides them ({}) is not in gits:",
                missing
                    .iter()
                    .map(|n| n.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        warnings.push(format!(
            "no build fragment <git>.mk found in {}{}",
            folders.join(", "),
            hint
        ));
    }

    let mut defined = String::new();
    for path in in_use.iter().flatten() {
        defined.push_str(&std::fs::read_to_string(path).unwrap_or_default());
        defined.push('\n');
    }
    let explicit = sdk_config
        .makefile_include()
        .map(|mi| mi.files().join("\n"))
        .unwrap_or_default();
    for path in makefile_includes(&explicit, workspace_path) {
        defined.push_str(&std::fs::read_to_string(path).unwrap_or_default());
        defined.push('\n');
    }

    let mut required: Vec<(String, String)> = Vec::new();
    for phase in phases {
        for dep in sdk_config
            .phase_target(phase)
            .and_then(|t| t.depends_on())
            .unwrap_or(&[])
        {
            required.push((format!("{}:", phase), dep.clone()));
        }
    }
    for git in sdk_config.gits() {
        for dep in git.build_depends_on.iter().flatten() {
            required.push((format!("{}'s build_depends_on:", git.name), dep.clone()));
        }
    }
    for (owner, dep) in required {
        for (git, files) in gits.iter().zip(&in_use) {
            let basename = git.name.rsplit('/').next().unwrap_or(&git.name);
            if !phases.iter().any(|p| dep == format!("{}-{}", basename, p))
                || makefile_contains_target(&defined, &dep)
            {
                continue;
            }
            let reason = if files.is_empty() {
                format!("{}.mk is not in {}", basename, folders.join(", "))
            } else {
                "the fragment in use does not define it".to_string()
            };
            let warning = format!("{} '{}' is not defined: {}", owner, dep, reason);
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
    }
    warnings
}

/// Emit the auto-generated directory variables from gits.
fn emit_git_dir_vars<T: config::SdkConfigCore>(makefile: &mut String, sdk_config: &T) {
    let git_dir_vars = match dsdk_cli::workspace::generate_git_dir_vars(
        sdk_config.gits(),
        sdk_config.variables().as_ref(),
    ) {
        Ok(dv) => dv,
        Err(e) => {
            dsdk_cli::messages::error(&e);
            std::collections::HashMap::new()
        }
    };

    if git_dir_vars.is_empty() {
        return;
    }
    makefile.push_str("# Auto-generated directory variables from gits\n");
    let mut sorted_dir_vars: Vec<_> = git_dir_vars.iter().collect();
    sorted_dir_vars.sort_by_key(|(k, _)| k.as_str());
    for (key, value) in sorted_dir_vars {
        let make_value = render_command_for_makefile(value);
        makefile.push_str(&format!("{} := {}\n", key, make_value));
    }
    makefile.push('\n');
}

/// Emit the `_VENV` variables for gits that declare python-deps, pointing at
/// the per-git venv (`.cim/<name>/.venv`) so `.mk` fragments can activate it
/// with `. $(NAME_VENV)/bin/activate`.
fn emit_git_venv_vars<T: config::SdkConfigCore>(makefile: &mut String, sdk_config: &T) {
    let git_venv_vars = match dsdk_cli::workspace::generate_git_venv_vars(
        sdk_config.gits(),
        sdk_config.variables().as_ref(),
    ) {
        Ok(vv) => vv,
        Err(e) => {
            dsdk_cli::messages::error(&e);
            std::collections::HashMap::new()
        }
    };

    if git_venv_vars.is_empty() {
        return;
    }
    makefile.push_str("# Auto-generated Python venv variables from gits python-deps\n");
    let mut sorted_venv_vars: Vec<_> = git_venv_vars.iter().collect();
    sorted_venv_vars.sort_by_key(|(k, _)| k.as_str());
    for (key, value) in sorted_venv_vars {
        let make_value = render_command_for_makefile(value);
        makefile.push_str(&format!("{} := {}\n", key, make_value));
    }
    makefile.push('\n');
}

/// Emit manifest variables as `?=` assignments so host env vars override them.
fn emit_manifest_variables<T: config::SdkConfigCore>(makefile: &mut String, sdk_config: &T) {
    let vars: std::collections::HashMap<String, String> =
        if let Some(raw_vars) = sdk_config.variables() {
            dsdk_cli::workspace::resolve_variables(raw_vars)
        } else {
            std::collections::HashMap::new()
        };

    if vars.is_empty() {
        return;
    }
    makefile.push_str("# Manifest variables — override with host env vars before invoking make\n");
    // Sort for deterministic output
    let mut sorted: Vec<_> = vars.iter().collect();
    sorted.sort_by_key(|(k, _)| k.as_str());
    for (key, value) in sorted {
        // Convert ${{ VAR }} references to $(VAR) so Make resolves them at
        // build time. This lets users reference $(WORKSPACE) and other Make
        // variables directly from sdk.yml variable definitions.
        let make_value = render_command_for_makefile(value);
        makefile.push_str(&format!("{} ?= {}\n", key, make_value));
    }
    makefile.push('\n');
}

/// Emit the workspace-variable header, auto-generated dir/venv variables, and
/// manifest variables (the "Workspace and manifest variables" section).
fn emit_workspace_and_manifest_vars<T: config::SdkConfigCore>(
    makefile: &mut String,
    sdk_config: &T,
    dividers: bool,
) {
    if dividers {
        makefile.push_str(&makefile_divider("Workspace and manifest variables"));
    }

    makefile.push_str(WORKSPACE_VARIABLE);
    makefile.push_str("\n\n");

    emit_git_dir_vars(makefile, sdk_config);
    emit_git_venv_vars(makefile, sdk_config);
    emit_manifest_variables(makefile, sdk_config);
}

/// Emit `.DEFAULT_GOAL := all` so that a bare `make` runs `all`.
///
/// Without it, GNU Make picks the first target it parses as the default
/// goal. The `-include` directives are emitted before the high-level
/// targets (so fragments can use the variables above them), which means
/// the first target of the first included fragment (e.g. `foo-build`)
/// would otherwise win over `all`. The assignment is emitted before the
/// includes so a fragment can still deliberately override it.
fn emit_default_goal(makefile: &mut String) {
    makefile
        .push_str("# Run 'all' on a bare 'make', even if included files define targets first\n");
    makefile.push_str(".DEFAULT_GOAL := all\n\n");
}

/// Derive and emit the `makefile_include:` directives (explicit entries from
/// sdk.yml plus auto-discovered per-git `.mk` fragments).
///
/// Returns the `exclude:` names from `makefile_include:` so the caller can
/// reuse them for overlay phase-target discovery.
fn emit_makefile_includes<T: config::SdkConfigCore>(
    makefile: &mut String,
    sdk_config: &T,
    workspace_path: Option<&std::path::Path>,
    dividers: bool,
) -> Vec<String> {
    let config_include = sdk_config.makefile_include();
    let explicit_includes: Vec<String> = config_include
        .map(|mi| mi.files().to_vec())
        .unwrap_or_default();
    let exclude_names: Vec<String> = config_include
        .map(|mi| mi.exclude().to_vec())
        .unwrap_or_default();

    // Auto-discover per-git makefile fragments: <folder>/<name>.mk
    if sdk_config.build_folder().is_some() && !config::fragment_gits(sdk_config.gits()).is_empty() {
        messages::info(
            "Warning: build_folder: is ignored: gits marked 'fragments: true' give the fragment folders",
        );
    }
    let git_mk_includes: Vec<String> = if let Some(ws) = workspace_path {
        discover_git_mk_files(
            ws,
            sdk_config.gits(),
            &config::fragment_folders(sdk_config.gits(), sdk_config.build_folder()),
            &exclude_names,
        )
    } else {
        vec![]
    };

    // Emit all includes after variables so included files can reference Make vars
    if !explicit_includes.is_empty() || !git_mk_includes.is_empty() {
        if dividers {
            makefile.push_str(&makefile_divider("Makefile includes"));
        }
        for include_line in &explicit_includes {
            // Convert ${{ VAR }} references in include paths to $(VAR) so
            // Make resolves them at build time (e.g. $(WORKSPACE)/foo.mk).
            let rendered = render_command_for_makefile(include_line);
            makefile.push_str(&format!("-{}\n", rendered));
        }
        for mk_path in &git_mk_includes {
            // Apply ${{ VAR }} → $(VAR) conversion so that manifest-variable
            // references in build_folder (e.g. ${{ WORKSPACE }}/mk-files)
            // become proper Make variable references in the include directive.
            let rendered = render_command_for_makefile(mk_path);
            makefile.push_str(&format!("-include {}\n", rendered));
        }
        makefile.push('\n');
    }

    exclude_names
}

/// Build the `.PHONY:` target list: `all`, `sdk-<phase>` for every phase that
/// has configuration/overlay work (or is `help`), and `install-all` if any
/// install sections exist.
fn build_phony_targets<T: config::SdkConfigCore>(
    sdk_config: &T,
    phases: &[String],
    phase_deps: &std::collections::HashMap<String, Vec<String>>,
) -> Vec<String> {
    let mut phony_targets = vec!["all".to_string()];
    for phase in phases {
        let deps = phase_deps.get(phase).map(|v| v.as_slice()).unwrap_or(&[]);
        let has_sdk_target = sdk_config.phase_target(phase).is_some();
        // sdk-help is always generated (self-documenting entry point), even
        // without any sdk.yml configuration or overlay fragments for it.
        if phase == "help" || has_sdk_target || !deps.is_empty() {
            phony_targets.push(format!("sdk-{}", phase));
        }
    }

    if let Some(install_configs) = sdk_config.install() {
        if !install_configs.is_empty() {
            phony_targets.push("install-all".to_string());
        }
    }
    phony_targets
}

/// Emit the "High-level SDK targets" section: `.PHONY:`, `all:`, and every
/// `sdk-<phase>:` target.
fn emit_phase_targets_section<T: config::SdkConfigCore>(
    makefile: &mut String,
    sdk_config: &T,
    phases: &[String],
    phase_deps: &std::collections::HashMap<String, Vec<String>>,
    dividers: bool,
) {
    if dividers {
        makefile.push_str(&makefile_divider("High-level SDK targets"));
    }

    let phony_targets = build_phony_targets(sdk_config, phases, phase_deps);
    makefile.push_str(&format!(".PHONY: {}\n", phony_targets.join(" ")));

    // Add 'all' target that depends on sdk-build and sdk-test
    let mut all_deps = vec!["sdk-build"];
    let test_has_work = sdk_config.phase_target("test").is_some()
        || !phase_deps.get("test").map(|v| v.is_empty()).unwrap_or(true);
    if test_has_work {
        all_deps.push("sdk-test");
    }
    makefile.push_str(&format!("all: {}\n\n", all_deps.join(" ")));

    // Add sdk-<phase> targets for every configured phase
    for phase in phases {
        let deps = phase_deps.get(phase).map(|v| v.as_slice()).unwrap_or(&[]);
        let target = sdk_config.phase_target(phase);
        if phase == "help" {
            add_help_target(
                makefile,
                target,
                deps,
                phases,
                sdk_config.install().as_ref(),
            );
            continue;
        }
        let fallback = match phase.as_str() {
            "build" => Some("No build commands defined in sdk.yml"),
            "clean" => Some("No clean commands defined in sdk.yml"),
            "flash" => Some("No flash commands defined in sdk.yml"),
            _ => None,
        };
        add_phase_target(makefile, phase, target, deps, fallback);
    }
}

/// Emit the "Installation targets" section: `install-all` and each
/// individual `install-<name>` target.
fn emit_install_targets_section<T: config::SdkConfigCore>(
    makefile: &mut String,
    sdk_config: &T,
    dividers: bool,
) {
    let has_install = match sdk_config.install() {
        Some(configs) => !configs.is_empty(),
        None => false,
    };

    if has_install && dividers {
        makefile.push_str(&makefile_divider("Installation targets"));
    }

    if let Some(install_configs) = sdk_config.install() {
        if !install_configs.is_empty() {
            add_install_all_target(makefile, install_configs);
        }
    }

    if let Some(install_configs) = sdk_config.install() {
        for install in install_configs {
            add_install_target(makefile, install);
        }
    }
}

/// Emit the per-git targets, retroactively inserting the "Git repository
/// targets" divider only if at least one target was actually written.
fn emit_git_targets_section<T: config::SdkConfigCore>(
    makefile: &mut String,
    sdk_config: &T,
    dividers: bool,
) {
    let repo_targets_start = makefile.len();
    for git in sdk_config.gits() {
        add_makefile_target(makefile, git);
    }
    if repo_targets_start < makefile.len() && dividers {
        let divider = makefile_divider("Git repository targets");
        makefile.insert_str(repo_targets_start, &divider);
    }
}

/// Generate the content of the Makefile from SDK configuration.
///
/// When `workspace_path` is provided the workspace `build/` directory is
/// scanned for per-git makefile fragments (`build/<name>.mk`).  Any fragment
/// that exists is automatically included via a `-include build/<name>.mk`
/// directive placed in the same section as the explicit `makefile_include`
/// entries from `sdk.yml`.
///
/// The `makefile_include:` key in `sdk.yml` controls both:
/// - Explicit include directives (via `files:` in structured form, or the
///   bare list in legacy form).
/// - Which auto-discovered fragments to suppress (via `exclude:` in structured
///   form).  An empty or absent `exclude` list means no suppression.
pub(crate) fn generate_makefile_content<T: config::SdkConfigCore>(
    sdk_config: &T,
    dividers: bool,
    workspace_path: Option<&std::path::Path>,
) -> String {
    let mut makefile = String::new();

    emit_workspace_and_manifest_vars(&mut makefile, sdk_config, dividers);
    emit_default_goal(&mut makefile);

    // Derive include directives and exclusion list from the makefile_include config key.
    let exclude_names = emit_makefile_includes(&mut makefile, sdk_config, workspace_path, dividers);

    let phases = sdk_config.phases();

    // Discover overlay phase targets (e.g. u-boot-build, linux-clean)
    let phase_deps: std::collections::HashMap<String, Vec<String>> =
        if let Some(ws) = workspace_path {
            let folders = config::fragment_folders(sdk_config.gits(), sdk_config.build_folder());
            for warning in fragment_warnings(ws, sdk_config, &folders, &exclude_names, &phases) {
                messages::info(&format!("Warning: {}", warning));
            }
            discover_overlay_phase_targets(ws, sdk_config.gits(), &folders, &exclude_names, &phases)
        } else {
            std::collections::HashMap::new()
        };

    emit_phase_targets_section(&mut makefile, sdk_config, &phases, &phase_deps, dividers);
    emit_install_targets_section(&mut makefile, sdk_config, dividers);
    emit_git_targets_section(&mut makefile, sdk_config, dividers);

    makefile
}

/// Render a command string for inclusion in a Makefile recipe.
///
/// Converts manifest variable references `${{ VAR }}` to Make variable
/// references `$(VAR)`.  Other content (e.g. existing `$(MAKE)`) is left
/// unchanged.
pub(crate) fn render_command_for_makefile(cmd: &str) -> String {
    let mut result = cmd.to_string();
    let mut search_start = 0;
    while let Some(open) = result[search_start..].find("${{") {
        let open_abs = search_start + open;
        let after_open = open_abs + 3;
        if let Some(close_rel) = result[after_open..].find("}}") {
            let close_abs = after_open + close_rel;
            let var_name = result[after_open..close_abs].trim();
            let make_ref = format!("$({})", var_name);
            let token_end = close_abs + 2;
            result.replace_range(open_abs..token_end, &make_ref);
            search_start = open_abs + make_ref.len();
        } else {
            break;
        }
    }
    result
}

/// Add a single per-repo target to the Makefile.
///
/// Returns `true` if anything was emitted. When the repo has neither
/// `build:` commands nor `build_depends_on:` the function is a no-op
/// so that empty stubs don't clutter the generated Makefile.
pub(crate) fn add_makefile_target(makefile: &mut String, git: &config::GitConfig) -> bool {
    // Skip repos that have no build configuration at all
    if git.build.is_none() && git.build_depends_on.is_none() {
        return false;
    }

    // Add .PHONY declaration for this target
    makefile.push_str(&format!(".PHONY: {}\n", git.name));

    // Add target with dependencies
    let dep_str = if let Some(deps) = &git.build_depends_on {
        deps.join(" ")
    } else {
        String::new()
    };

    if dep_str.is_empty() {
        makefile.push_str(&format!("{}:\n", git.name));
    } else {
        makefile.push_str(&format!("{}: {}\n", git.name, dep_str));
    }

    // Add build commands
    if let Some(build_cmds) = &git.build {
        for cmd in build_cmds {
            let rendered = render_command_for_makefile(cmd);
            let trimmed = rendered.trim();
            if trimmed.starts_with('#') {
                // Write as a Makefile comment (with tab like other commands)
                makefile.push_str(&format!(
                    "\t#{}\n",
                    trimmed.strip_prefix('#').unwrap().trim_start()
                ));
            } else {
                makefile.push_str(&format!("\t{}\n", rendered));
            }
        }
    } else {
        makefile.push_str(&format!("\t@echo Building {}\n", git.name));
    }
    makefile.push('\n');
    true
}

/// Render an `SdkTarget`'s `commands()` as Makefile recipe lines, applying
/// the same `${{ VAR }}` rendering and comment/`@echo` handling used for
/// per-git and phase targets. Shared by [`add_phase_target`] and
/// [`add_help_target`].
fn render_phase_commands(makefile: &mut String, target: &config::SdkTarget) {
    for command in target.commands() {
        let rendered = render_command_for_makefile(command);
        let trimmed = rendered.trim();

        // Skip comment lines (starting with #)
        if trimmed.starts_with('#') {
            // Write as a Makefile comment (with tab like other commands)
            makefile.push_str(&format!(
                "\t#{}\n",
                trimmed.strip_prefix('#').unwrap().trim_start()
            ));
            continue;
        }

        // Handle echo commands with @ prefix (like build commands)
        if trimmed.starts_with('@') {
            // Just pass through the @ command as-is, it's already properly formatted
            makefile.push_str(&format!("\t{}\n", trimmed));
            continue;
        }

        // Add regular command
        makefile.push_str(&format!("\t{}\n", rendered));
    }
}

/// Add a generic sdk-<phase> target to the Makefile.
///
/// `phase` is the phase name (e.g. "build", "clean", "test").
/// `phase_target` is the optional SdkTarget from sdk.yml.
/// `extra_deps` are overlay targets (e.g. "u-boot-build") to add as prerequisites.
/// `fallback_message` is an optional echo printed when no sdk.yml target exists
/// and there are no extra deps.
pub(crate) fn add_phase_target(
    makefile: &mut String,
    phase: &str,
    phase_target: Option<&config::SdkTarget>,
    extra_deps: &[String],
    fallback_message: Option<&str>,
) {
    let target_name = format!("sdk-{}", phase);
    let mut all_deps = Vec::new();
    if let Some(target) = phase_target {
        if let Some(deps) = target.depends_on() {
            all_deps.extend(deps.iter().cloned());
        }
    }
    all_deps.extend(extra_deps.iter().cloned());

    if all_deps.is_empty() {
        makefile.push_str(&format!("{}:\n", target_name));
    } else {
        makefile.push_str(&format!("{}: {}\n", target_name, all_deps.join(" ")));
    }

    if let Some(target) = phase_target {
        render_phase_commands(makefile, target);
    } else if let Some(msg) = fallback_message {
        if extra_deps.is_empty() {
            makefile.push_str(&format!("\t@echo \"{}\"\n", msg));
        }
    }

    makefile.push('\n');
}

/// Add the `sdk-help` target.
///
/// Unlike the other standard phases, `sdk-help` is always generated as a
/// self-documenting entry point, even without any sdk.yml configuration or
/// overlay fragments for it: when sdk.yml defines no `help:` commands, this
/// emits a default body listing every generated `sdk-<phase>` target and, if
/// present, the `install-all`/`install-<name>` targets.
pub(crate) fn add_help_target(
    makefile: &mut String,
    phase_target: Option<&config::SdkTarget>,
    extra_deps: &[String],
    phases: &[String],
    install_configs: Option<&Vec<config::InstallConfig>>,
) {
    let mut all_deps = Vec::new();
    if let Some(target) = phase_target {
        if let Some(deps) = target.depends_on() {
            all_deps.extend(deps.iter().cloned());
        }
    }
    all_deps.extend(extra_deps.iter().cloned());

    if all_deps.is_empty() {
        makefile.push_str("sdk-help:\n");
    } else {
        makefile.push_str(&format!("sdk-help: {}\n", all_deps.join(" ")));
    }

    if let Some(target) = phase_target {
        render_phase_commands(makefile, target);
    } else {
        makefile.push_str("\t@echo \"Available targets:\"\n");
        for phase in phases {
            makefile.push_str(&format!("\t@echo \"  make sdk-{}\"\n", phase));
        }
        if let Some(installs) = install_configs {
            if !installs.is_empty() {
                makefile.push_str("\t@echo \"  make install-all\"\n");
                for install in installs {
                    makefile.push_str(&format!("\t@echo \"  make install-{}\"\n", install.name));
                }
            }
        }
    }

    makefile.push('\n');
}

/// Add install-all target that depends on all install targets
pub(crate) fn add_install_all_target(makefile: &mut String, installs: &[config::InstallConfig]) {
    let all_targets: Vec<_> = installs
        .iter()
        .map(|i| format!("install-{}", i.name))
        .collect();
    makefile.push_str(&format!("install-all: {}\n", all_targets.join(" ")));
    makefile.push_str("\t@echo 'All installations complete'\n\n");
}

/// Check if a line contains shell control structures that should be treated as a complete statement
pub(crate) fn contains_complete_control_structure(line: &str) -> bool {
    let trimmed = line.trim();

    // Single-line if/then/else/fi - complete on one line
    if trimmed.contains("; then") && trimmed.contains("; fi") {
        return true;
    }

    // Single-line while/for with do/done
    if (trimmed.contains("; do") && trimmed.contains("; done"))
        || (trimmed.starts_with("while ") && trimmed.contains("; done"))
        || (trimmed.starts_with("for ") && trimmed.contains("; done"))
    {
        return true;
    }

    false
}

/// Check if a line is a shell control structure keyword that shouldn't have semicolon added after it
/// Returns true for keywords that open or continue a block (then, else, elif, do)
/// Returns false for keywords that close a block (fi, done, esac) - these need semicolons
pub(crate) fn is_shell_control_keyword(line: &str) -> bool {
    let trimmed = line.trim();

    // Control structure keywords that should not have semicolons after them
    // (opening/continuing keywords, not closing ones)
    trimmed == "then"
        || trimmed == "else"
        || trimmed == "elif"
        || trimmed == "do"
        || trimmed.starts_with("then ")
        || trimmed.starts_with("else ")
        || trimmed.starts_with("elif ")
        || trimmed.starts_with("do ")
        || trimmed.ends_with("; then")
        || trimmed.ends_with("; do")
}

/// Check if commands contain shell control structures (if/while/for/case blocks)
pub(crate) fn has_shell_control_structure(commands: &[String]) -> bool {
    commands.iter().any(|cmd| {
        let trimmed = cmd.trim();
        trimmed.starts_with("if ")
            || trimmed.starts_with("while ")
            || trimmed.starts_with("for ")
            || trimmed.starts_with("case ")
            || trimmed == "then"
            || trimmed == "else"
            || trimmed == "elif"
            || trimmed == "fi"
            || trimmed == "do"
            || trimmed == "done"
            || trimmed == "esac"
            || trimmed.ends_with("; then")
            || trimmed.ends_with("; do")
    })
}

/// Add a single install target to the Makefile
pub(crate) fn add_install_target(makefile: &mut String, install: &config::InstallConfig) {
    // Add .PHONY declaration
    makefile.push_str(&format!(".PHONY: install-{}\n", install.name));

    // Add target with dependencies
    let dep_str = if let Some(deps) = &install.depends_on {
        deps.iter()
            .map(|d| format!("install-{}", d))
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        String::new()
    };

    if dep_str.is_empty() {
        makefile.push_str(&format!("install-{}:\n", install.name));
    } else {
        makefile.push_str(&format!("install-{}: {}\n", install.name, dep_str));
    }

    // If sentinel is enabled, wrap commands in check
    if let Some(sentinel) = install.sentinel_path() {
        let sentinel = &sentinel;
        makefile.push_str(&format!("\t@if [ ! -f {} ]; then \\\n", sentinel));
        makefile.push_str(&format!("\t  echo 'Installing {}...'; \\\n", install.name));

        if let Some(build_cmds) = &install.commands {
            // Check if commands contain control structures
            let has_control_structure = has_shell_control_structure(build_cmds);

            if has_control_structure {
                // Wrap entire script block in a subshell to preserve control structures
                makefile.push_str("\t  ( \\\n");

                for cmd in build_cmds {
                    let rendered = render_command_for_makefile(cmd);
                    let trimmed = rendered.trim();
                    if !trimmed.is_empty() && !trimmed.starts_with('#') {
                        // Check if this is a complete single-line control structure
                        if contains_complete_control_structure(trimmed) {
                            // Single-line if/then/else/fi or while/for - add semicolon at end
                            if !trimmed.ends_with(';') {
                                makefile.push_str(&format!("\t    {}; \\\n", rendered));
                            } else {
                                makefile.push_str(&format!("\t    {} \\\n", rendered));
                            }
                        } else {
                            // Multi-line control structure or regular command
                            // Add semicolons for proper shell syntax, but not for control keywords
                            let needs_semicolon = !is_shell_control_keyword(trimmed)
                                && !trimmed.ends_with(';')
                                && !trimmed.ends_with('{')
                                && !trimmed.ends_with('\\');

                            if needs_semicolon {
                                makefile.push_str(&format!("\t    {}; \\\n", rendered));
                            } else if trimmed.ends_with('\\') {
                                // Line already carries its own shell
                                // continuation backslash (e.g. a multi-line
                                // curl call) -- don't append a second one or
                                // the shell will see a literal escaped space
                                // instead of a continuation and mangle the
                                // command.
                                makefile.push_str(&format!("\t    {}\n", rendered));
                            } else {
                                makefile.push_str(&format!("\t    {} \\\n", rendered));
                            }
                        }
                    }
                }

                makefile.push_str("\t  ) && \\\n");
            } else {
                // No control structures - use original && logic
                for cmd in build_cmds {
                    let rendered = render_command_for_makefile(cmd);
                    let trimmed = rendered.trim();
                    if !trimmed.is_empty() && !trimmed.starts_with('#') {
                        // Wrap commands containing 'cd' in subshells to avoid affecting subsequent commands
                        if trimmed.contains(" cd ") || trimmed.starts_with("cd ") {
                            makefile.push_str(&format!("\t  ({}) && \\\n", rendered));
                        } else {
                            makefile.push_str(&format!("\t  {} && \\\n", rendered));
                        }
                    }
                }
            }

            // Create directory for sentinel file if needed, then create sentinel
            if let Some(sentinel_dir) = std::path::Path::new(sentinel).parent() {
                if sentinel_dir != std::path::Path::new("") {
                    makefile.push_str(&format!("\t  mkdir -p {} && \\\n", sentinel_dir.display()));
                }
            }
            makefile.push_str(&format!("\t  touch {} && \\\n", sentinel));
            makefile.push_str(&format!(
                "\t  echo '{} installed successfully'; \\\n",
                install.name
            ));
        }
        makefile.push_str("\telse \\\n");
        makefile.push_str(&format!(
            "\t  echo '{} already installed (sentinel: {})'; \\\n",
            install.name, sentinel
        ));
        makefile.push_str("\tfi\n\n");
    } else {
        // No sentinel, just run commands
        if let Some(build_cmds) = &install.commands {
            for cmd in build_cmds {
                let rendered = render_command_for_makefile(cmd);
                let trimmed = rendered.trim();
                if trimmed.starts_with('#') {
                    makefile.push_str(&format!(
                        "\t#{}\n",
                        trimmed.strip_prefix('#').unwrap().trim_start()
                    ));
                } else {
                    makefile.push_str(&format!("\t{}\n", rendered));
                }
            }
        }
        makefile.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_makefile_content_empty() {
        let config = config::SdkConfig {
            gits: vec![],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);
        assert!(
            makefile.starts_with(&format!("{}\n\n", WORKSPACE_VARIABLE)),
            "Expected WORKSPACE variable first in Makefile, got:\n{}",
            makefile
        );
        assert!(makefile.contains(".PHONY: all"));
        assert!(makefile.contains("all:"));
    }

    #[test]
    fn test_marked_fragment_gits_replace_build_folder_and_the_last_wins() {
        let tmp = tempfile::tempdir().unwrap();
        for dir in ["build", "build-own", "ignored"] {
            std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
        }
        for file in [
            "build/linux.mk",
            "build/u-boot.mk",
            "build-own/linux.mk",
            "ignored/zephyr.mk",
        ] {
            std::fs::write(tmp.path().join(file), "").unwrap();
        }
        let git = |name: &str, marked: bool| config::GitConfig {
            name: name.to_string(),
            url: format!("https://example.com/{name}.git"),
            commit: "main".to_string(),
            fragments: marked.then_some(true),
            ..Default::default()
        };
        let gits = vec![
            git("build", true),
            git("linux", false),
            git("u-boot", false),
            git("zephyr", false),
            git("build-own", true),
        ];
        let folders = config::fragment_folders(&gits, &Some(vec!["ignored".to_string()]));
        assert_eq!(folders, vec!["build-own", "build"]);
        let found = discover_git_mk_files(tmp.path(), &gits, &folders, &[]);
        assert_eq!(found, vec!["build-own/linux.mk", "build/u-boot.mk"]);
    }

    fn warnings_for(files: &[(&str, &str)], config: &config::SdkConfig) -> Vec<String> {
        let tmp = tempfile::tempdir().unwrap();
        for (path, content) in files {
            let path = tmp.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let folders = config::fragment_folders(&config.gits, &config.build_folder);
        fragment_warnings(
            tmp.path(),
            config,
            &folders,
            &[],
            &config::SdkConfigCore::phases(config),
        )
    }

    fn fragment_config(marked: Option<&str>, depends_on: &[&str]) -> config::SdkConfig {
        let git = |name: &str| config::GitConfig {
            name: name.to_string(),
            url: format!("https://example.com/{name}.git"),
            commit: "main".to_string(),
            fragments: (Some(name) == marked).then_some(true),
            ..Default::default()
        };
        config::SdkConfig {
            gits: vec![git("build"), git("linux")],
            build: Some(config::SdkTarget::CommandsWithDeps {
                commands: vec![],
                depends_on: Some(depends_on.iter().map(|d| d.to_string()).collect()),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn test_fragment_warnings_for_a_prerequisite_no_fragment_defines() {
        let config = fragment_config(None, &["linux-build"]);
        let warnings = warnings_for(&[], &config);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("linux-build"));
        assert!(warnings[0].contains("linux.mk is not in build"));

        let warnings = warnings_for(&[("build/linux.mk", "linux-clean:\n")], &config);
        assert!(warnings[0].contains("does not define it"), "{warnings:?}");

        let warnings = warnings_for(&[("build/linux.mk", "linux-build:\n")], &config);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn test_fragment_warnings_accept_a_target_from_an_explicit_include() {
        let mut config = fragment_config(None, &["linux-build"]);
        config.makefile_include = Some(config::MakefileInclude::Legacy(vec![
            "include $(WORKSPACE)/extra.mk".to_string(),
        ]));
        let warnings = warnings_for(&[("extra.mk", "linux-build:\n")], &config);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn test_fragment_warnings_when_configured_fragments_are_all_missing() {
        let marked = fragment_config(Some("build"), &[]);
        let warnings = warnings_for(&[], &marked);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("no build fragment"));
        assert!(warnings_for(&[("build/linux.mk", "")], &marked).is_empty());

        let mut dropped = fragment_config(None, &[]);
        dropped.build_folder = Some(vec!["gone".to_string()]);
        let warnings = warnings_for(&[], &dropped);
        assert!(
            warnings[0].contains("(gone) is not in gits:"),
            "{warnings:?}"
        );

        // Only the fragment git itself, as after init --match for it: no git
        // could have a fragment, so nothing is missing.
        let mut only_build = marked.clone();
        only_build.gits.retain(|g| g.name == "build");
        assert!(warnings_for(&[], &only_build).is_empty());

        // Nothing configured: a target without fragments is fine.
        assert!(warnings_for(&[], &fragment_config(None, &[])).is_empty());
    }

    #[test]
    fn test_generate_makefile_content_single_repo() {
        let git_config = config::GitConfig {
            name: "test-repo".to_string(),
            url: "https://github.com/test/repo.git".to_string(),
            commit: "main".to_string(),
            build: Some(vec!["make".to_string(), "make install".to_string()]),
            ..Default::default()
        };

        let config = config::SdkConfig {
            gits: vec![git_config],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);
        assert!(makefile.contains(".PHONY: all"));
        assert!(makefile.contains("all: sdk-build"));
        assert!(makefile.contains("test-repo:"));
        assert!(makefile.contains("\tmake"));
        assert!(makefile.contains("\tmake install"));
    }

    #[test]
    fn test_generate_makefile_content_with_dependencies() {
        let git1 = config::GitConfig {
            name: "base-repo".to_string(),
            url: "https://github.com/test/base.git".to_string(),
            commit: "main".to_string(),
            build: Some(vec!["@echo Building base".to_string()]),
            ..Default::default()
        };

        let git2 = config::GitConfig {
            name: "dep-repo".to_string(),
            url: "https://github.com/test/dep.git".to_string(),
            commit: "main".to_string(),
            build_depends_on: Some(vec!["base-repo".to_string()]),
            build: Some(vec!["# This is a comment".to_string(), "make".to_string()]),
            ..Default::default()
        };

        let config = config::SdkConfig {
            gits: vec![git1, git2],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);
        assert!(makefile.contains("all: sdk-build"));
        assert!(makefile.contains("base-repo:"));
        assert!(makefile.contains("dep-repo: base-repo"));
        assert!(makefile.contains("\t@echo Building base"));
        assert!(makefile.contains("\t#This is a comment"));
        assert!(makefile.contains("\tmake"));
    }

    #[test]
    fn test_add_makefile_target_no_deps_no_build() {
        let mut makefile = String::new();
        let git_config = config::GitConfig {
            name: "simple-repo".to_string(),
            url: "https://github.com/test/simple.git".to_string(),
            commit: "main".to_string(),
            ..Default::default()
        };

        let emitted = add_makefile_target(&mut makefile, &git_config);

        // When a repo has neither build: nor build_depends_on:,
        // nothing is emitted to keep the Makefile clean.
        assert!(!emitted);
        assert!(makefile.is_empty());
    }

    #[test]
    fn test_add_makefile_target_with_comments() {
        let mut makefile = String::new();
        let git_config = config::GitConfig {
            name: "commented-repo".to_string(),
            url: "https://github.com/test/commented.git".to_string(),
            commit: "main".to_string(),
            build: Some(vec![
                "# Configure the build".to_string(),
                "./configure".to_string(),
                "#Another comment".to_string(),
                "make".to_string(),
            ]),
            ..Default::default()
        };

        add_makefile_target(&mut makefile, &git_config);

        assert!(makefile.contains("commented-repo:"));
        assert!(makefile.contains("\t#Configure the build"));
        assert!(makefile.contains("\t./configure"));
        assert!(makefile.contains("\t#Another comment"));
        assert!(makefile.contains("\tmake"));
    }

    #[test]
    fn test_makefile_generation_edge_cases() {
        // Test with repository that has empty build commands
        let git_config = config::GitConfig {
            name: "empty-build".to_string(),
            url: "https://github.com/test/empty.git".to_string(),
            commit: "main".to_string(),
            build: Some(vec![]),
            ..Default::default()
        };

        let config = config::SdkConfig {
            gits: vec![git_config],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);
        assert!(makefile.contains("empty-build:"));

        // Test with multiple dependencies
        let git_with_many_deps = config::GitConfig {
            name: "many-deps".to_string(),
            url: "https://github.com/test/many.git".to_string(),
            commit: "main".to_string(),
            build_depends_on: Some(vec![
                "dep1".to_string(),
                "dep2".to_string(),
                "dep3".to_string(),
            ]),
            build: Some(vec!["echo hello".to_string()]),
            ..Default::default()
        };

        let mut makefile = String::new();
        add_makefile_target(&mut makefile, &git_with_many_deps);
        assert!(makefile.contains("many-deps: dep1 dep2 dep3"));
    }

    #[test]
    fn test_envsetup_target_generation() {
        // Test with envsetup commands
        let config = config::SdkConfig {
            gits: vec![],
            envsetup: Some(config::SdkTarget::Commands(vec![
                "ln -sf qemu_v8.mk build/Makefile".to_string(),
                "cd build && make -j3 toolchains".to_string(),
            ])),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        // Check that .PHONY includes sdk-envsetup
        assert!(makefile.contains(".PHONY: all sdk-envsetup"));

        // Check that sdk-envsetup target exists
        assert!(makefile.contains("sdk-envsetup:"));

        // Check that commands are properly formatted with tabs
        assert!(makefile.contains("\tln -sf qemu_v8.mk build/Makefile"));
        assert!(makefile.contains("\tcd build && make -j3 toolchains"));
    }

    #[test]
    fn test_envsetup_target_with_comments_and_echo() {
        let config = config::SdkConfig {
            gits: vec![],
            envsetup: Some(config::SdkTarget::Commands(vec![
                "# Setup toolchain".to_string(),
                "@echo Setting up environment".to_string(),
                "mkdir -p build".to_string(),
                "#Another comment".to_string(),
                "export CROSS_COMPILE=aarch64-linux-gnu-".to_string(),
            ])),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        // Check that comments are preserved
        assert!(makefile.contains("#Setup toolchain"));
        assert!(makefile.contains("#Another comment"));

        // Check that @ echo commands are converted properly
        assert!(makefile.contains("\t@echo Setting up environment"));

        // Check that regular commands are included
        assert!(makefile.contains("\tmkdir -p build"));
        assert!(makefile.contains("\texport CROSS_COMPILE=aarch64-linux-gnu-"));
    }

    #[test]
    fn test_envsetup_target_empty_commands() {
        // Test with empty envsetup commands
        let config = config::SdkConfig {
            gits: vec![],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        // envsetup target is always generated (not in PHONY when empty)
        assert!(makefile.contains("sdk-envsetup:"));
    }

    #[test]
    fn test_envsetup_target_none() {
        // Test with no envsetup commands
        let config = config::SdkConfig {
            gits: vec![],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        // envsetup target is always generated (not in PHONY when empty)
        assert!(makefile.contains("sdk-envsetup:"));
    }

    #[test]
    fn test_add_envsetup_target_function() {
        let mut makefile = String::new();
        let target = config::SdkTarget::Commands(vec![
            "# Initial setup".to_string(),
            "mkdir -p logs".to_string(),
            "@echo Starting setup".to_string(),
            "chmod +x scripts/setup.sh".to_string(),
        ]);

        add_phase_target(&mut makefile, "envsetup", Some(&target), &[], None);

        assert!(makefile.contains("sdk-envsetup:"));
        assert!(makefile.contains("\t#Initial setup"));
        assert!(makefile.contains("\tmkdir -p logs"));
        assert!(makefile.contains("\t@echo Starting setup"));
        assert!(makefile.contains("\tchmod +x scripts/setup.sh"));

        // Should end with blank line
        assert!(makefile.ends_with("\n\n"));
    }

    #[test]
    fn test_test_target_generation() {
        // Test with test commands
        let config = config::SdkConfig {
            gits: vec![],
            test: Some(config::SdkTarget::Commands(vec![
                "cargo test --release".to_string(),
                "python run_integration_tests.py".to_string(),
            ])),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        // Check that .PHONY includes sdk-test
        assert!(makefile.contains(".PHONY: all sdk-test"));

        // Check that all depends on both sdk-build and sdk-test
        assert!(makefile.contains("all: sdk-build sdk-test"));

        // Check that sdk-test target exists
        assert!(makefile.contains("sdk-test:"));

        // Check that commands are properly formatted with tabs
        assert!(makefile.contains("\tcargo test --release"));
        assert!(makefile.contains("\tpython run_integration_tests.py"));
    }

    #[test]
    fn test_test_target_with_comments_and_echo() {
        let config = config::SdkConfig {
            gits: vec![],
            test: Some(config::SdkTarget::Commands(vec![
                "# Run unit tests".to_string(),
                "@echo Running test suite".to_string(),
                "cargo test".to_string(),
                "#Run integration tests".to_string(),
                "pytest integration/".to_string(),
            ])),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        // Check that comments are preserved
        assert!(makefile.contains("#Run unit tests"));
        assert!(makefile.contains("#Run integration tests"));

        // Check that @ echo commands are converted properly
        assert!(makefile.contains("\t@echo Running test suite"));

        // Check that regular commands are included
        assert!(makefile.contains("\tcargo test"));
        assert!(makefile.contains("\tpytest integration/"));
    }

    #[test]
    fn test_test_target_empty_commands() {
        // Test with empty test commands
        let config = config::SdkConfig {
            gits: vec![],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        // test target is always generated (not in PHONY when empty)
        assert!(makefile.contains("sdk-test:"));
    }

    #[test]
    fn test_test_target_none() {
        // Test with no test commands
        let config = config::SdkConfig {
            gits: vec![],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        // test target is always generated (not in PHONY when empty)
        assert!(makefile.contains("sdk-test:"));
    }

    #[test]
    fn test_add_test_target_function() {
        let mut makefile = String::new();
        let target = config::SdkTarget::Commands(vec![
            "# Run comprehensive tests".to_string(),
            "mkdir -p test-results".to_string(),
            "@echo Starting test execution".to_string(),
            "cargo test --verbose".to_string(),
        ]);

        add_phase_target(&mut makefile, "test", Some(&target), &[], None);

        assert!(makefile.contains("sdk-test:"));
        assert!(makefile.contains("\t#Run comprehensive tests"));
        assert!(makefile.contains("\tmkdir -p test-results"));
        assert!(makefile.contains("\t@echo Starting test execution"));
        assert!(makefile.contains("\tcargo test --verbose"));

        // Should end with blank line
        assert!(makefile.ends_with("\n\n"));
    }

    #[test]
    fn test_combined_envsetup_and_test_targets() {
        // Test with both envsetup and test commands
        let config = config::SdkConfig {
            gits: vec![],
            envsetup: Some(config::SdkTarget::Commands(vec![
                "make configure".to_string()
            ])),
            test: Some(config::SdkTarget::Commands(vec!["make test".to_string()])),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        // Check that .PHONY includes both targets
        assert!(makefile.contains(".PHONY: all sdk-envsetup sdk-test"));

        // Check that all depends on sdk-build and sdk-test
        assert!(makefile.contains("all: sdk-build sdk-test"));

        // Check that both targets exist
        assert!(makefile.contains("sdk-envsetup:"));
        assert!(makefile.contains("sdk-test:"));

        // Check that commands are properly formatted
        assert!(makefile.contains("\tmake configure"));
        assert!(makefile.contains("\tmake test"));
    }

    #[test]
    fn test_render_command_for_makefile_substitution() {
        // ${{ VAR }} becomes $(VAR)
        assert_eq!(
            render_command_for_makefile("DOCKER_DEFAULT_PLATFORM=${{ PLATFORM }} ./run.sh"),
            "DOCKER_DEFAULT_PLATFORM=$(PLATFORM) ./run.sh"
        );

        // Multiple vars in one command
        assert_eq!(
            render_command_for_makefile("${{ CMD }} --platform ${{ PLATFORM }}"),
            "$(CMD) --platform $(PLATFORM)"
        );

        // Existing Make variable references are preserved
        assert_eq!(
            render_command_for_makefile("$(MAKE) -C build all $(MAKEFLAGS)"),
            "$(MAKE) -C build all $(MAKEFLAGS)"
        );

        // Command without any variables is unchanged
        assert_eq!(
            render_command_for_makefile("cd repo && ./build.sh"),
            "cd repo && ./build.sh"
        );

        // Unclosed ${{ is left unchanged
        assert_eq!(
            render_command_for_makefile("echo ${{ NOCLOSE"),
            "echo ${{ NOCLOSE"
        );
    }

    #[test]
    fn test_manifest_vars_workspace_reference() {
        // ${{ WORKSPACE }} in variable values must become $(WORKSPACE) so Make
        // can resolve the workspace path at build time.
        let mut vars = std::collections::HashMap::new();
        vars.insert(
            "TOOLCHAIN_PATH".to_string(),
            "${{ WORKSPACE }}/toolchains/aarch64-bm/bin".to_string(),
        );
        vars.insert(
            "PLATFORMS_DIR".to_string(),
            "${{ WORKSPACE }}/platforms".to_string(),
        );

        let config = config::SdkConfig {
            gits: vec![],
            variables: Some(vars),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        assert!(
            makefile.contains("TOOLCHAIN_PATH ?= $(WORKSPACE)/toolchains/aarch64-bm/bin"),
            "Expected WORKSPACE reference converted to Make variable, got:\n{}",
            makefile
        );
        assert!(
            makefile.contains("PLATFORMS_DIR ?= $(WORKSPACE)/platforms"),
            "Expected WORKSPACE reference converted to Make variable, got:\n{}",
            makefile
        );
        // Raw ${{ }} syntax must not survive into the generated Makefile.
        assert!(
            !makefile.contains("${{"),
            "Raw ${{{{ }}}} syntax should not appear in Makefile, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_manifest_vars_dollar_escape() {
        // `$$` in a variable value is a literal `$` for Make and must reach
        // the Makefile as written, even when the name after it is a host
        // env var that cim could expand.
        std::env::set_var("CIM_TEST_MK_DOLLAR_ESCAPE", "/expanded");
        let mut vars = std::collections::HashMap::new();
        vars.insert("JOBS".to_string(), "-j$$(nproc)".to_string());
        vars.insert(
            "SHELL_REF".to_string(),
            "$$CIM_TEST_MK_DOLLAR_ESCAPE/bin".to_string(),
        );
        vars.insert(
            "SHELL_BRACED".to_string(),
            "$${CIM_TEST_MK_DOLLAR_ESCAPE}/bin".to_string(),
        );

        let config = config::SdkConfig {
            gits: vec![],
            variables: Some(vars),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        for line in [
            "JOBS ?= -j$$(nproc)",
            "SHELL_REF ?= $$CIM_TEST_MK_DOLLAR_ESCAPE/bin",
            "SHELL_BRACED ?= $${CIM_TEST_MK_DOLLAR_ESCAPE}/bin",
        ] {
            assert!(
                makefile.contains(line),
                "Expected '{}', got:\n{}",
                line,
                makefile
            );
        }
        assert!(!makefile.contains("/expanded"), "got:\n{}", makefile);
    }

    #[test]
    fn test_manifest_vars_arbitrary_make_variable_reference() {
        // Any ${{ VAR }} (not just WORKSPACE) in a variable value must be
        // converted to $(VAR), enabling cross-variable composition.
        let mut vars = std::collections::HashMap::new();
        vars.insert("BASE".to_string(), "/opt/sdk".to_string());
        vars.insert("DERIVED".to_string(), "${{ BASE }}/extras".to_string());

        let config = config::SdkConfig {
            gits: vec![],
            variables: Some(vars),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        assert!(
            makefile.contains("DERIVED ?= $(BASE)/extras"),
            "Expected cross-variable reference converted to Make form, got:\n{}",
            makefile
        );
        assert!(
            !makefile.contains("${{"),
            "Raw ${{{{ }}}} syntax should not appear in Makefile, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_makefile_include_with_workspace_reference() {
        // ${{ WORKSPACE }} in makefile_include paths must become $(WORKSPACE).
        let config = config::SdkConfig {
            gits: vec![],
            makefile_include: Some(config::MakefileInclude::Legacy(vec![
                "include ${{ WORKSPACE }}/shared/common.mk".to_string(),
                "include platform/board.mk".to_string(),
            ])),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        assert!(
            makefile.contains("-include $(WORKSPACE)/shared/common.mk"),
            "Expected WORKSPACE in include path converted, got:\n{}",
            makefile
        );
        // Plain include paths must still work unchanged.
        assert!(
            makefile.contains("-include platform/board.mk"),
            "Expected plain include path unchanged, got:\n{}",
            makefile
        );
        assert!(
            !makefile.contains("${{"),
            "Raw ${{{{ }}}} syntax should not appear in Makefile, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_generate_makefile_with_variables() {
        let mut vars = std::collections::HashMap::new();
        vars.insert(
            "DOCKER_DEFAULT_PLATFORM".to_string(),
            "linux/amd64".to_string(),
        );

        let config = config::SdkConfig {
            install: Some(vec![config::InstallConfig {
                name: "devcontainer".to_string(),
                depends_on: None,
                sentinel: Some(true),
                commands: Some(vec![
                    "cd repo && DOCKER_DEFAULT_PLATFORM=${{ DOCKER_DEFAULT_PLATFORM }} ./run.sh --new".to_string(),
                ]),
                depends_on_gits: None,
                os: None,
            }]),
            gits: vec![],
            variables: Some(vars),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        let workspace_index = makefile
            .find(WORKSPACE_VARIABLE)
            .expect("WORKSPACE variable should be emitted");
        let manifest_var_index = makefile
            .find("DOCKER_DEFAULT_PLATFORM ?= linux/amd64")
            .expect("manifest variable should be emitted");

        assert!(
            workspace_index < manifest_var_index,
            "WORKSPACE should be emitted before manifest variables, got:\n{}",
            makefile
        );

        // ?= assignment emitted for the manifest variable
        assert!(
            makefile.contains("DOCKER_DEFAULT_PLATFORM ?= linux/amd64"),
            "Expected ?= assignment in Makefile, got:\n{}",
            makefile
        );

        // ${{ VAR }} in install command becomes $(VAR)
        assert!(
            makefile.contains("$(DOCKER_DEFAULT_PLATFORM)"),
            "Expected Make variable reference in command, got:\n{}",
            makefile
        );

        // The raw ${{ }} syntax should NOT appear in the output
        assert!(
            !makefile.contains("${{"),
            "Raw manifest variable syntax should not appear in Makefile"
        );
    }

    #[test]
    fn test_variables_before_includes() {
        let mut vars = std::collections::HashMap::new();
        vars.insert("PLATFORMS_ROOT".to_string(), "platforms".to_string());

        let config = config::SdkConfig {
            gits: vec![],
            makefile_include: Some(config::MakefileInclude::Legacy(vec![
                "include build/extra.mk".to_string(),
            ])),
            variables: Some(vars),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        let vars_pos = makefile.find("?=").expect("variables block missing");
        let include_pos = makefile.find("-include").expect("include block missing");
        assert!(
            vars_pos < include_pos,
            "Expected variables before -include, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_default_goal_is_all_without_includes() {
        let config = config::SdkConfig {
            gits: vec![],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        assert_eq!(
            makefile.matches(".DEFAULT_GOAL := all\n").count(),
            1,
            "Expected exactly one '.DEFAULT_GOAL := all', got:\n{}",
            makefile
        );
        let goal_pos = makefile.find(".DEFAULT_GOAL").unwrap();
        let all_pos = makefile.find("\nall:").expect("all target missing");
        assert!(goal_pos < all_pos);
    }

    #[test]
    fn test_default_goal_before_includes() {
        // Included fragments define targets before `all:`; without an
        // explicit default goal the first fragment target would win.
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(
            build_dir.join("drivers.mk"),
            "drivers-check:\n\t@true\ndrivers-build:\n\t@true\n",
        )
        .unwrap();

        let git = config::GitConfig {
            name: "drivers".to_string(),
            url: "https://github.com/test/drivers.git".to_string(),
            commit: "main".to_string(),
            ..Default::default()
        };
        let config = config::SdkConfig {
            gits: vec![git],
            makefile_include: Some(config::MakefileInclude::Legacy(vec![
                "include build/extra.mk".to_string(),
            ])),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, true, Some(tmp.path()));

        let goal_pos = makefile
            .find(".DEFAULT_GOAL := all\n")
            .expect("default goal missing");
        let include_pos = makefile.find("-include").expect("include block missing");
        let all_pos = makefile.find("\nall:").expect("all target missing");
        assert!(
            goal_pos < include_pos && include_pos < all_pos,
            "Expected .DEFAULT_GOAL before -include lines and all:, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_generate_makefile_with_dividers() {
        let git_config = config::GitConfig {
            name: "test-repo".to_string(),
            url: "https://github.com/test/repo.git".to_string(),
            commit: "main".to_string(),
            build: Some(vec!["make".to_string()]),
            ..Default::default()
        };

        let mut vars = std::collections::HashMap::new();
        vars.insert("MY_VAR".to_string(), "value".to_string());

        let config = config::SdkConfig {
            install: Some(vec![config::InstallConfig {
                name: "my-tool".to_string(),
                depends_on: None,
                sentinel: Some(true),
                commands: Some(vec!["echo install".to_string()]),
                depends_on_gits: None,
                os: None,
            }]),
            gits: vec![git_config],
            makefile_include: Some(config::MakefileInclude::Legacy(vec![
                "include extra.mk".to_string()
            ])),
            variables: Some(vars),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, true, None);

        // Verify divider banners are present
        assert!(
            makefile.contains("# Workspace and manifest variables\n"),
            "Expected 'Workspace and manifest variables' divider, got:\n{}",
            makefile
        );
        assert!(
            makefile.contains("# Makefile includes\n"),
            "Expected 'Makefile includes' divider, got:\n{}",
            makefile
        );
        assert!(
            makefile.contains("# High-level SDK targets\n"),
            "Expected 'High-level SDK targets' divider, got:\n{}",
            makefile
        );
        assert!(
            makefile.contains("# Installation targets\n"),
            "Expected 'Installation targets' divider, got:\n{}",
            makefile
        );
        assert!(
            makefile.contains("# Git repository targets\n"),
            "Expected 'Git repository targets' divider, got:\n{}",
            makefile
        );

        // Verify the divider format uses 80-char # lines
        assert!(
            makefile.contains("################################################################################\n# Workspace and manifest variables\n################################################################################"),
            "Expected full divider banner format"
        );
    }

    #[test]
    fn test_generate_makefile_without_dividers() {
        let git_config = config::GitConfig {
            name: "test-repo".to_string(),
            url: "https://github.com/test/repo.git".to_string(),
            commit: "main".to_string(),
            build: Some(vec!["make".to_string()]),
            ..Default::default()
        };

        let mut vars = std::collections::HashMap::new();
        vars.insert("MY_VAR".to_string(), "value".to_string());

        let config = config::SdkConfig {
            install: Some(vec![config::InstallConfig {
                name: "my-tool".to_string(),
                depends_on: None,
                sentinel: Some(true),
                commands: Some(vec!["echo install".to_string()]),
                depends_on_gits: None,
                os: None,
            }]),
            gits: vec![git_config],
            makefile_include: Some(config::MakefileInclude::Legacy(vec![
                "include extra.mk".to_string()
            ])),
            variables: Some(vars),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        // Verify no divider banners are present
        assert!(
            !makefile.contains("########"),
            "Expected no divider banners when dividers=false, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_makefile_divider_format() {
        let divider = makefile_divider("Test Section");
        assert_eq!(
            divider,
            "################################################################################\n\
             # Test Section\n\
             ################################################################################\n"
        );
    }

    // -------------------------------------------------------------------------
    // Tests for automatic per-git build/<name>.mk discovery
    // -------------------------------------------------------------------------

    #[test]
    fn test_discover_git_mk_files_none_present() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let gits = vec![config::GitConfig {
            name: "u-boot".to_string(),
            url: "https://example.com/u-boot.git".to_string(),
            commit: "main".to_string(),
            ..Default::default()
        }];
        let found = discover_git_mk_files(tmp.path(), &gits, &config::build_folders(&None), &[]);
        assert!(
            found.is_empty(),
            "Expected no mk files when build/ dir is absent"
        );
    }

    #[test]
    fn test_discover_git_mk_files_one_present() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(build_dir.join("u-boot.mk"), "# u-boot rules\n").expect("write u-boot.mk");

        let gits = vec![
            config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            },
            config::GitConfig {
                name: "linux".to_string(),
                url: "https://example.com/linux.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            },
        ];

        let found = discover_git_mk_files(tmp.path(), &gits, &config::build_folders(&None), &[]);
        assert_eq!(found, vec!["build/u-boot.mk".to_string()]);
    }

    #[test]
    fn test_discover_git_mk_files_multiple_present() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(build_dir.join("u-boot.mk"), "").expect("write u-boot.mk");
        std::fs::write(build_dir.join("linux.mk"), "").expect("write linux.mk");

        let gits = vec![
            config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            },
            config::GitConfig {
                name: "linux".to_string(),
                url: "https://example.com/linux.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            },
            config::GitConfig {
                name: "trusted-firmware-a".to_string(),
                url: "https://example.com/tfa.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            },
        ];

        let found = discover_git_mk_files(tmp.path(), &gits, &config::build_folders(&None), &[]);
        assert_eq!(found.len(), 2);
        assert!(found.contains(&"build/u-boot.mk".to_string()));
        assert!(found.contains(&"build/linux.mk".to_string()));
    }

    #[test]
    fn test_generate_makefile_auto_includes_git_mk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(
            build_dir.join("u-boot.mk"),
            "u-boot-build:\n\t$(MAKE) -C u-boot\n",
        )
        .expect("write u-boot.mk");

        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "main".to_string(),
                build: Some(vec!["$(MAKE) u-boot-build".to_string()]),
                ..Default::default()
            }],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, Some(tmp.path()));

        assert!(
            makefile.contains("-include build/u-boot.mk"),
            "Expected auto-include for u-boot.mk, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_generate_makefile_no_auto_includes_when_mk_absent() {
        let tmp = tempfile::tempdir().expect("tempdir");

        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "main".to_string(),
                build: Some(vec!["$(MAKE) -C u-boot".to_string()]),
                ..Default::default()
            }],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, Some(tmp.path()));

        assert!(
            !makefile.contains("-include build/u-boot.mk"),
            "Expected no auto-include when u-boot.mk is absent, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_auto_includes_after_explicit_includes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(build_dir.join("u-boot.mk"), "").expect("write u-boot.mk");

        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            }],
            makefile_include: Some(config::MakefileInclude::Legacy(vec![
                "include shared/platform.mk".to_string(),
            ])),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, Some(tmp.path()));

        let explicit_pos = makefile
            .find("-include shared/platform.mk")
            .expect("explicit include missing");
        let auto_pos = makefile
            .find("-include build/u-boot.mk")
            .expect("auto-include missing");

        assert!(
            explicit_pos < auto_pos,
            "Expected explicit includes before auto-discovered ones, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_auto_includes_with_dividers() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(build_dir.join("linux.mk"), "").expect("write linux.mk");

        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "linux".to_string(),
                url: "https://example.com/linux.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, true, Some(tmp.path()));

        assert!(
            makefile.contains("# Makefile includes\n"),
            "Expected 'Makefile includes' divider for auto-discovered file, got:\n{}",
            makefile
        );
        assert!(
            makefile.contains("-include build/linux.mk"),
            "Expected auto-include for linux.mk, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_auto_includes_variables_before_auto_includes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(build_dir.join("u-boot.mk"), "").expect("write u-boot.mk");

        let mut vars = std::collections::HashMap::new();
        vars.insert(
            "CROSS_COMPILE".to_string(),
            "aarch64-linux-gnu-".to_string(),
        );

        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            }],
            variables: Some(vars),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, Some(tmp.path()));

        let vars_pos = makefile.find("?=").expect("variables block missing");
        let include_pos = makefile
            .find("-include build/u-boot.mk")
            .expect("auto-include missing");

        assert!(
            vars_pos < include_pos,
            "Expected variables before auto-discovered -include lines, got:\n{}",
            makefile
        );
    }

    // -------------------------------------------------------------------------
    // Tests for build_folder configuration key
    // -------------------------------------------------------------------------

    #[test]
    fn test_build_folder_overrides_default_build_dir() {
        // When build_folder is set, fragments are looked up under that folder
        // instead of the default "build/" directory.
        let tmp = tempfile::tempdir().expect("tempdir");
        let custom_dir = tmp.path().join("mk-files");
        std::fs::create_dir_all(&custom_dir).expect("create mk-files dir");
        std::fs::write(custom_dir.join("u-boot.mk"), "# custom location\n")
            .expect("write u-boot.mk");

        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            }],
            build_folder: Some(vec!["mk-files".to_string()]),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, Some(tmp.path()));

        assert!(
            makefile.contains("-include mk-files/u-boot.mk"),
            "Expected auto-include from custom folder, got:\n{}",
            makefile
        );
        assert!(
            !makefile.contains("-include build/u-boot.mk"),
            "Expected no auto-include from default build/ folder, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_build_folder_not_found_in_default_dir() {
        // When build_folder is set and the fragment exists in build/ but not in
        // the configured folder, the fragment must NOT be included.
        let tmp = tempfile::tempdir().expect("tempdir");
        // Put the .mk file in the default build/ dir only
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(build_dir.join("u-boot.mk"), "").expect("write u-boot.mk");

        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            }],
            build_folder: Some(vec!["other-dir".to_string()]),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, Some(tmp.path()));

        assert!(
            !makefile.contains("-include"),
            "Expected no auto-include when .mk absent from configured folder, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_discover_git_mk_files_custom_folder() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let custom_dir = tmp.path().join("fragments");
        std::fs::create_dir_all(&custom_dir).expect("create fragments dir");
        std::fs::write(custom_dir.join("linux.mk"), "").expect("write linux.mk");

        let gits = vec![
            config::GitConfig {
                name: "linux".to_string(),
                url: "https://example.com/linux.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            },
            config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            },
        ];

        let found = discover_git_mk_files(tmp.path(), &gits, &["fragments".to_string()], &[]);
        assert_eq!(found, vec!["fragments/linux.mk".to_string()]);
    }

    #[test]
    fn test_build_folder_absolute_path() {
        // An absolute path in build_folder is used directly for the FS check
        // and emitted verbatim in the -include directive.
        let tmp = tempfile::tempdir().expect("tempdir");
        let abs_dir = tmp.path().join("abs-fragments");
        std::fs::create_dir_all(&abs_dir).expect("create abs-fragments dir");
        std::fs::write(abs_dir.join("u-boot.mk"), "").expect("write u-boot.mk");

        let abs_path = abs_dir.to_str().unwrap().to_string();

        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            }],
            build_folder: Some(vec![abs_path.clone()]),
            ..Default::default()
        };

        // Use a *different* directory as the workspace root so we can confirm
        // the absolute path is used for the check rather than workspace-relative.
        let other_ws = tempfile::tempdir().expect("other workspace tempdir");
        let makefile = generate_makefile_content(&config, false, Some(other_ws.path()));

        let expected = format!("-include {}/u-boot.mk", abs_path);
        assert!(
            makefile.contains(&expected),
            "Expected absolute-path include '{}', got:\n{}",
            expected,
            makefile
        );
    }

    #[test]
    fn test_build_folder_workspace_variable_reference() {
        // ${{ WORKSPACE }}/fragments → file-system check uses the real path;
        // the Makefile include directive becomes $(WORKSPACE)/fragments/<name>.mk.
        let tmp = tempfile::tempdir().expect("tempdir");
        let fragments_dir = tmp.path().join("fragments");
        std::fs::create_dir_all(&fragments_dir).expect("create fragments dir");
        std::fs::write(fragments_dir.join("u-boot.mk"), "").expect("write u-boot.mk");

        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            }],
            build_folder: Some(vec!["${{ WORKSPACE }}/fragments".to_string()]),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, Some(tmp.path()));

        assert!(
            makefile.contains("-include $(WORKSPACE)/fragments/u-boot.mk"),
            "Expected Make-variable include for ${{{{ WORKSPACE }}}}/fragments, got:\n{}",
            makefile
        );
        // The raw ${{ }} syntax must not appear in the output.
        assert!(
            !makefile.contains("${{"),
            "Raw ${{{{ }}}} syntax must not appear in Makefile, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_resolve_build_folder_for_check_relative() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let result = resolve_build_folder_for_check(tmp.path(), "my-dir");
        assert_eq!(result, tmp.path().join("my-dir"));
    }

    #[test]
    fn test_resolve_build_folder_for_check_absolute() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let abs = tmp.path().join("abs").to_string_lossy().to_string();
        let result = resolve_build_folder_for_check(tmp.path(), &abs);
        assert_eq!(result, std::path::PathBuf::from(&abs));
    }

    #[test]
    fn test_resolve_build_folder_for_check_workspace_var() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let raw = "${{ WORKSPACE }}/sub";
        let result = resolve_build_folder_for_check(tmp.path(), raw);
        assert_eq!(result, tmp.path().join("sub"));
    }

    // -------------------------------------------------------------------------
    // Tests for makefile_include exclude (config-based fragment suppression)
    // -------------------------------------------------------------------------

    #[test]
    fn test_makefile_include_structured_exclude_named() {
        // Structured form with exclude: only the named repos are suppressed;
        // others are still auto-discovered and included.
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(build_dir.join("qemu.mk"), "").expect("write qemu.mk");
        std::fs::write(build_dir.join("trusted-services.mk"), "")
            .expect("write trusted-services.mk");

        let config = config::SdkConfig {
            gits: vec![
                config::GitConfig {
                    name: "qemu".to_string(),
                    url: "https://example.com/qemu.git".to_string(),
                    commit: "main".to_string(),
                    ..Default::default()
                },
                config::GitConfig {
                    name: "trusted-services".to_string(),
                    url: "https://example.com/ts.git".to_string(),
                    commit: "main".to_string(),
                    ..Default::default()
                },
            ],
            makefile_include: Some(config::MakefileInclude::Structured(
                config::MakefileIncludeConfig {
                    files: vec![],
                    exclude: vec!["qemu".to_string()],
                },
            )),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, Some(tmp.path()));

        assert!(
            !makefile.contains("-include build/qemu.mk"),
            "Expected qemu.mk excluded, got:\n{}",
            makefile
        );
        assert!(
            makefile.contains("-include build/trusted-services.mk"),
            "Expected trusted-services.mk still included, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_makefile_include_structured_exclude_all_listed() {
        // When all repo names are listed in exclude, no auto-discovered
        // fragments appear in the generated Makefile.
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(build_dir.join("qemu.mk"), "").expect("write qemu.mk");
        std::fs::write(build_dir.join("trusted-services.mk"), "")
            .expect("write trusted-services.mk");

        let config = config::SdkConfig {
            gits: vec![
                config::GitConfig {
                    name: "qemu".to_string(),
                    url: "https://example.com/qemu.git".to_string(),
                    commit: "main".to_string(),
                    ..Default::default()
                },
                config::GitConfig {
                    name: "trusted-services".to_string(),
                    url: "https://example.com/ts.git".to_string(),
                    commit: "main".to_string(),
                    ..Default::default()
                },
            ],
            makefile_include: Some(config::MakefileInclude::Structured(
                config::MakefileIncludeConfig {
                    files: vec![],
                    exclude: vec!["qemu".to_string(), "trusted-services".to_string()],
                },
            )),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, Some(tmp.path()));

        assert!(
            !makefile.contains("-include build/qemu.mk"),
            "Expected qemu.mk suppressed, got:\n{}",
            makefile
        );
        assert!(
            !makefile.contains("-include build/trusted-services.mk"),
            "Expected trusted-services.mk suppressed, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_makefile_include_structured_files_and_exclude() {
        // Structured form: explicit file includes AND named exclude work together.
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(build_dir.join("qemu.mk"), "").expect("write qemu.mk");
        std::fs::write(build_dir.join("trusted-services.mk"), "")
            .expect("write trusted-services.mk");

        let config = config::SdkConfig {
            gits: vec![
                config::GitConfig {
                    name: "qemu".to_string(),
                    url: "https://example.com/qemu.git".to_string(),
                    commit: "main".to_string(),
                    ..Default::default()
                },
                config::GitConfig {
                    name: "trusted-services".to_string(),
                    url: "https://example.com/ts.git".to_string(),
                    commit: "main".to_string(),
                    ..Default::default()
                },
            ],
            makefile_include: Some(config::MakefileInclude::Structured(
                config::MakefileIncludeConfig {
                    files: vec!["include extra.mk".to_string()],
                    exclude: vec!["qemu".to_string()],
                },
            )),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, Some(tmp.path()));

        assert!(
            makefile.contains("-include extra.mk"),
            "Expected explicit include present, got:\n{}",
            makefile
        );
        assert!(
            !makefile.contains("-include build/qemu.mk"),
            "Expected qemu.mk excluded, got:\n{}",
            makefile
        );
        assert!(
            makefile.contains("-include build/trusted-services.mk"),
            "Expected trusted-services.mk still included, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_makefile_include_legacy_no_exclude() {
        // Legacy form: list of include directives, no exclusion applied.
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(build_dir.join("u-boot.mk"), "").expect("write u-boot.mk");

        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            }],
            makefile_include: Some(config::MakefileInclude::Legacy(vec![
                "include platform.mk".to_string()
            ])),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, Some(tmp.path()));

        // Explicit include present
        assert!(
            makefile.contains("-include platform.mk"),
            "Expected explicit include present, got:\n{}",
            makefile
        );
        // Auto-discovered fragment still included (legacy → no exclusion)
        assert!(
            makefile.contains("-include build/u-boot.mk"),
            "Expected auto-include for u-boot.mk with legacy form, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_makefile_include_deserialization_legacy() {
        // The bare-list YAML form must deserialise into the Legacy variant.
        let yaml = "mirror: /tmp/mirror\ngits: []\nmakefile_include:\n  - include extra.mk\n";
        let config: config::SdkConfig = noyalib::from_str(yaml).expect("parse yaml");
        match config
            .makefile_include
            .as_ref()
            .expect("makefile_include absent")
        {
            config::MakefileInclude::Legacy(files) => {
                assert_eq!(files, &["include extra.mk".to_string()]);
            }
            config::MakefileInclude::Structured(_) => {
                panic!("Expected Legacy variant for bare-list YAML form");
            }
        }
    }

    #[test]
    fn test_makefile_include_deserialization_structured() {
        // The structured YAML form must deserialise into the Structured variant.
        let yaml = "mirror: /tmp/mirror\ngits: []\nmakefile_include:\n  files:\n    - include extra.mk\n  exclude:\n    - qemu\n    - trusted-services\n";
        let config: config::SdkConfig = noyalib::from_str(yaml).expect("parse yaml");
        match config
            .makefile_include
            .as_ref()
            .expect("makefile_include absent")
        {
            config::MakefileInclude::Structured(c) => {
                assert_eq!(c.files, vec!["include extra.mk".to_string()]);
                assert_eq!(
                    c.exclude,
                    vec!["qemu".to_string(), "trusted-services".to_string()]
                );
            }
            config::MakefileInclude::Legacy(_) => {
                panic!("Expected Structured variant for map YAML form");
            }
        }
    }

    #[test]
    fn test_makefile_include_deserialization_exclude_only() {
        // Structured form with only exclude (no files) must deserialise correctly.
        let yaml = "mirror: /tmp/mirror\ngits: []\nmakefile_include:\n  exclude:\n    - qemu\n";
        let config: config::SdkConfig = noyalib::from_str(yaml).expect("parse yaml");
        match config
            .makefile_include
            .as_ref()
            .expect("makefile_include absent")
        {
            config::MakefileInclude::Structured(c) => {
                assert!(c.files.is_empty(), "Expected empty files list");
                assert_eq!(c.exclude, vec!["qemu".to_string()]);
            }
            config::MakefileInclude::Legacy(_) => {
                panic!("Expected Structured variant for exclude-only YAML form");
            }
        }
    }

    #[test]
    fn test_generate_makefile_with_auto_dir_vars() {
        let config = config::SdkConfig {
            gits: vec![
                config::GitConfig {
                    name: "u-boot".to_string(),
                    url: "https://example.com/u-boot.git".to_string(),
                    commit: "master".to_string(),
                    ..Default::default()
                },
                config::GitConfig {
                    name: "linux-stable".to_string(),
                    url: "https://example.com/linux.git".to_string(),
                    commit: "v6.1".to_string(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);
        assert!(
            makefile.contains("U_BOOT_DIR := $(WORKSPACE)/u-boot"),
            "Missing U_BOOT_DIR in:\n{}",
            makefile
        );
        assert!(
            makefile.contains("LINUX_STABLE_DIR := $(WORKSPACE)/linux-stable"),
            "Missing LINUX_STABLE_DIR in:\n{}",
            makefile
        );
        assert!(
            makefile.contains("# Auto-generated directory variables from gits"),
            "Missing auto-generated comment in:\n{}",
            makefile
        );
    }

    #[test]
    fn test_generate_makefile_dir_vars_before_user_vars() {
        let mut user_vars = std::collections::HashMap::new();
        user_vars.insert(
            "MY_VAR".to_string(),
            "${{ WORKSPACE }}/something".to_string(),
        );

        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "master".to_string(),
                ..Default::default()
            }],
            variables: Some(user_vars),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);
        let dir_var_pos = makefile
            .find("U_BOOT_DIR :=")
            .expect("U_BOOT_DIR not found");
        let user_var_pos = makefile.find("MY_VAR ?=").expect("MY_VAR not found");
        assert!(
            dir_var_pos < user_var_pos,
            "Auto-generated DIR vars should appear before user-defined vars"
        );
    }

    #[test]
    fn test_generate_makefile_dir_var_user_override_suppresses() {
        let mut user_vars = std::collections::HashMap::new();
        user_vars.insert(
            "U_BOOT_DIR".to_string(),
            "${{ WORKSPACE }}/custom/u-boot".to_string(),
        );

        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "master".to_string(),
                ..Default::default()
            }],
            variables: Some(user_vars),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);
        // Should NOT have auto-generated section since user overrides
        assert!(
            !makefile.contains("# Auto-generated directory variables from gits"),
            "Auto-generated section should be suppressed when user overrides all DIR vars"
        );
        // User-defined var should be present with ?= syntax
        assert!(
            makefile.contains("U_BOOT_DIR ?= $(WORKSPACE)/custom/u-boot"),
            "User-defined U_BOOT_DIR should use ?= syntax:\n{}",
            makefile
        );
    }

    #[test]
    fn test_generate_makefile_dir_var_uses_immediate_assignment() {
        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "zephyrproject/zephyr".to_string(),
                url: "https://example.com/zephyr.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);
        assert!(
            makefile.contains("ZEPHYR_DIR := $(WORKSPACE)/zephyrproject/zephyr"),
            "Expected path-based name to produce correct DIR var:\n{}",
            makefile
        );
        // Verify it uses := not ?=
        assert!(
            !makefile.contains("ZEPHYR_DIR ?="),
            "Auto-generated DIR vars should use := not ?="
        );
    }

    // -------------------------------------------------------------------------
    // Tests for overlay phase target auto-wiring
    // -------------------------------------------------------------------------

    #[test]
    fn test_discover_overlay_phase_targets_finds_matching_targets() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(
            build_dir.join("u-boot.mk"),
            ".PHONY: u-boot-build u-boot-clean\nu-boot-build:\n\t@echo building u-boot\n\nu-boot-clean:\n\t@echo cleaning u-boot\n",
        )
        .expect("write u-boot.mk");

        let gits = vec![config::GitConfig {
            name: "u-boot".to_string(),
            url: "https://example.com/u-boot.git".to_string(),
            commit: "main".to_string(),
            ..Default::default()
        }];

        let phases = config::default_phases();
        let phase_deps = discover_overlay_phase_targets(
            tmp.path(),
            &gits,
            &config::build_folders(&None),
            &[],
            &phases,
        );
        assert_eq!(
            phase_deps.get("build"),
            Some(&vec!["u-boot-build".to_string()])
        );
        assert_eq!(
            phase_deps.get("clean"),
            Some(&vec!["u-boot-clean".to_string()])
        );
        assert!(!phase_deps.contains_key("test"));
        assert!(!phase_deps.contains_key("flash"));
        assert!(!phase_deps.contains_key("envsetup"));
    }

    #[test]
    fn test_discover_overlay_phase_targets_no_match() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        // Overlay defines generic targets, not <repo>-<phase> style
        std::fs::write(build_dir.join("linux.mk"), "all:\n\t@echo all\n").expect("write linux.mk");

        let gits = vec![config::GitConfig {
            name: "linux".to_string(),
            url: "https://example.com/linux.git".to_string(),
            commit: "main".to_string(),
            ..Default::default()
        }];

        let phases = config::default_phases();
        let phase_deps = discover_overlay_phase_targets(
            tmp.path(),
            &gits,
            &config::build_folders(&None),
            &[],
            &phases,
        );
        assert!(
            phase_deps.is_empty(),
            "Expected no phase deps when overlay lacks <repo>-<phase> targets"
        );
    }

    #[test]
    fn test_discover_overlay_phase_targets_path_git_name() {
        // Repo name contains a path separator ("zephyrproject/zephyr").
        // The .mk file lives at build/zephyrproject/zephyr.mk and its targets
        // are named "zephyr-build" etc. (basename only, not full path).
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build").join("zephyrproject");
        std::fs::create_dir_all(&build_dir).expect("create build/zephyrproject dir");
        std::fs::write(
            build_dir.join("zephyr.mk"),
            ".PHONY: zephyr-build zephyr-clean zephyr-flash zephyr-envsetup\n\
             zephyr-build:\n\t@echo build\n\n\
             zephyr-clean:\n\t@echo clean\n\n\
             zephyr-flash:\n\t@echo flash\n\n\
             zephyr-envsetup:\n\t@echo envsetup\n",
        )
        .expect("write zephyr.mk");

        let gits = vec![config::GitConfig {
            name: "zephyrproject/zephyr".to_string(),
            url: "https://github.com/zephyrproject-rtos/zephyr".to_string(),
            commit: "main".to_string(),
            ..Default::default()
        }];

        let phases = config::default_phases();
        let phase_deps = discover_overlay_phase_targets(
            tmp.path(),
            &gits,
            &config::build_folders(&None),
            &[],
            &phases,
        );
        assert_eq!(
            phase_deps.get("build"),
            Some(&vec!["zephyr-build".to_string()])
        );
        assert_eq!(
            phase_deps.get("clean"),
            Some(&vec!["zephyr-clean".to_string()])
        );
        assert_eq!(
            phase_deps.get("flash"),
            Some(&vec!["zephyr-flash".to_string()])
        );
        assert_eq!(
            phase_deps.get("envsetup"),
            Some(&vec!["zephyr-envsetup".to_string()])
        );
    }

    #[test]
    fn test_generate_makefile_overlay_build_deps() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(
            build_dir.join("u-boot.mk"),
            "u-boot-build:\n\t$(MAKE) -C u-boot\n",
        )
        .expect("write u-boot.mk");

        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "main".to_string(),
                build: Some(vec!["@echo Top-level build".to_string()]),
                ..Default::default()
            }],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, Some(tmp.path()));

        assert!(
            makefile.contains("sdk-build: u-boot-build"),
            "Expected sdk-build to depend on u-boot-build, got:\n{}",
            makefile
        );
        assert!(
            makefile.contains("\t@echo Top-level build"),
            "Expected top-level build commands to be preserved"
        );
    }

    #[test]
    fn test_generate_makefile_overlay_clean_without_sdk_config() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(
            build_dir.join("linux.mk"),
            "linux-clean:\n\t$(MAKE) -C linux clean\n",
        )
        .expect("write linux.mk");

        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "linux".to_string(),
                url: "https://example.com/linux.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, Some(tmp.path()));

        assert!(
            makefile.contains("sdk-clean: linux-clean"),
            "Expected sdk-clean to depend on linux-clean when no sdk.yml clean section, got:\n{}",
            makefile
        );
        // Should NOT contain the fallback echo message when overlay deps exist
        assert!(
            !makefile.contains("No clean commands defined in sdk.yml"),
            "Fallback message should be suppressed when overlay deps exist"
        );
    }

    #[test]
    fn test_generate_makefile_overlay_test_creates_sdk_test() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(build_dir.join("zephyr.mk"), "zephyr-test:\n\twest test\n")
            .expect("write zephyr.mk");

        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "zephyr".to_string(),
                url: "https://example.com/zephyr.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, Some(tmp.path()));

        assert!(
            makefile.contains(".PHONY: all sdk-test"),
            "Expected sdk-test in PHONY when overlay test target exists"
        );
        assert!(
            makefile.contains("sdk-test: zephyr-test"),
            "Expected sdk-test to depend on zephyr-test, got:\n{}",
            makefile
        );
        assert!(
            makefile.contains("all: sdk-build sdk-test"),
            "Expected all target to include sdk-test when overlay test exists"
        );
    }

    #[test]
    fn test_generate_makefile_overlay_multiple_repos_mixed_phases() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(
            build_dir.join("u-boot.mk"),
            "u-boot-build:\n\t@echo uboot\n",
        )
        .expect("write u-boot.mk");
        std::fs::write(
            build_dir.join("linux.mk"),
            "linux-build:\n\t@echo linux\nlinux-clean:\n\t@echo linux-clean\n",
        )
        .expect("write linux.mk");

        let config = config::SdkConfig {
            gits: vec![
                config::GitConfig {
                    name: "u-boot".to_string(),
                    url: "https://example.com/u-boot.git".to_string(),
                    commit: "main".to_string(),
                    ..Default::default()
                },
                config::GitConfig {
                    name: "linux".to_string(),
                    url: "https://example.com/linux.git".to_string(),
                    commit: "main".to_string(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, Some(tmp.path()));

        assert!(
            makefile.contains("sdk-build: u-boot-build linux-build"),
            "Expected sdk-build to depend on both overlay build targets, got:\n{}",
            makefile
        );
        assert!(
            makefile.contains("sdk-clean: linux-clean"),
            "Expected sdk-clean to depend on linux-clean only, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_generate_makefile_overlay_excluded_repo_ignored() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(
            build_dir.join("u-boot.mk"),
            "u-boot-build:\n\t@echo uboot\n",
        )
        .expect("write u-boot.mk");

        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            }],
            makefile_include: Some(config::MakefileInclude::Structured(
                config::MakefileIncludeConfig {
                    files: vec![],
                    exclude: vec!["u-boot".to_string()],
                },
            )),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, Some(tmp.path()));

        // Because u-boot is excluded, the overlay should not be included and
        // therefore no dependency should be added.
        assert!(
            !makefile.contains("u-boot-build"),
            "Expected excluded repo's overlay target to be ignored, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_generate_makefile_custom_phases() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(
            build_dir.join("u-boot.mk"),
            "u-boot-deploy:\n\t@echo deploying u-boot\n",
        )
        .expect("write u-boot.mk");

        // Custom phases are *added* to the five standard ones
        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            }],
            phases: Some(vec!["deploy".to_string()]),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, Some(tmp.path()));

        // Standard phases are always present
        assert!(
            makefile.contains("sdk-build:"),
            "Expected sdk-build target, got:\n{}",
            makefile
        );
        assert!(
            makefile.contains("sdk-test:"),
            "Expected sdk-test target (standard phase)"
        );
        assert!(
            makefile.contains("sdk-clean:"),
            "Expected sdk-clean target (standard phase)"
        );
        assert!(
            makefile.contains("sdk-flash:"),
            "Expected sdk-flash target (standard phase)"
        );

        // Custom phase added via phases:
        assert!(
            makefile.contains("sdk-deploy: u-boot-deploy"),
            "Expected sdk-deploy to depend on u-boot-deploy, got:\n{}",
            makefile
        );
    }

    #[test]
    fn test_generate_makefile_custom_phase_top_level_target() {
        let config: config::SdkConfig = noyalib::from_str(
            "phases:\n  - prune\nprune:\n  commands: |\n    cim foreach \"echo prune ...\"\n    echo done\n",
        )
        .expect("manifest should parse");

        let makefile = generate_makefile_content(&config, false, None);

        assert!(
            makefile.contains("sdk-prune:"),
            "Expected sdk-prune target, got:\n{}",
            makefile
        );
        assert!(
            makefile.contains("cim foreach \"echo prune ...\""),
            "Expected prune commands in recipe, got:\n{}",
            makefile
        );
        assert!(makefile.contains("echo done"));
    }

    #[test]
    fn test_help_target_default_body_lists_phases_and_installs() {
        let config = config::SdkConfig {
            gits: vec![],
            install: Some(vec![config::InstallConfig {
                name: "ninja".to_string(),
                depends_on: None,
                sentinel: None,
                commands: Some(vec!["echo installing ninja".to_string()]),
                depends_on_gits: None,
                os: None,
            }]),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        // sdk-help is always generated, and always in .PHONY, even with no
        // sdk.yml help: target and no overlay fragments.
        assert!(
            makefile.contains(".PHONY: all sdk-help"),
            "Expected sdk-help in .PHONY even without configuration, got:\n{}",
            makefile
        );
        assert!(makefile.contains("sdk-help:\n"));
        assert!(makefile.contains("\t@echo \"Available targets:\""));
        for phase in config::default_phases() {
            assert!(
                makefile.contains(&format!("\t@echo \"  make sdk-{}\"", phase)),
                "Expected sdk-help to list sdk-{}, got:\n{}",
                phase,
                makefile
            );
        }
        assert!(makefile.contains("\t@echo \"  make install-all\""));
        assert!(makefile.contains("\t@echo \"  make install-ninja\""));
    }

    #[test]
    fn test_help_target_custom_commands_override_default_body() {
        let config = config::SdkConfig {
            gits: vec![],
            help: Some(config::SdkTarget::Commands(vec![
                "@echo Custom help text".to_string()
            ])),
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, None);

        assert!(makefile.contains("sdk-help:\n"));
        assert!(makefile.contains("\t@echo Custom help text"));
        // The default listing must not also be emitted alongside custom commands.
        assert!(!makefile.contains("Available targets:"));
    }

    #[test]
    fn test_help_target_discovers_overlay_fragment() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&build_dir).expect("create build dir");
        std::fs::write(
            build_dir.join("u-boot.mk"),
            "u-boot-help:\n\t@echo u-boot specific help\n",
        )
        .expect("write u-boot.mk");

        let config = config::SdkConfig {
            gits: vec![config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let makefile = generate_makefile_content(&config, false, Some(tmp.path()));

        assert!(
            makefile.contains("sdk-help: u-boot-help"),
            "Expected sdk-help to depend on the discovered u-boot-help fragment, got:\n{}",
            makefile
        );
    }

    // Layered build folders: the last-listed folder with <git>.mk wins

    fn layered_git(name: &str) -> config::GitConfig {
        config::GitConfig {
            name: name.to_string(),
            url: format!("https://example.com/{}.git", name),
            commit: "main".to_string(),
            ..Default::default()
        }
    }

    /// The search order of `build_folder: [build, build-own]`: the later
    /// folder, `build-own`, wins.
    fn layered_folders() -> Vec<String> {
        let folders = config::fragment_folders(
            &[],
            &Some(vec!["build".to_string(), "build-own".to_string()]),
        );
        assert_eq!(folders, vec!["build-own", "build"]);
        folders
    }

    fn write_fragment(root: &std::path::Path, folder: &str, git: &str, content: &str) {
        let dir = root.join(folder);
        std::fs::create_dir_all(&dir).expect("create fragment dir");
        std::fs::write(dir.join(format!("{}.mk", git)), content).expect("write fragment");
    }

    #[test]
    fn test_layered_build_folders_later_fragment_wins() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_fragment(tmp.path(), "build", "app", "app-build:\n");
        write_fragment(tmp.path(), "build", "lib", "lib-build:\n");
        write_fragment(tmp.path(), "build-own", "app", "app-build:\n");
        let gits = vec![layered_git("app"), layered_git("lib")];
        let folders = layered_folders();

        let found = discover_git_mk_files(tmp.path(), &gits, &folders, &[]);
        assert_eq!(found, vec!["build-own/app.mk", "build/lib.mk"]);
    }

    #[test]
    fn test_layered_fragment_that_includes_the_base_keeps_its_targets() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_fragment(tmp.path(), "build", "app", "app-build:\n\t@echo base\n");
        write_fragment(
            tmp.path(),
            "build-own",
            "app",
            "include $(WORKSPACE)/build/app.mk\napp-test:\n\t@echo own\n",
        );
        let gits = vec![layered_git("app")];
        let folders = layered_folders();
        let phases = config::default_phases();

        let phase_deps = discover_overlay_phase_targets(tmp.path(), &gits, &folders, &[], &phases);
        assert_eq!(
            phase_deps.get("build"),
            Some(&vec!["app-build".to_string()])
        );
        assert_eq!(phase_deps.get("test"), Some(&vec!["app-test".to_string()]));
    }

    #[test]
    fn test_layered_fragment_that_replaces_the_base_hides_its_targets() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_fragment(tmp.path(), "build", "app", "app-build:\n\t@echo base\n");
        write_fragment(tmp.path(), "build-own", "app", "app-test:\n\t@echo own\n");
        let gits = vec![layered_git("app")];
        let folders = layered_folders();
        let phases = config::default_phases();

        let phase_deps = discover_overlay_phase_targets(tmp.path(), &gits, &folders, &[], &phases);
        assert!(!phase_deps.contains_key("build"));
        assert_eq!(phase_deps.get("test"), Some(&vec!["app-test".to_string()]));
    }

    #[test]
    fn test_layered_fragment_relative_include_is_relative_to_the_workspace() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_fragment(tmp.path(), "build", "app", "app-build:\n");
        write_fragment(tmp.path(), "build-own", "app", "-include build/app.mk\n");
        let gits = vec![layered_git("app")];
        let folders = layered_folders();
        let phases = config::default_phases();

        let phase_deps = discover_overlay_phase_targets(tmp.path(), &gits, &folders, &[], &phases);
        assert_eq!(
            phase_deps.get("build"),
            Some(&vec!["app-build".to_string()])
        );
    }
}
