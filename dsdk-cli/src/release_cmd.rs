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

use dsdk_cli::download::{
    compute_file_sha256, copy_single_file, download_file_with_cache, expand_glob_pattern,
    generate_cache_path, has_wildcards, DownloadConfig,
};
use dsdk_cli::workspace::{
    copy_dir_recursive, expand_env_vars, expand_manifest_vars_in_config, is_git_source, is_url,
    load_config_with_user_overrides, require_workspace_config,
    resolve_config_source_dir_from_marker, resolve_mirror, WorkspaceMarker, SDK_CONFIG_FILE,
    WORKSPACE_MARKER_FILE,
};

use dsdk_cli::manifest_index::discover_targets;
use dsdk_cli::{config, git_operations, messages};
use regex::Regex;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Bail out unless exactly one of `--tag`/`--genconfig` (or both) was given.
fn validate_release_args(tag: Option<&str>, genconfig: bool, flatten: bool) -> Result<(), ()> {
    if tag.is_none() && !genconfig && !flatten {
        messages::error("Must specify at least one of --tag, --genconfig and --flatten");
        return Err(());
    }
    Ok(())
}

/// A flattened release goes into a new or empty directory, unless `force`
/// is given. Checked before anything is printed or tagged, so a bad path
/// costs nothing.
fn check_flatten_output(output: &Path, force: bool) -> Result<(), String> {
    if !output.exists() {
        return Ok(());
    }
    let non_empty = fs::read_dir(output)
        .map_err(|e| format!("Cannot read {}: {}", output.display(), e))?
        .next()
        .is_some();
    if non_empty && !force {
        return Err(format!(
            "Output directory is not empty: {}\n  Remove it, choose another with --flatten, \
             or use --force to replace it.",
            output.display()
        ));
    }
    Ok(())
}

fn print_release_start_status(tag: Option<&str>, workspace_path: &Path, dry_run: bool) {
    if let Some(tag_str) = tag {
        messages::status(&format!(
            "Creating release {} in workspace: {}",
            tag_str,
            workspace_path.display()
        ));
    } else {
        messages::status(&format!(
            "Generating release configuration in workspace: {}",
            workspace_path.display()
        ));
    }

    if dry_run {
        messages::status("DRY RUN: No actual changes will be made");
    }
}

/// If this workspace's sdk.yml declares extends:, the base target's own
/// gits are already pinned via the explicit extends: version and are
/// released independently, under the base target's own scheme. A derived
/// target's release therefore only touches gits it actually owns: the ones
/// it added directly in its own sdk.yml, or modified via its own overlay:
/// key. Inherited, unmodified base gits are left completely untouched (not
/// tagged, not frozen). This is a no-op (returns `None`) for the large
/// majority of targets that don't use extends: at all.
fn resolve_release_owned_gits(config_path: &Path) -> Result<Option<HashSet<String>>, ()> {
    let extends_scope = load_extends_owned_entries(config_path).map_err(|e| messages::error(&e))?;
    Ok(extends_scope.map(|(base_target, _raw_primary, owned)| {
        messages::status(&format!(
            "Extends '{}': releasing only the {} git(s) it owns",
            base_target,
            owned.gits.len()
        ));
        owned.gits
    }))
}

/// Convert multiple comma-separated glob-like patterns into a single
/// combined alternation regex `(pattern1|pattern2|...)`. Returns `None` if
/// `patterns` is empty/blank, or on regex compile error (error already
/// printed).
fn build_combined_regex(patterns: &[String], pattern_type: &str) -> Option<Regex> {
    if patterns.is_empty() {
        return None;
    }

    // Split comma-separated values and flatten
    let all_patterns: Vec<&str> = patterns
        .iter()
        .flat_map(|p| p.split(','))
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();

    if all_patterns.is_empty() {
        return None;
    }

    // Build alternation pattern: (pattern1|pattern2|pattern3)
    let combined_pattern = if all_patterns.len() == 1 {
        all_patterns[0].to_string()
    } else {
        format!("({})", all_patterns.join("|"))
    };

    match Regex::new(&combined_pattern) {
        Ok(regex) => Some(regex),
        Err(e) => {
            messages::error(&format!(
                "Invalid {} regex pattern '{}': {}",
                pattern_type, combined_pattern, e
            ));
            None
        }
    }
}

/// Compile the `--include`/`--exclude` patterns into regexes. Fails if a
/// non-empty pattern list didn't compile into a regex (error already
/// printed by `build_combined_regex`).
fn compile_release_regexes(
    include_patterns: &[String],
    exclude_patterns: &[String],
) -> Result<(Option<Regex>, Option<Regex>), ()> {
    let include_regex = build_combined_regex(include_patterns, "include");
    let exclude_regex = build_combined_regex(exclude_patterns, "exclude");

    if (!include_patterns.is_empty() && include_regex.is_none())
        || (!exclude_patterns.is_empty() && exclude_regex.is_none())
    {
        return Err(());
    }
    Ok((include_regex, exclude_regex))
}

#[derive(Default)]
struct TagResults {
    failed: Vec<String>,
    skipped: Vec<String>,
    tagged: Vec<String>,
}

struct TagFilter<'a> {
    owned_names: &'a Option<HashSet<String>>,
    include_regex: &'a Option<Regex>,
    exclude_regex: &'a Option<Regex>,
}

/// Returns why a git entry should be skipped for tagging, if at all.
fn release_skip_reason(name: &str, filter: &TagFilter) -> Option<&'static str> {
    // If this target extends: a base, skip any git not owned by this
    // target's own overlay: key (it's managed by the base target's
    // independent release instead).
    if let Some(owned) = filter.owned_names {
        if !owned.contains(name) {
            return Some("inherited from base target, not owned by this overlay");
        }
    }

    if let Some(regex) = filter.include_regex {
        if !regex.is_match(name) {
            return Some("not matching include pattern");
        }
    }

    if let Some(regex) = filter.exclude_regex {
        if regex.is_match(name) {
            return Some("excluded by pattern");
        }
    }

    None
}

fn tag_exists_remotely(url: &str, tag_str: &str) -> Result<bool, String> {
    let tag_ref = format!("refs/tags/{}", tag_str);
    git_operations::ls_remote(url, false, true)
        .map(|refs| refs.iter().any(|(_, r)| r == &tag_ref))
        .map_err(|e| e.to_string())
}

fn apply_tag_to_repo(
    repo_path: &Path,
    name: &str,
    tag_str: &str,
    dry_run: bool,
    force: bool,
) -> Result<(), ()> {
    if dry_run {
        messages::info(&format!("Would tag {} with {}", name, tag_str));
        return Ok(());
    }

    let result = if force {
        git_operations::create_tag_force(repo_path, tag_str)
    } else {
        git_operations::create_tag(repo_path, tag_str)
    };
    match result {
        Ok(result) if result.is_success() => {
            messages::success(&format!("Tagged {} with {}", name, tag_str));
            Ok(())
        }
        Ok(result) => {
            messages::error(&format!("Failed to tag {}: {}", name, result.stderr));
            Err(())
        }
        Err(e) => {
            messages::error(&format!("Error tagging {}: {}", name, e));
            Err(())
        }
    }
}

fn tag_repos(
    sdk_config: &config::SdkConfig,
    workspace_path: &Path,
    tag_str: &str,
    filter: &TagFilter,
    dry_run: bool,
    force: bool,
) -> TagResults {
    if dry_run {
        messages::status(&format!("\nWould apply tag '{}' to repositories:", tag_str));
    } else {
        messages::status(&format!("\nApplying tag '{}' to repositories...", tag_str));
    }

    let mut results = TagResults::default();

    for git_cfg in &sdk_config.gits {
        if let Some(reason) = release_skip_reason(&git_cfg.name, filter) {
            messages::info(&format!("Skipping {} ({})", git_cfg.name, reason));
            results.skipped.push(git_cfg.name.clone());
            continue;
        }

        let repo_path = workspace_path.join(&git_cfg.name);
        if !repo_path.exists() {
            messages::info(&format!(
                "Warning: Repository {} does not exist in workspace",
                git_cfg.name
            ));
            results.failed.push(git_cfg.name.clone());
            continue;
        }

        match tag_exists_remotely(&git_cfg.url, tag_str) {
            Ok(true) if force => {
                messages::info(&format!(
                    "Warning: Tag '{}' already exists in {}; re-applying it",
                    tag_str, git_cfg.name
                ));
            }
            Ok(true) => {
                messages::info(&format!(
                    "Warning: Tag '{}' already exists in {}",
                    tag_str, git_cfg.name
                ));
                results.failed.push(git_cfg.name.clone());
                continue;
            }
            Ok(false) => {}
            Err(e) => {
                messages::error(&format!(
                    "Error checking existing tags in {}: {}",
                    git_cfg.name, e
                ));
                results.failed.push(git_cfg.name.clone());
                continue;
            }
        }

        if apply_tag_to_repo(&repo_path, &git_cfg.name, tag_str, dry_run, force).is_ok() {
            results.tagged.push(git_cfg.name.clone());
        } else {
            results.failed.push(git_cfg.name.clone());
        }
    }

    results
}

/// Freeze the primary sdk.yml's own gits: list, plus -- for an extends:
/// target -- any inherited gits its own overlay: key modifies (nested
/// overlay: gits: modify: entries). Both live in the same sdk.yml file now,
/// so a single freeze pass over it (see `freeze_gits_commits`) handles both
/// sections in one output file.
fn maybe_generate_release_config(
    genconfig: bool,
    dry_run: bool,
    config_path: &Path,
    tag: Option<&str>,
    include_regex: &Option<Regex>,
    results: &TagResults,
) -> Result<(), ()> {
    if !genconfig {
        return Ok(());
    }

    if dry_run {
        messages::status("\nWould generate release configuration file");
        return Ok(());
    }

    messages::status("\nGenerating release configuration file...");
    generate_release_config(
        config_path,
        tag,
        include_regex,
        &results.skipped,
        &results.tagged,
    )
    .map_err(|e| messages::error(&format!("Error generating release config: {}", e)))
}

/// What a flattened release did (or would do, in a dry run), for the
/// release summary.
struct FlattenOutcome {
    target: String,
    output: PathBuf,
    written: bool,
}

fn print_release_summary(
    tag: Option<&str>,
    dry_run: bool,
    results: &TagResults,
    flattened: Option<&FlattenOutcome>,
) {
    messages::status("\nRelease summary:");
    if let Some(tag_str) = tag {
        messages::status(&format!(
            "  Successfully tagged: {} repositories",
            results.tagged.len()
        ));
        if !dry_run && !results.tagged.is_empty() {
            messages::status(&format!("  Tagged repositories with '{}':", tag_str));
            for repo in &results.tagged {
                messages::status(&format!("    - {}", repo));
            }
        }
    } else {
        messages::status("  No tagging performed (genconfig only mode)");
    }

    if !results.skipped.is_empty() {
        messages::status(&format!(
            "  Skipped (excluded): {} repositories",
            results.skipped.len()
        ));
        for repo in &results.skipped {
            messages::status(&format!("    - {}", repo));
        }
    }

    if !results.failed.is_empty() {
        messages::status(&format!("  Failed: {} repositories", results.failed.len()));
        for repo in &results.failed {
            messages::status(&format!("    - {}", repo));
        }
    }

    if let Some(outcome) = flattened {
        if outcome.written {
            messages::success(&format!(
                "Flattened release of '{}' written to {}",
                outcome.target,
                outcome.output.display()
            ));
        } else {
            messages::status(&format!(
                "  Would write a flattened release of '{}' to {}",
                outcome.target,
                outcome.output.display()
            ));
        }
    }

    messages::status("");
    if results.failed.is_empty() {
        if let Some(tag_str) = tag {
            messages::success(&format!("Release {} completed successfully!", tag_str));
        } else {
            messages::success("Release configuration generated successfully!");
        }
    } else if let Some(tag_str) = tag {
        messages::error(&format!("Release {} completed with errors.", tag_str));
    } else {
        messages::error("Release configuration generation completed with errors.");
    }
}

/// Handle the release command
/// Options for writing a release as a flattened, standalone target.
pub(crate) struct FlattenRelease<'a> {
    /// Directory to write the target to; must be new or empty, unless
    /// `force` replaces it.
    pub(crate) output: &'a Path,
    /// Manifest source to read the chain from, instead of the one recorded
    /// in the workspace marker.
    pub(crate) source: Option<&'a str>,
    /// File of regexes, one per line, that must not match the output.
    pub(crate) deny_file: Option<&'a Path>,
}

pub(crate) fn handle_release_command(
    tag: Option<&str>,
    genconfig: bool,
    include_patterns: &[String],
    exclude_patterns: &[String],
    dry_run: bool,
    flatten: Option<&FlattenRelease<'_>>,
    force: bool,
) {
    // Must be run from within a workspace
    let (workspace_path, config_path) = match require_workspace_config() {
        Ok(paths) => paths,
        Err(e) => {
            messages::error(&e);
            return;
        }
    };

    if validate_release_args(tag, genconfig, flatten.is_some()).is_err() {
        return;
    }

    if let Some(flatten) = flatten {
        if let Err(e) = check_flatten_output(flatten.output, force) {
            messages::error(&e);
            return;
        }
    }

    print_release_start_status(tag, &workspace_path, dry_run);

    let sdk_config = match load_config_with_user_overrides(&config_path, false) {
        Ok(config) => config,
        Err(e) => {
            messages::error(&format!("Error loading config: {}", e));
            return;
        }
    };

    let owned_names = match resolve_release_owned_gits(&config_path) {
        Ok(names) => names,
        Err(()) => return,
    };

    let (include_regex, exclude_regex) =
        match compile_release_regexes(include_patterns, exclude_patterns) {
            Ok(pair) => pair,
            Err(()) => return,
        };

    let filter = TagFilter {
        owned_names: &owned_names,
        include_regex: &include_regex,
        exclude_regex: &exclude_regex,
    };

    let results = match tag {
        Some(tag_str) => tag_repos(
            &sdk_config,
            &workspace_path,
            tag_str,
            &filter,
            dry_run,
            force,
        ),
        None => TagResults::default(),
    };

    if maybe_generate_release_config(
        genconfig,
        dry_run,
        &config_path,
        tag,
        &include_regex,
        &results,
    )
    .is_err()
    {
        return;
    }

    let mut flattened = None;
    if let Some(flatten) = flatten {
        let ctx = FreezeContext {
            workspace_path: &workspace_path,
            tag,
            skipped_repos: &results.skipped,
            tagged_repos: &results.tagged,
        };
        match write_flattened_release(&workspace_path, &config_path, flatten, &ctx, dry_run, force)
        {
            Ok(outcome) => flattened = Some(outcome),
            Err(e) => {
                messages::error(&e);
                std::process::exit(1);
            }
        }
    }

    print_release_summary(tag, dry_run, &results, flattened.as_ref());
}

/// Write the workspace's target, with its whole `extends:` chain merged in
/// and every repository frozen, as a standalone target in
/// `flatten.output`.
///
/// The chain is read from the manifest source, which also has the local
/// files of `copy_files`. Repositories are frozen like `--genconfig` does,
/// but for every repository of the merged target, not only those named in
/// the target's own `sdk.yml`. The output is first written next to its
/// final place, and only moved there when no deny pattern matches it.
/// A dry run does all of that in a temporary directory and writes nothing.
fn write_flattened_release(
    workspace_path: &Path,
    config_path: &Path,
    flatten: &FlattenRelease<'_>,
    ctx: &FreezeContext<'_>,
    dry_run: bool,
    force: bool,
) -> Result<FlattenOutcome, String> {
    let output = flatten.output;
    let deny = load_deny_patterns(flatten.deny_file)?;

    let marker_path = workspace_path.join(WORKSPACE_MARKER_FILE);
    let marker: WorkspaceMarker = fs::read_to_string(&marker_path)
        .ok()
        .and_then(|c| noyalib::from_str(&c).ok())
        .ok_or_else(|| format!("Cannot read {}", marker_path.display()))?;
    let sources = match (flatten.source, marker.config_source_dir.as_deref()) {
        (Some(src), _) => vec![src.to_string()],
        (None, Some(src)) => vec![flatten_source_root(src, &marker.target)],
        (None, None) => crate::flatten_export::manifest_sources(None),
    };
    let version = (marker.target_version != "latest").then_some(marker.target_version.as_str());
    let manifest_path = marker.manifest_path.as_deref().map(Path::new);

    messages::status(&format!(
        "\nResolving '{}' for a flattened release from:\n  {}",
        marker.target,
        sources.join("\n  ")
    ));
    let chain = crate::flatten_export::resolve_chain(&crate::flatten_export::ChainSource {
        target: &marker.target,
        sources,
        manifest_path,
        version,
    })?;
    if let Some(source_sdk) = chain.primary_config_path() {
        if fs::read(source_sdk).ok() != fs::read(config_path).ok() {
            messages::info(&format!(
                "Warning: workspace {} differs from the manifest source; \
                 using the source",
                SDK_CONFIG_FILE
            ));
        }
    }

    let mut merged = chain.merged.clone();
    for git in &mut merged.gits {
        if !workspace_path.join(&git.name).exists() {
            messages::info(&format!(
                "Warning: '{}' not in workspace; commit stays '{}'",
                git.name, git.commit
            ));
        }
        git.commit = frozen_commit_value(&git.name, &git.commit, ctx);
    }

    let staging = if dry_run {
        tempfile::Builder::new()
            .prefix(".cim-release-")
            .tempdir()
            .map_err(|e| format!("Cannot create a temporary directory: {}", e))?
    } else {
        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)
            .map_err(|e| format!("Cannot create {}: {}", parent.display(), e))?;
        tempfile::Builder::new()
            .prefix(".cim-release-")
            .tempdir_in(parent)
            .map_err(|e| format!("Cannot create a directory in {}: {}", parent.display(), e))?
    };
    let fragment_files = prepare_fragment_export(workspace_path, &mut merged)?;
    crate::flatten_export::write_flattened(
        &chain,
        merged,
        &marker.target,
        staging.path(),
        Some(&crate::flatten_export::WorkspaceFiles {
            workspace: workspace_path,
            files: &fragment_files,
        }),
    )?;
    crate::flatten_export::report_removed_names(staging.path(), &chain.removed_names()?);

    let denied = crate::flatten_export::find_matches(staging.path(), &deny);
    if !denied.is_empty() {
        messages::error(&format!(
            "{} place(s) in the release match a deny pattern; nothing was written:",
            denied.len()
        ));
        for hit in &denied {
            messages::status(&format!("  {}", hit));
        }
        return Err("Flattened release rejected".to_string());
    }

    let outcome = FlattenOutcome {
        target: marker.target.clone(),
        output: output.to_path_buf(),
        written: !dry_run,
    };
    if dry_run {
        return Ok(outcome);
    }

    if output.exists() {
        let remove = if force {
            fs::remove_dir_all
        } else {
            fs::remove_dir
        };
        remove(output).map_err(|e| format!("Cannot replace {}: {}", output.display(), e))?;
    }
    fs::rename(staging.keep(), output)
        .map_err(|e| format!("Cannot move the release to {}: {}", output.display(), e))?;
    Ok(outcome)
}

/// Make a flattened release ship the build fragments in use and nothing
/// else of the fragment repositories.
///
/// The repositories that provide the `build_folder:` folders are taken out
/// of `merged`: they hold the fragments of every repository of every level,
/// also those the release no longer has, and the ones another fragment
/// shadows. A `copy_files:` entry that puts a fragment that is not in use
/// into a fragment folder goes too. Returns the workspace-relative fragments
/// in use, which are shipped at the same paths, so the `build_folder:` list
/// and the `include`s in the fragments stay valid.
fn prepare_fragment_export(
    workspace_path: &Path,
    merged: &mut config::SdkConfig,
) -> Result<Vec<PathBuf>, String> {
    use config::SdkConfigCore;

    let folders = config::fragment_folders(&merged.gits, &merged.build_folder);
    let providers = config::build_fragment_gits(&merged.gits, &merged.build_folder);
    let exclude: Vec<String> = merged
        .makefile_include()
        .map(|mi| mi.exclude().to_vec())
        .unwrap_or_default();
    let export = crate::makefile::export_fragments(
        workspace_path,
        &merged.gits,
        &folders,
        &providers,
        &exclude,
    );

    if !export.outside.is_empty() {
        return Err(format!(
            "A build fragment in use is outside the workspace and cannot be \
             shipped: {}",
            export.outside[0].display()
        ));
    }
    if let Some((fragment, helper)) = export.helpers.first() {
        return Err(format!(
            "{} includes {}, which is not a build fragment in use; a release \
             would not have it",
            fragment.display(),
            helper.display()
        ));
    }

    // A copy_files entry that puts an unused fragment into a fragment folder.
    let in_folder = |dest: &str| {
        let dest = Path::new(dest.trim_start_matches("./"));
        dest.extension().is_some_and(|e| e == "mk")
            && folders.iter().any(|f| {
                let f = f.replace("${{ WORKSPACE }}", ".");
                dest.parent() == Some(Path::new(f.trim_start_matches("./").trim_end_matches('/')))
            })
    };
    if let Some(copy_files) = merged.copy_files.as_mut() {
        copy_files.retain(|c| {
            !in_folder(&c.dest)
                || export
                    .files
                    .iter()
                    .any(|f| f == Path::new(c.dest.trim_start_matches("./")))
        });
    }

    // Gits marked `fragments: true` go with their repositories, so the
    // release names the folders that hold fragments instead. `folders` is
    // in search order and `build_folder:` lists the winning folder last.
    if !config::fragment_gits(&merged.gits).is_empty() {
        let used: Vec<String> = folders
            .iter()
            .rev()
            .filter(|f| {
                export
                    .files
                    .iter()
                    .any(|p| p.parent() == Some(Path::new(f)))
            })
            .cloned()
            .collect();
        merged.build_folder = (!used.is_empty()).then_some(used);
    }

    // The fragment repositories.
    let dropped: Vec<String> = merged
        .gits
        .iter()
        .filter(|g| providers.contains(&g.name))
        .map(|g| g.name.clone())
        .collect();
    if !dropped.is_empty() {
        merged.gits.retain(|g| !dropped.contains(&g.name));
        for git in &mut merged.gits {
            for list in [&mut git.build_depends_on, &mut git.git_depends_on]
                .into_iter()
                .flatten()
            {
                list.retain(|n| !dropped.contains(n));
            }
        }
        messages::status(&format!(
            "\nBuild fragments: shipping {} file(s) in use instead of the repositor{} {}",
            export.files.len(),
            if dropped.len() == 1 { "y" } else { "ies" },
            dropped.join(", ")
        ));
        // Whatever else still names a dropped repository would break.
        let mut rest = merged.clone();
        rest.build_folder = None;
        let text = dsdk_cli::flatten::flatten_sdk_config(&rest).unwrap_or_default();
        for name in &dropped {
            if let Ok(re) = Regex::new(&format!(r"(^|[^A-Za-z0-9_.-]){}/", regex::escape(name))) {
                if re.is_match(&text) {
                    messages::info(&format!(
                        "Warning: the release still refers to files in '{}/', \
                         which it no longer has",
                        name
                    ));
                }
            }
        }
    }
    Ok(export.files)
}

/// The manifest source root to resolve a flattened release's chain from.
///
/// The workspace marker records a git source or `--source` as the
/// repository root, but a target found in a local default source as the
/// target's own directory. For the latter, walk up to the directory that
/// lists `target` at that place.
fn flatten_source_root(recorded: &str, target: &str) -> String {
    if is_git_source(recorded) {
        return recorded.to_string();
    }
    let dir = Path::new(recorded);
    let target_dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    for candidate in target_dir.ancestors() {
        let Ok(found) = discover_targets(candidate) else {
            continue;
        };
        let lists_target = found.iter().any(|t| {
            t.name == target
                && (candidate == target_dir
                    || candidate
                        .join(&t.manifest_path)
                        .parent()
                        .and_then(|p| p.canonicalize().ok())
                        .as_deref()
                        == Some(target_dir.as_path()))
        });
        if lists_target {
            return candidate.to_string_lossy().to_string();
        }
    }
    recorded.to_string()
}

/// Read a deny file: one regex per line; blank lines and lines starting
/// with `#` are skipped.
fn load_deny_patterns(path: Option<&Path>) -> Result<Vec<Regex>, String> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let text =
        fs::read_to_string(path).map_err(|e| format!("Cannot read {}: {}", path.display(), e))?;
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            Regex::new(line)
                .map_err(|e| format!("{}: invalid pattern '{}': {}", path.display(), line, e))
        })
        .collect()
}

/// Get the current commit hash from a repository
pub(crate) fn get_current_commit_hash(repo_path: &std::path::Path) -> Option<String> {
    if !repo_path.exists() {
        return None;
    }

    git_operations::get_current_commit(repo_path).ok()
}

/// Generate a release configuration file
pub(crate) fn generate_release_config(
    config_path: &std::path::Path,
    tag: Option<&str>,
    _exclude_regex: &Option<Regex>,
    skipped_repos: &[String],
    tagged_repos: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    // Read the original config file
    let original_content = std::fs::read_to_string(config_path)?;
    let workspace_path = config_path.parent().unwrap();

    // Determine output filename based on the scenario
    let output_filename = match tag {
        Some(tag_str) => {
            // If we have include/exclude patterns with tag, use sdk_release.yml
            if !skipped_repos.is_empty() {
                "sdk_release.yml".to_string()
            } else {
                // No patterns, use sdk_<tag>.yml
                let sanitized_tag =
                    tag_str.replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|', '.'], "_");
                format!("sdk_{}.yml", sanitized_tag)
            }
        }
        None => {
            // genconfig only, always use sdk_release.yml
            "sdk_release.yml".to_string()
        }
    };
    let output_path = workspace_path.join(&output_filename);

    let modified_content = freeze_gits_commits(
        &original_content,
        &FreezeContext {
            workspace_path,
            tag,
            skipped_repos,
            tagged_repos,
        },
    );

    // Write the modified content to the output file
    std::fs::write(&output_path, modified_content)?;

    messages::success(&format!(
        "Generated release config: {}",
        output_path.display()
    ));
    Ok(())
}

/// If the workspace's sdk.yml declares `extends:`, read its own `overlay:`
/// key (if present) and return `(base_target_name, raw_primary_sdk_config,
/// owned_entries)`. Returns `None` for a plain (non-extends) target -- the
/// vast majority of workspaces. The raw primary config is returned too so
/// callers can inspect exactly what this target's own sdk.yml declares.
///
/// Used by every command that must scope its effect (or its writes back to
/// disk) to only what a derived target's own manifest actually controls:
/// `cim release` and `cim utils hash-toolchains`/`hash-copy-files`.
pub(crate) fn load_extends_owned_entries(
    config_path: &Path,
) -> Result<Option<(String, config::SdkConfig, dsdk_cli::overlay::OwnedEntries)>, String> {
    let raw_primary =
        config::load_config(config_path).map_err(|e| format!("Error loading config: {}", e))?;
    let Some(extends) = raw_primary.extends.clone() else {
        return Ok(None);
    };

    let overlay_config = raw_primary.overlay.clone().unwrap_or_default();
    let owned = dsdk_cli::overlay::compute_owned_entries(&raw_primary, &overlay_config);
    Ok(Some((extends.target, raw_primary, owned)))
}

struct FreezeContext<'a> {
    workspace_path: &'a Path,
    tag: Option<&'a str>,
    skipped_repos: &'a [String],
    tagged_repos: &'a [String],
}

fn extract_git_name(trimmed: &str) -> String {
    let name = trimmed.strip_prefix("- name:").unwrap().trim();
    // Remove quotes if present (both single and double quotes)
    name.trim_matches('"').trim_matches('\'').to_string()
}

/// Compute the frozen `commit:` value for one git entry: `tag` (if provided
/// and the repo was actually tagged, or unconditionally when no include/
/// exclude patterns were used), or otherwise the repository's current
/// commit hash, falling back to `original_value` if that can't be read.
fn frozen_commit_value(git_name: &str, original_value: &str, ctx: &FreezeContext) -> String {
    let fallback = || {
        get_current_commit_hash(&ctx.workspace_path.join(git_name))
            .unwrap_or_else(|| original_value.to_string())
    };

    let Some(tag_str) = ctx.tag else {
        // genconfig-only mode: always get current commit hash
        return fallback();
    };

    if ctx.skipped_repos.is_empty() {
        // Simple case: tag provided, no patterns → tag all repos (backward compatibility)
        return tag_str.to_string();
    }

    // Pattern filtering case: use tag only if repo was actually tagged
    if ctx.tagged_repos.iter().any(|r| r == git_name) {
        tag_str.to_string()
    } else {
        fallback()
    }
}

fn push_frozen_commit_line(
    out: &mut String,
    line: &str,
    trimmed: &str,
    indent: usize,
    current_git_name: &Option<String>,
    ctx: &FreezeContext,
) {
    if let Some(git_name) = current_git_name {
        let original_value = trimmed.strip_prefix("commit:").unwrap_or("main").trim();
        let commit_value = frozen_commit_value(git_name, original_value, ctx);
        out.push_str(&format!("{}commit: {}", " ".repeat(indent), commit_value));
    } else {
        // No current git name, keep original
        out.push_str(line);
    }
    out.push('\n');
}

/// Line-scan `content` for `gits:` section(s) and freeze each entry's
/// `commit:` value: to `tag` (if provided and the repo was actually tagged,
/// or unconditionally when no include/exclude patterns were used), or
/// otherwise to the repository's current commit hash. All other lines,
/// comments, and formatting are preserved verbatim.
///
/// Section boundaries are tracked by indentation rather than a fixed column,
/// so this correctly freezes both a top-level `gits:` list and, for an
/// `extends:` target, the nested `overlay: gits: modify:` list further down
/// the same sdk.yml -- a section ends at the first later non-blank line
/// whose indentation is less than or equal to its own `gits:` line.
fn freeze_gits_commits(content: &str, ctx: &FreezeContext) -> String {
    let mut modified_content = String::new();
    let mut in_gits_section = false;
    let mut gits_indent = 0usize;
    let mut current_git_name: Option<String> = None;

    for line in content.lines() {
        let trimmed = line.trim();
        let indent = line.len() - line.trim_start().len();

        // Check if we're leaving the current gits section (a sibling or
        // parent key at the same or lower indentation as the `gits:` line
        // that opened it).
        if in_gits_section && !trimmed.is_empty() && indent <= gits_indent {
            in_gits_section = false;
        }

        // Check if we're entering a gits section (top-level, or nested
        // under `overlay:`).
        if trimmed == "gits:" {
            in_gits_section = true;
            gits_indent = indent;
            modified_content.push_str(line);
            modified_content.push('\n');
            continue;
        }

        if in_gits_section {
            // Look for git repository names
            if trimmed.starts_with("- name:") {
                current_git_name = Some(extract_git_name(trimmed));
                modified_content.push_str(line);
                modified_content.push('\n');
                continue;
            }

            // Look for commit lines and replace based on new logic
            if trimmed.starts_with("commit:") {
                push_frozen_commit_line(
                    &mut modified_content,
                    line,
                    trimmed,
                    indent,
                    &current_git_name,
                    ctx,
                );
                continue;
            }
        }

        // For all other lines, keep as-is
        modified_content.push_str(line);
        modified_content.push('\n');
    }

    modified_content
}

pub(crate) fn ensure_file_in_mirror(
    copy_file: &config::CopyFileConfig,
    config_source_dir: &Path,
    mirror_path: &Path,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    // Check if source is URL or local path
    if is_url(&copy_file.source) {
        // Expand $VAR/${VAR} in the source URL first -- generate_cache_path
        // must hash the same URL process_copy_files will actually request,
        // or the cache path computed here won't match the one looked up at
        // init time.
        let expanded_url = expand_env_vars(&copy_file.source);
        // For URLs, use generate_cache_path to determine where it will be downloaded
        let cache_path = generate_cache_path(&expanded_url, mirror_path);
        let headers = copy_file
            .resolved_headers()
            .map_err(|e| format!("copy_files entry '{}': {}", copy_file.dest, e))?;
        let basic_auth = copy_file
            .resolved_basic_auth()
            .map_err(|e| format!("copy_files entry '{}': {}", copy_file.dest, e))?;

        download_file_with_cache(DownloadConfig {
            url: &expanded_url,
            dest_path: &cache_path,
            mirror_path,
            use_cache: copy_file.cache.unwrap_or(false),
            expected_sha256: None, // Don't verify during hash computation
            post_data: copy_file.post_data.as_deref(),
            headers: &headers,
            basic_auth: basic_auth.as_ref().map(|(u, p)| (u.as_str(), p.as_str())),
            multi_progress: None,
            use_symlink: false, // No symlink for hash computation
        })?;

        Ok(cache_path)
    } else {
        // Local file - compute path from config_source_dir
        let expanded_source = expand_env_vars(&copy_file.source);
        let source_path = if Path::new(&expanded_source).is_absolute() {
            PathBuf::from(&expanded_source)
        } else {
            config_source_dir.join(&expanded_source)
        };

        // Check if local file exists
        if !source_path.exists() {
            messages::info(&format!(
                "Local file {} does not exist, skipping",
                copy_file.source
            ));
            return Err(format!("File not found: {}", copy_file.source).into());
        }

        Ok(source_path)
    }
}

struct YamlHashTarget<'a> {
    config_path: &'a Path,
    entry_name: &'a str,
    entry_type: &'a str,
    new_hash: &'a str,
}

/// Scan `lines` for the entry matched by `entry_matcher`, returning its
/// start index and (if present) the index of its `sha256:` field, found by
/// scanning up to 15 lines ahead of the entry's start.
fn find_yaml_entry(
    lines: &[&str],
    entry_matcher: impl Fn(&[&str], usize) -> bool,
) -> Option<(usize, Option<usize>)> {
    for idx in 0..lines.len() {
        if entry_matcher(lines, idx) {
            let sha_line_idx = lines
                .iter()
                .enumerate()
                .take(std::cmp::min(idx + 15, lines.len()))
                .skip(idx)
                .find(|(_, sha_line)| sha_line.trim().starts_with("sha256:"))
                .map(|(k, _)| k);
            return Some((idx, sha_line_idx));
        }
    }
    None
}

fn update_existing_sha_line(
    lines: &[&str],
    line_idx: usize,
    target: &YamlHashTarget,
    dry_run: bool,
) -> Result<Option<bool>, Box<dyn std::error::Error>> {
    let current_hash_in_file = lines[line_idx]
        .trim()
        .strip_prefix("sha256:")
        .map(|s| s.trim())
        .unwrap_or("");

    if current_hash_in_file == target.new_hash {
        return Ok(Some(false));
    }

    if dry_run {
        messages::status(&format!(
            "Would update line {} from '{}' to 'sha256: {}'",
            line_idx + 1,
            lines[line_idx],
            target.new_hash
        ));
    } else {
        let mut updated_lines: Vec<String> = lines.iter().map(|s| (*s).to_string()).collect();
        let indent: String = updated_lines[line_idx]
            .chars()
            .take_while(|c| c.is_whitespace())
            .collect();
        updated_lines[line_idx] = format!("{}sha256: {}", indent, target.new_hash);
        fs::write(target.config_path, updated_lines.join("\n"))?;
        messages::status(&format!(
            "Updated sha256 for {}: {}",
            target.entry_name, target.new_hash
        ));
    }

    Ok(Some(true))
}

fn insert_missing_sha_line(
    lines: &[&str],
    entry_start_idx: usize,
    target: &YamlHashTarget,
    dry_run: bool,
) -> Result<Option<bool>, Box<dyn std::error::Error>> {
    let field_indent = if entry_start_idx + 1 < lines.len() {
        lines[entry_start_idx + 1]
            .chars()
            .take_while(|c| c.is_whitespace())
            .collect::<String>()
    } else {
        "    ".to_string()
    };

    let field_indent_len = field_indent.len();
    let mut last_entry_line = entry_start_idx;
    for (scan_idx, scan_line) in lines.iter().enumerate().skip(entry_start_idx + 1) {
        if scan_line.trim().is_empty() {
            break;
        }
        let scan_indent_len = scan_line.chars().take_while(|c| c.is_whitespace()).count();
        if scan_indent_len >= field_indent_len {
            last_entry_line = scan_idx;
        } else {
            break;
        }
    }

    if dry_run {
        messages::status(&format!(
            "Would add sha256 for {}: {}",
            target.entry_name, target.new_hash
        ));
    } else {
        let mut updated_lines: Vec<String> = lines.iter().map(|s| (*s).to_string()).collect();
        let new_hash = target.new_hash;
        updated_lines.insert(
            last_entry_line + 1,
            format!("{field_indent}sha256: {new_hash}"),
        );
        fs::write(target.config_path, updated_lines.join("\n"))?;
        messages::status(&format!(
            "Added sha256 for {}: {}",
            target.entry_name, target.new_hash
        ));
    }

    Ok(Some(true))
}

/// Update or insert a sha256 hash for a YAML entry in a config file.
///
/// The `entry_matcher` closure receives (line_index, trimmed_line_content) for each line
/// and should return `true` when it finds the entry whose sha256 should be updated.
/// It also receives a mutable reference to a range end so it can indicate where to
/// start looking for the sha256 field.
fn update_yaml_entry_hash(
    target: &YamlHashTarget,
    dry_run: bool,
    add_missing: bool,
    entry_matcher: impl Fn(&[&str], usize) -> bool,
) -> Result<Option<bool>, Box<dyn std::error::Error>> {
    let content = fs::read_to_string(target.config_path)?;
    let lines: Vec<&str> = content.lines().collect();

    let Some((entry_start_idx, sha_line_idx)) = find_yaml_entry(&lines, entry_matcher) else {
        return Err(format!(
            "Could not find {} entry for: {}",
            target.entry_type, target.entry_name
        )
        .into());
    };

    if let Some(line_idx) = sha_line_idx {
        return update_existing_sha_line(&lines, line_idx, target, dry_run);
    }

    if add_missing {
        return insert_missing_sha_line(&lines, entry_start_idx, target, dry_run);
    }

    messages::info(&format!(
        "Skipping {}: no sha256 field in entry",
        target.entry_name
    ));
    Ok(None)
}

pub(crate) fn update_sdk_yaml_hash(
    config_path: &Path,
    dest_or_source: &str,
    new_hash: &str,
    dry_run: bool,
    add_missing: bool,
) -> Result<Option<bool>, Box<dyn std::error::Error>> {
    let target = YamlHashTarget {
        config_path,
        entry_name: dest_or_source,
        entry_type: "copy_files",
        new_hash,
    };
    update_yaml_entry_hash(&target, dry_run, add_missing, |lines, idx| {
        let trimmed = lines[idx].trim();
        if trimmed.starts_with("- source:")
            || trimmed.starts_with("- url:")
            || trimmed == "source:"
            || trimmed == "url:"
        {
            // Check next few lines for matching dest or source,
            // stopping at the next entry boundary to avoid matching a sibling entry.
            for line in lines
                .iter()
                .take(std::cmp::min(idx + 5, lines.len()))
                .skip(idx + 1)
            {
                let tl = line.trim();
                if tl.starts_with("- source:") || tl.starts_with("- url:") {
                    break;
                }
                if line.contains(&format!("dest: {}", dest_or_source))
                    || (line.contains("source:") && line.contains(dest_or_source))
                {
                    return true;
                }
            }
        }
        false
    })
}

fn update_sdk_yaml_toolchain_hash(
    config_path: &Path,
    toolchain_name: &str,
    new_hash: &str,
    dry_run: bool,
    add_missing: bool,
) -> Result<Option<bool>, Box<dyn std::error::Error>> {
    let target = YamlHashTarget {
        config_path,
        entry_name: toolchain_name,
        entry_type: "toolchain",
        new_hash,
    };
    update_yaml_entry_hash(&target, dry_run, add_missing, |lines, idx| {
        let trimmed = lines[idx].trim();
        if trimmed.starts_with("- name:") {
            let entry_name = trimmed
                .strip_prefix("- name:")
                .map(|s| s.trim())
                .unwrap_or("");
            return entry_name == toolchain_name;
        }
        false
    })
}

/// `require_workspace_config`, printing the error and returning early on failure.
fn require_workspace_or_return() -> Result<(PathBuf, PathBuf), ()> {
    require_workspace_config().map_err(|e| messages::error(&e))
}

fn load_sdk_config_or_return(config_path: &Path, verbose: bool) -> Result<config::SdkConfig, ()> {
    load_config_with_user_overrides(config_path, verbose)
        .map_err(|e| messages::error(&format!("Error loading config: {}", e)))
}

#[derive(Default)]
struct HashCounts {
    processed: usize,
    updated: usize,
    skipped: usize,
}

fn print_hash_command_summary(dry_run: bool, counts: &HashCounts) {
    messages::status("\n=== Summary ===");
    messages::status(&format!("Processed: {}", counts.processed));
    if dry_run {
        messages::status(&format!("Would update: {}", counts.updated));
        messages::status(&format!("Would skip:   {}", counts.skipped));
        messages::status("(Dry run mode - no changes were made)");
    } else {
        messages::status(&format!("Updated:   {}", counts.updated));
        messages::status(&format!("Skipped:   {}", counts.skipped));
    }
}

struct HashComparison<'a> {
    current_hash: &'a str,
    computed_hash: &'a str,
    has_sha256_field: bool,
    hash_changed: bool,
}

/// Print the dry-run status line for one entry and update `counts` exactly as
/// the real (non-dry-run) update would have.
fn report_dry_run_hash_status(
    label: &str,
    name: &str,
    cmp: &HashComparison,
    add_missing: bool,
    counts: &mut HashCounts,
) {
    messages::status(&format!("{}: {}", label, name));
    messages::verbose(&format!(
        "  Current hash:  {}\n  New hash:      {}",
        if cmp.current_hash.is_empty() {
            "<none>"
        } else {
            cmp.current_hash
        },
        cmp.computed_hash
    ));

    if cmp.has_sha256_field && !cmp.hash_changed {
        messages::status("  Status: Hash unchanged (no update needed)");
    } else if !cmp.has_sha256_field && !add_missing {
        messages::status("  Status: No sha256 field in entry (would be skipped)");
        counts.skipped += 1;
    } else if !cmp.has_sha256_field && add_missing {
        messages::status("  Status: sha256 field would be added");
        counts.updated += 1;
    } else {
        messages::status("  Status: Hash would be updated");
        counts.updated += 1;
    }
}

/// If this workspace extends: a base, only copy_files entries owned by this
/// target (added directly in its own sdk.yml, or modified via its own
/// overlay: key) can be updated here -- the base target's own entries are
/// managed independently in the base's own manifest.
fn resolve_copy_files_owned_scope(config_path: &Path) -> Result<Option<HashSet<String>>, ()> {
    let extends_scope = load_extends_owned_entries(config_path).map_err(|e| messages::error(&e))?;
    Ok(extends_scope.map(|(base_target, _, owned)| {
        messages::status(&format!(
            "This target extends '{}': only the {} copy_files entry(ies) owned by \
             this target can be updated here.",
            base_target,
            owned.copy_files.len()
        ));
        owned.copy_files
    }))
}

struct CopyFilesHashContext<'a> {
    owned_dests: &'a Option<HashSet<String>>,
    file_filter: Option<&'a str>,
    config_source_dir: &'a Path,
    mirror_path: &'a Path,
    config_path: &'a Path,
    dry_run: bool,
    add_missing: bool,
    verbose: bool,
}

fn process_copy_file_hash(
    copy_file: &config::CopyFileConfig,
    ctx: &CopyFilesHashContext,
    counts: &mut HashCounts,
) {
    // Skip entries inherited from the base target: they aren't owned
    // by this target, so there's nowhere here to write an updated hash
    // back to.
    if let Some(owned) = ctx.owned_dests {
        if !owned.contains(&copy_file.dest) {
            messages::info(&format!(
                "Skipping {} (inherited from base target, not owned by this overlay)",
                copy_file.dest
            ));
            return;
        }
    }

    // Check if this file matches the filter (if provided)
    if let Some(filter) = ctx.file_filter {
        let matches_dest = copy_file.dest.contains(filter);
        let matches_source = copy_file.source.contains(filter);
        if !matches_dest && !matches_source {
            return;
        }
    }

    counts.processed += 1;

    messages::status(&format!(
        "Processing: {} -> {}",
        copy_file.source, copy_file.dest
    ));

    // Compute the current hash (if sha256 exists)
    let current_hash = copy_file.sha256.clone().unwrap_or_else(|| {
        messages::verbose("No existing hash found");
        String::new()
    });

    // Glob/wildcard sources cannot be hashed — skip with an informational message.
    if copy_file.source.contains('*')
        || copy_file.source.contains('?')
        || copy_file.source.contains('[')
    {
        messages::info(&format!(
            "Skipping wildcard source '{}': glob patterns cannot be hashed",
            copy_file.source
        ));
        counts.skipped += 1;
        return;
    }

    // Ensure file is available (download if needed)
    let file_path = match ensure_file_in_mirror(copy_file, ctx.config_source_dir, ctx.mirror_path) {
        Ok(path) => path,
        Err(e) => {
            messages::error(&format!("Error processing {}: {}", copy_file.dest, e));
            counts.skipped += 1;
            return;
        }
    };

    // Compute SHA256 hash
    let computed_hash = match compute_file_sha256(&file_path) {
        Ok(hash) => hash,
        Err(e) => {
            messages::error(&format!(
                "Failed to compute hash for {}: {}",
                copy_file.dest, e
            ));
            counts.skipped += 1;
            return;
        }
    };

    // Check if hash changed
    let hash_changed = current_hash != computed_hash && !current_hash.is_empty();
    let has_sha256_field = !current_hash.is_empty();

    if ctx.dry_run {
        let cmp = HashComparison {
            current_hash: &current_hash,
            computed_hash: &computed_hash,
            has_sha256_field,
            hash_changed,
        };
        report_dry_run_hash_status("File", &copy_file.dest, &cmp, ctx.add_missing, counts);
    } else {
        // Update sdk.yml with the new hash
        match update_sdk_yaml_hash(
            ctx.config_path,
            &copy_file.dest,
            &computed_hash,
            ctx.dry_run,
            ctx.add_missing,
        ) {
            Ok(Some(true)) => {
                // Successfully updated
                counts.updated += 1;
            }
            Ok(None) => {
                // No sha256 field exists, count as skipped
                counts.skipped += 1;
            }
            Ok(Some(false)) => {
                // Hash unchanged, no update needed
            }
            Err(e) => {
                messages::error(&format!(
                    "Failed to update sdk.yml for {}: {}",
                    copy_file.dest, e
                ));
                counts.skipped += 1;
            }
        }
    }

    if ctx.verbose {
        messages::verbose(&format!(
            "Computed hash: {}\nFile size: {} bytes",
            computed_hash,
            fs::metadata(&file_path).map(|m| m.len()).unwrap_or(0)
        ));
    }
}

/// Handle the copy-files-hash command
pub(crate) fn handle_copy_files_hash_command(
    file_filter: Option<&str>,
    dry_run: bool,
    verbose: bool,
    add_missing: bool,
) {
    // Set verbose mode for this command
    messages::set_verbose(verbose);

    // Must be run from within a workspace
    let (workspace_path, config_path) = match require_workspace_or_return() {
        Ok(paths) => paths,
        Err(()) => return,
    };

    let mut sdk_config = match load_sdk_config_or_return(&config_path, verbose) {
        Ok(config) => config,
        Err(()) => return,
    };

    // Expand manifest ${{ VAR }} variables
    expand_manifest_vars_in_config(&mut sdk_config);

    // Get copy_files configuration (direct field access)
    let Some(copy_files) = &sdk_config.copy_files else {
        messages::status("No copy_files section found in sdk.yml");
        return;
    };

    if copy_files.is_empty() {
        messages::status("copy_files section is empty");
        return;
    }

    let owned_dests = match resolve_copy_files_owned_scope(&config_path) {
        Ok(scope) => scope,
        Err(()) => return,
    };

    // Resolve mirror from user config / built-in default.
    let mirror_path = resolve_mirror(None);

    // Determine the base directory for resolving relative source paths in copy_files.
    // If config_source_dir is a remote URL, re-clone the repo to a fresh temp directory.
    let (_temp_clone_dir, config_source_dir) = {
        let (dir, temp) = resolve_config_source_dir_from_marker(&workspace_path, &config_path);
        (temp, dir)
    };
    // _temp_clone_dir must stay alive for the duration of the function

    messages::status("Computing SHA256 hashes for copy_files entries...");
    messages::verbose(&format!("Mirror path: {}", mirror_path.display()));

    let ctx = CopyFilesHashContext {
        owned_dests: &owned_dests,
        file_filter,
        config_source_dir: &config_source_dir,
        mirror_path: &mirror_path,
        config_path: &config_path,
        dry_run,
        add_missing,
        verbose,
    };

    let mut counts = HashCounts::default();
    for copy_file in copy_files {
        process_copy_file_hash(copy_file, &ctx, &mut counts);
    }

    print_hash_command_summary(dry_run, &counts);

    if counts.processed == 0 {
        messages::info("No files matched the filter or no copy_files entries found");
    }
}

/// Update sdk.yml with computed SHA256 hash for a specific toolchain entry
///
/// Matches entries under the `toolchains:` section by the `name:` field.
/// If this workspace extends: a base, only toolchain entries owned by this
/// target (added directly in its own sdk.yml, or modified via its own
/// overlay: key) can be updated here -- the base target's own entries are
/// managed independently in the base's own manifest.
fn resolve_toolchains_owned_scope(config_path: &Path) -> Result<Option<HashSet<String>>, ()> {
    let extends_scope = load_extends_owned_entries(config_path).map_err(|e| messages::error(&e))?;
    Ok(extends_scope.map(|(base_target, _, owned)| {
        messages::status(&format!(
            "This target extends '{}': only the {} toolchain(s) owned by this \
             target can be updated here.",
            base_target,
            owned.toolchains.len()
        ));
        owned.toolchains
    }))
}

struct ToolchainHashContext<'a> {
    owned_names: &'a Option<HashSet<String>>,
    file_filter: Option<&'a str>,
    mirror_path: &'a Path,
    config_path: &'a Path,
    dry_run: bool,
    add_missing: bool,
    verbose: bool,
}

fn process_toolchain_hash(
    toolchain: &config::ToolchainConfig,
    ctx: &ToolchainHashContext,
    counts: &mut HashCounts,
) {
    let name = toolchain.get_name();

    // Skip entries inherited from the base target: they aren't owned
    // by this target, so there's nowhere here to write an updated hash
    // back to.
    if let Some(owned) = ctx.owned_names {
        if !owned.contains(&name) {
            messages::info(&format!(
                "Skipping {} (inherited from base target, not owned by this overlay)",
                name
            ));
            return;
        }
    }

    // Apply filter if provided
    if let Some(filter) = ctx.file_filter {
        if !name.contains(filter) && !toolchain.url.contains(filter) {
            return;
        }
    }

    counts.processed += 1;
    messages::status(&format!("Processing: {}", name));

    // Only compute hashes for archives that already exist in the mirror.
    // Downloading is the job of "cim install toolchains".
    let archive_path = ctx.mirror_path.join(&name);
    if !archive_path.exists() || fs::metadata(&archive_path).map(|m| m.len()).unwrap_or(0) == 0 {
        messages::info(&format!(
            "Archive not found in mirror: {}\n  Run 'cim install toolchains' to download it.",
            name
        ));
        counts.skipped += 1;
        return;
    }

    // Compute SHA256 hash
    let computed_hash = match compute_file_sha256(&archive_path) {
        Ok(hash) => hash,
        Err(e) => {
            messages::error(&format!("Failed to compute hash for {}: {}", name, e));
            counts.skipped += 1;
            return;
        }
    };

    let current_hash = toolchain.sha256.clone().unwrap_or_default();
    let has_sha256_field = toolchain.sha256.is_some();
    let hash_changed = !current_hash.is_empty() && current_hash != computed_hash;

    if ctx.dry_run {
        let cmp = HashComparison {
            current_hash: &current_hash,
            computed_hash: &computed_hash,
            has_sha256_field,
            hash_changed,
        };
        report_dry_run_hash_status("Toolchain", &name, &cmp, ctx.add_missing, counts);
    } else {
        match update_sdk_yaml_toolchain_hash(
            ctx.config_path,
            &name,
            &computed_hash,
            ctx.dry_run,
            ctx.add_missing,
        ) {
            Ok(Some(true)) => {
                counts.updated += 1;
            }
            Ok(None) => {
                counts.skipped += 1;
            }
            Ok(Some(false)) => {
                // Hash unchanged
            }
            Err(e) => {
                messages::error(&format!("Failed to update sdk.yml for {}: {}", name, e));
                counts.skipped += 1;
            }
        }
    }

    if ctx.verbose {
        messages::verbose(&format!(
            "Computed hash: {}\nFile size: {} bytes",
            computed_hash,
            fs::metadata(&archive_path).map(|m| m.len()).unwrap_or(0)
        ));
    }
}

/// Handle the hash-toolchains command
pub(crate) fn handle_toolchains_hash_command(
    file_filter: Option<&str>,
    dry_run: bool,
    verbose: bool,
    add_missing: bool,
) {
    messages::set_verbose(verbose);

    let (_workspace_path, config_path) = match require_workspace_or_return() {
        Ok(paths) => paths,
        Err(()) => return,
    };

    let sdk_config = match load_sdk_config_or_return(&config_path, verbose) {
        Ok(config) => config,
        Err(()) => return,
    };

    let Some(toolchains) = &sdk_config.toolchains else {
        messages::status("No toolchains section found in sdk.yml");
        return;
    };

    if toolchains.is_empty() {
        messages::status("toolchains section is empty");
        return;
    }

    let owned_names = match resolve_toolchains_owned_scope(&config_path) {
        Ok(scope) => scope,
        Err(()) => return,
    };

    let mirror_path = resolve_mirror(None);

    // Filter toolchains to only those applicable to this host
    let host_info = dsdk_cli::host::detect_host_info();
    let applicable: Vec<_> = toolchains
        .iter()
        .filter(|tc| dsdk_cli::host::is_applicable(*tc, &host_info))
        .collect();

    if applicable.is_empty() {
        messages::status(&format!(
            "No toolchains applicable for {} {}",
            host_info.os, host_info.arch
        ));
        return;
    }

    messages::status("Computing SHA256 hashes for toolchain entries...");

    let ctx = ToolchainHashContext {
        owned_names: &owned_names,
        file_filter,
        mirror_path: &mirror_path,
        config_path: &config_path,
        dry_run,
        add_missing,
        verbose,
    };

    let mut counts = HashCounts::default();
    for toolchain in &applicable {
        process_toolchain_hash(toolchain, &ctx, &mut counts);
    }

    print_hash_command_summary(dry_run, &counts);

    if counts.processed == 0 {
        messages::info("No toolchains matched the filter or no toolchain entries found");
    }
}

#[derive(Default)]
struct SyncCounts {
    synced: usize,
    skipped: usize,
    failed: usize,
}

fn print_sync_summary(dry_run: bool, counts: &SyncCounts) {
    messages::status("\n=== Summary ===");
    if dry_run {
        messages::status(&format!("Would sync: {}", counts.synced));
        messages::status("(Dry run mode - no changes were made)");
    } else {
        messages::status(&format!("Synced:  {}", counts.synced));
        messages::status(&format!("Skipped: {}", counts.skipped));
        messages::status(&format!("Failed:  {}", counts.failed));
    }
}

fn filter_copy_files(
    copy_files: &[config::CopyFileConfig],
    file_filter: Option<&str>,
) -> Vec<config::CopyFileConfig> {
    let host_info = dsdk_cli::host::detect_host_info();
    dsdk_cli::host::applicable_entries(copy_files, &host_info, "copy_files entry", |cf| &cf.dest)
        .into_iter()
        .filter(|cf| {
            file_filter.is_none_or(|filter| cf.dest.contains(filter) || cf.source.contains(filter))
        })
        .cloned()
        .collect()
}

struct SyncFilesContext<'a> {
    workspace_path: &'a Path,
    mirror_path: &'a Path,
    config_source_dir: &'a Path,
    mode_str: &'a str,
    dry_run: bool,
    force: bool,
}

fn resolve_local_extends_copy_file_sources(
    sdk_config: &mut config::SdkConfig,
    config_source_dir: &Path,
) -> Result<(), String> {
    let Some(targets_dir) = config_source_dir.parent() else {
        return Ok(());
    };
    if targets_dir.file_name().and_then(|name| name.to_str()) != Some("targets") {
        return Ok(());
    }
    let Some(source_root) = targets_dir.parent() else {
        return Ok(());
    };

    let source_config_path = config_source_dir.join(SDK_CONFIG_FILE);
    let target = config_source_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            format!(
                "Could not determine target name from {}",
                config_source_dir.display()
            )
        })?;
    let source_config = config::load_config(&source_config_path)
        .map_err(|e| format!("Failed to load {}: {}", source_config_path.display(), e))?;
    if source_config.extends.is_none() {
        return Ok(());
    }
    let sources = [source_root.to_string_lossy().into_owned()];
    let mut source_resolution =
        crate::init_cmd::resolve_extends_chain_from_source(&source_config_path, target, &sources)?;
    expand_manifest_vars_in_config(&mut source_resolution.merged);

    if let (Some(workspace_files), Some(source_files)) = (
        sdk_config.copy_files.as_mut(),
        source_resolution.merged.copy_files.as_ref(),
    ) {
        for workspace_file in workspace_files {
            if is_url(&workspace_file.source) {
                continue;
            }
            if let Some(source_file) = source_files
                .iter()
                .find(|source_file| source_file.dest == workspace_file.dest)
            {
                workspace_file.source.clone_from(&source_file.source);
            }
        }
    }

    Ok(())
}

fn report_dry_run_url_sync(
    copy_file: &config::CopyFileConfig,
    dest_path: &Path,
    use_cache: bool,
    use_symlink: bool,
    expected_sha256: &Option<String>,
    mirror_path: &Path,
) {
    messages::status(&format!("  Would download to: {}", dest_path.display()));
    if use_cache {
        messages::status(&format!(
            "  Cache: enabled (mirror: {})",
            mirror_path.display()
        ));
    }
    if use_symlink {
        messages::status("  Symlink: true");
    }
    if expected_sha256.is_some() {
        messages::status("  SHA256 verification: enabled");
    }
    match copy_file.resolved_headers() {
        Ok(h) if !h.is_empty() => {
            let names: Vec<&str> = h.iter().map(|(n, _)| n.as_str()).collect();
            messages::status(&format!("  Header(s): {}", names.join(", ")));
        }
        Ok(_) => {}
        Err(e) => messages::status(&format!("  Header(s): would fail -- {}", e)),
    }
    match copy_file.resolved_basic_auth() {
        Ok(Some(_)) => messages::status("  Basic auth: enabled (credentials redacted)"),
        Ok(None) => {}
        Err(e) => messages::status(&format!("  Basic auth: would fail -- {}", e)),
    }
}

fn process_url_copy_file(
    copy_file: &config::CopyFileConfig,
    ctx: &SyncFilesContext,
    processed_urls: &mut HashSet<String>,
    counts: &mut SyncCounts,
) {
    // Skip duplicate URLs
    if !processed_urls.insert(copy_file.source.clone()) {
        messages::verbose(&format!("Skipping duplicate URL: {}", copy_file.source));
        return;
    }

    let expanded_dest = expand_env_vars(&copy_file.dest);
    let dest_path = ctx.workspace_path.join(&expanded_dest);
    let use_cache = copy_file.cache.unwrap_or(false);
    let use_symlink = copy_file.symlink.unwrap_or(false) && use_cache;
    let expected_sha256 = copy_file.sha256.clone();

    messages::status(&format!(
        "{}Processing: {} -> {}",
        ctx.mode_str, copy_file.source, copy_file.dest
    ));

    if ctx.dry_run {
        report_dry_run_url_sync(
            copy_file,
            &dest_path,
            use_cache,
            use_symlink,
            &expected_sha256,
            ctx.mirror_path,
        );
        counts.synced += 1;
        return;
    }

    // Check if file exists and --force is not set
    if dest_path.exists() && !ctx.force {
        messages::info(&format!(
            "  Skipping: {} already exists (use --force to overwrite)",
            copy_file.dest
        ));
        counts.skipped += 1;
        return;
    }

    // Download the file
    let headers = match copy_file.resolved_headers() {
        Ok(h) => h,
        Err(e) => {
            messages::error(&format!("  Failed to sync {}: {}", copy_file.dest, e));
            counts.failed += 1;
            return;
        }
    };
    let basic_auth = match copy_file.resolved_basic_auth() {
        Ok(a) => a,
        Err(e) => {
            messages::error(&format!("  Failed to sync {}: {}", copy_file.dest, e));
            counts.failed += 1;
            return;
        }
    };

    // Expand $VAR/${VAR} in the source URL, matching process_copy_files
    // so cache-path hashing stays consistent across both code paths.
    let expanded_url = expand_env_vars(&copy_file.source);
    match download_file_with_cache(DownloadConfig {
        url: &expanded_url,
        dest_path: &dest_path,
        mirror_path: ctx.mirror_path,
        use_cache,
        expected_sha256: expected_sha256.as_deref(),
        post_data: copy_file.post_data.as_deref(),
        headers: &headers,
        basic_auth: basic_auth.as_ref().map(|(u, p)| (u.as_str(), p.as_str())),
        multi_progress: None,
        use_symlink,
    }) {
        Ok(_) => {
            messages::success(&format!("  Synced: {}", copy_file.dest));
            counts.synced += 1;
        }
        Err(e) => {
            messages::error(&format!("  Failed to sync {}: {}", copy_file.dest, e));
            counts.failed += 1;
        }
    }
}

fn process_local_copy_file(
    copy_file: &config::CopyFileConfig,
    ctx: &SyncFilesContext,
    counts: &mut SyncCounts,
) {
    let expanded_source = expand_env_vars(&copy_file.source);
    let wildcard_source = has_wildcards(&expanded_source);
    let sources = if wildcard_source {
        match expand_glob_pattern(&expanded_source, ctx.config_source_dir) {
            Ok(matches) if !matches.is_empty() => matches,
            Ok(_) => {
                messages::error(&format!("  No files matched pattern: {}", copy_file.source));
                counts.failed += 1;
                return;
            }
            Err(e) => {
                messages::error(&format!(
                    "  Failed to expand pattern {}: {}",
                    copy_file.source, e
                ));
                counts.failed += 1;
                return;
            }
        }
    } else {
        let source_path = if Path::new(&expanded_source).is_absolute() {
            PathBuf::from(&expanded_source)
        } else {
            ctx.config_source_dir.join(&expanded_source)
        };
        if !source_path.exists() {
            messages::error(&format!(
                "  Source file does not exist: {}",
                source_path.display()
            ));
            counts.failed += 1;
            return;
        }
        vec![(source_path, PathBuf::new())]
    };

    let expanded_dest = expand_env_vars(&copy_file.dest);
    messages::status(&format!(
        "{}Processing: {} -> {}",
        ctx.mode_str, copy_file.source, copy_file.dest
    ));

    for (source_path, relative_path) in sources {
        let dest_path = if wildcard_source {
            ctx.workspace_path.join(&expanded_dest).join(relative_path)
        } else {
            ctx.workspace_path.join(&expanded_dest)
        };

        process_local_copy_match(copy_file, &source_path, &dest_path, ctx, counts);
    }
}

fn process_local_copy_match(
    copy_file: &config::CopyFileConfig,
    source_path: &Path,
    dest_path: &Path,
    ctx: &SyncFilesContext,
    counts: &mut SyncCounts,
) {
    if ctx.dry_run {
        messages::status(&format!("  Would copy to: {}", dest_path.display()));
        counts.synced += 1;
        return;
    }
    // Check if destination exists and --force is not set
    if dest_path.exists() && !ctx.force {
        messages::info(&format!(
            "  Skipping: {} already exists (use --force to overwrite)",
            copy_file.dest
        ));
        counts.skipped += 1;
        return;
    }

    // Handle directories
    if source_path.is_dir() {
        match copy_dir_recursive(source_path, dest_path) {
            Ok(_) => {
                messages::success(&format!("  Synced directory: {}", copy_file.dest));
                counts.synced += 1;
            }
            Err(e) => {
                messages::error(&format!(
                    "  Failed to sync directory {}: {}",
                    copy_file.dest, e
                ));
                counts.failed += 1;
            }
        }
    } else {
        // Single file copy
        match copy_single_file(source_path, dest_path, &copy_file.source, &copy_file.dest) {
            Ok(_) => {
                messages::success(&format!("  Synced: {}", copy_file.dest));
                counts.synced += 1;
            }
            Err(e) => {
                messages::error(&format!("  Failed to sync {}: {}", copy_file.dest, e));
                counts.failed += 1;
            }
        }
    }
}

/// Handle the sync-files command - re-run copy_files operation
pub(crate) fn handle_sync_files_hash_command(
    file_filter: Option<&str>,
    dry_run: bool,
    verbose: bool,
    force: bool,
) {
    // Set verbose mode for this command
    messages::set_verbose(verbose);

    let (workspace_path, config_path) = match require_workspace_or_return() {
        Ok(paths) => paths,
        Err(()) => return,
    };

    let mut sdk_config = match load_sdk_config_or_return(&config_path, verbose) {
        Ok(config) => config,
        Err(()) => return,
    };

    // Expand manifest ${{ VAR }} variables in copy_files source and dest
    expand_manifest_vars_in_config(&mut sdk_config);

    match sdk_config.copy_files.as_ref() {
        Some(copy_files) if !copy_files.is_empty() => {}
        Some(_) => {
            messages::status("copy_files section is empty");
            return;
        }
        None => {
            messages::status("No copy_files section found in sdk.yml");
            return;
        }
    }

    // Expand mirror path
    let mirror_path = resolve_mirror(None);

    // Determine the base directory for resolving relative source paths in copy_files.
    // If config_source_dir is a remote URL, re-clone the repo to a fresh temp directory.
    let (_temp_clone_dir, config_source_dir) = {
        let (dir, temp) = resolve_config_source_dir_from_marker(&workspace_path, &config_path);
        (temp, dir)
    };
    // _temp_clone_dir must stay alive for the duration of the function

    if let Err(e) = resolve_local_extends_copy_file_sources(&mut sdk_config, &config_source_dir) {
        messages::error(&format!(
            "Failed to resolve local copy_files sources: {}",
            e
        ));
        std::process::exit(1);
    }

    // Filter files if a specific filter is provided
    let Some(copy_files) = sdk_config.copy_files.as_ref() else {
        return;
    };
    let files_to_process = filter_copy_files(copy_files, file_filter);

    if files_to_process.is_empty() {
        messages::info("No files matched the filter");
        return;
    }

    let mode_str = if dry_run { "[DRY RUN] " } else { "" };
    messages::status(&format!(
        "{}Syncing {} file(s) to workspace...",
        mode_str,
        files_to_process.len()
    ));

    // Separate URL downloads from local file operations
    let (url_files, local_files): (Vec<_>, Vec<_>) =
        files_to_process.iter().partition(|cf| is_url(&cf.source));

    let ctx = SyncFilesContext {
        workspace_path: &workspace_path,
        mirror_path: &mirror_path,
        config_source_dir: &config_source_dir,
        mode_str,
        dry_run,
        force,
    };

    let mut counts = SyncCounts::default();
    let mut processed_urls = HashSet::new();

    // Process URL downloads
    for copy_file in &url_files {
        process_url_copy_file(copy_file, &ctx, &mut processed_urls, &mut counts);
    }

    // Process local files
    for copy_file in &local_files {
        process_local_copy_file(copy_file, &ctx, &mut counts);
    }

    print_sync_summary(dry_run, &counts);

    if counts.failed > 0 {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn fragment_git(name: &str) -> config::GitConfig {
        config::GitConfig {
            name: name.to_string(),
            url: "https://example.com/x.git".to_string(),
            commit: "main".to_string(),
            ..Default::default()
        }
    }

    fn write_file(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn layered_fragments_config() -> config::SdkConfig {
        config::SdkConfig {
            gits: vec![
                fragment_git("build"),
                fragment_git("app"),
                fragment_git("gone"),
            ],
            build_folder: Some(vec!["build".to_string(), "build-own".to_string()]),
            copy_files: Some(vec![
                copy_entry("frag/own-app.mk", "build-own/app.mk"),
                copy_entry("frag/app.mk", "build/app.mk"),
                copy_entry("frag/other.mk", "build/other.mk"),
                copy_entry("extra.mk", "extra.mk"),
            ]),
            ..Default::default()
        }
    }

    fn copy_entry(source: &str, dest: &str) -> config::CopyFileConfig {
        config::CopyFileConfig {
            source: source.to_string(),
            dest: dest.to_string(),
            cache: None,
            sha256: None,
            post_data: None,
            symlink: None,
            headers: None,
            basic_auth: None,
            os: None,
        }
    }

    #[test]
    fn test_fragment_export_ships_only_the_fragments_in_use() {
        let (_tmp, ws) = create_test_workspace();
        write_file(&ws, "build-own/app.mk", "app-build:\n\t@true\n");
        write_file(&ws, "build/app.mk", "app-test:\n\t@true\n");
        write_file(&ws, "build/gone.mk", "gone-build:\n\t@true\n");
        let mut merged = layered_fragments_config();
        merged.gits.retain(|g| g.name != "gone");

        let files = prepare_fragment_export(&ws, &mut merged).expect("export");

        // build/app.mk is shadowed and not included; build/gone.mk is for a
        // git the release no longer has.
        assert_eq!(files, vec![PathBuf::from("build-own/app.mk")]);
        let names: Vec<_> = merged.gits.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, vec!["app"]);
        let dests: Vec<_> = merged
            .copy_files
            .iter()
            .flatten()
            .map(|c| c.dest.as_str())
            .collect();
        assert_eq!(dests, vec!["build-own/app.mk", "extra.mk"]);
    }

    #[test]
    fn test_fragment_export_keeps_a_shadowed_fragment_that_is_included() {
        let (_tmp, ws) = create_test_workspace();
        write_file(
            &ws,
            "build-own/app.mk",
            "-include $(WORKSPACE)/build/app.mk\napp-clean:\n\t@true\n",
        );
        write_file(&ws, "build/app.mk", "app-test:\n\t@true\n");
        let mut merged = layered_fragments_config();

        let files = prepare_fragment_export(&ws, &mut merged).expect("export");

        assert_eq!(
            files,
            vec![
                PathBuf::from("build-own/app.mk"),
                PathBuf::from("build/app.mk")
            ]
        );
    }

    #[test]
    fn test_fragment_export_rejects_an_include_of_a_helper_it_would_miss() {
        let (_tmp, ws) = create_test_workspace();
        write_file(
            &ws,
            "build/app.mk",
            "include build/helper.mk\napp-test:\n\t@true\n",
        );
        write_file(&ws, "build/helper.mk", "X := 1\n");
        let mut merged = layered_fragments_config();
        merged.build_folder = None;

        let err = prepare_fragment_export(&ws, &mut merged).expect_err("helper");
        assert!(err.contains("build/helper.mk"), "{}", err);
    }

    #[test]
    fn test_fragment_export_with_marked_gits_names_the_folders_it_ships() {
        let (_tmp, ws) = create_test_workspace();
        write_file(&ws, "build-own/app.mk", "app-build:\n\t@true\n");
        write_file(&ws, "build/app.mk", "app-test:\n\t@true\n");
        write_file(&ws, "build/other.mk", "other-build:\n\t@true\n");
        let mark = |name: &str| config::GitConfig {
            fragments: Some(true),
            ..fragment_git(name)
        };
        let mut merged = config::SdkConfig {
            gits: vec![mark("build"), fragment_git("app"), mark("build-own")],
            ..Default::default()
        };

        let files = prepare_fragment_export(&ws, &mut merged).expect("export");

        // build-own is searched first and wins for app; other has no git.
        assert_eq!(files, vec![PathBuf::from("build-own/app.mk")]);
        let names: Vec<_> = merged.gits.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, vec!["app"]);
        assert_eq!(merged.build_folder, Some(vec!["build-own".to_string()]));
    }

    #[test]
    fn test_fragment_export_with_marked_gits_lists_the_winning_folder_last() {
        let (_tmp, ws) = create_test_workspace();
        write_file(&ws, "build-own/app.mk", "app-build:\n\t@true\n");
        write_file(&ws, "build/app.mk", "app-test:\n\t@true\n");
        write_file(&ws, "build/other.mk", "other-build:\n\t@true\n");
        let mark = |name: &str| config::GitConfig {
            fragments: Some(true),
            ..fragment_git(name)
        };
        let mut merged = config::SdkConfig {
            gits: vec![
                mark("build"),
                fragment_git("app"),
                fragment_git("other"),
                mark("build-own"),
            ],
            ..Default::default()
        };

        let files = prepare_fragment_export(&ws, &mut merged).expect("export");

        assert_eq!(
            files,
            vec![
                PathBuf::from("build-own/app.mk"),
                PathBuf::from("build/other.mk")
            ]
        );
        // The flattened build_folder: keeps the marked gits' priority: the
        // later folder wins, so build-own must come after build.
        assert_eq!(
            merged.build_folder,
            Some(vec!["build".to_string(), "build-own".to_string()])
        );
    }

    // Test helper function to create a temporary workspace
    fn create_test_workspace() -> (TempDir, PathBuf) {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let workspace_path = temp_dir.path().to_path_buf();
        (temp_dir, workspace_path)
    }

    // Test helper to create a minimal SDK config
    fn create_test_sdk_config(temp_dir: &Path) -> PathBuf {
        let config_content = r#"
mirror: /tmp/test-mirror
gits:
  - name: test-repo
    url: https://github.com/test/repo.git
    commit: main
    build:
      - "@echo Building test-repo"
"#;
        let config_path = temp_dir.join(SDK_CONFIG_FILE);
        fs::write(&config_path, config_content).expect("Failed to write test config");
        config_path
    }

    #[test]
    fn test_generate_release_config_basic() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let config_path = create_test_sdk_config(&workspace_path);

        // Test basic config generation
        let tag = "v1.0.0";
        let exclude_regex = None;
        let skipped_repos = vec![];
        let tagged_repos = vec![];

        let result = generate_release_config(
            &config_path,
            Some(tag),
            &exclude_regex,
            &skipped_repos,
            &tagged_repos,
        );
        assert!(result.is_ok());

        // Check that the release config file was created
        let release_config_path = workspace_path.join("sdk_v1_0_0.yml");
        assert!(release_config_path.exists());

        // Verify the content has been updated
        let release_content =
            fs::read_to_string(&release_config_path).expect("Failed to read release config");
        assert!(release_content.contains("commit: v1.0.0"));
        assert!(!release_content.contains("commit: main")); // Original commit should be replaced
    }

    #[test]
    fn test_generate_release_config_with_skipped_repos() {
        let (_temp_dir, workspace_path) = create_test_workspace();

        // Create a config with multiple repositories
        let config_content = r#"
mirror: /tmp/test-mirror
gits:
  - name: test-repo
    url: https://github.com/test/repo.git
    commit: main
  - name: skipped-repo
    url: https://github.com/test/skipped.git
    commit: feature-branch
  - name: another-repo
    url: https://github.com/test/another.git
    commit: develop
"#;
        let config_path = workspace_path.join(SDK_CONFIG_FILE);
        fs::write(&config_path, config_content).expect("Failed to write test config");

        let tag = "v2.0.0";
        let exclude_regex = None;
        let skipped_repos = vec!["skipped-repo".to_string()];
        let tagged_repos = vec!["test-repo".to_string(), "another-repo".to_string()];

        let result = generate_release_config(
            &config_path,
            Some(tag),
            &exclude_regex,
            &skipped_repos,
            &tagged_repos,
        );
        assert!(result.is_ok());

        // Check the generated config (should be sdk_release.yml due to non-empty skipped_repos)
        let release_config_path = workspace_path.join("sdk_release.yml");
        let release_content =
            fs::read_to_string(&release_config_path).expect("Failed to read release config");

        // test-repo should be updated
        assert!(release_content.contains("name: test-repo"));
        assert!(release_content.contains("commit: v2.0.0"));

        // skipped-repo should keep original commit
        assert!(release_content.contains("name: skipped-repo"));
        assert!(release_content.contains("commit: feature-branch"));

        // another-repo should be updated
        assert!(release_content.contains("name: another-repo"));
        // The config should have both the original and new commits for different repos
        assert!(release_content.contains("commit: feature-branch")); // skipped repo
    }

    #[test]
    fn test_generate_release_config_filename_sanitization() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let config_path = create_test_sdk_config(&workspace_path);

        // Test with tag that contains special characters
        let tag = "v1.0.0/rc.1:test";
        let exclude_regex = None;
        let skipped_repos = vec![];
        let tagged_repos = vec![];

        let result = generate_release_config(
            &config_path,
            Some(tag),
            &exclude_regex,
            &skipped_repos,
            &tagged_repos,
        );
        assert!(result.is_ok());

        // Check that special characters are sanitized in filename
        let sanitized_filename = "sdk_v1_0_0_rc_1_test.yml";
        let release_config_path = workspace_path.join(sanitized_filename);
        assert!(release_config_path.exists());

        // But the tag in the content should remain unchanged
        let release_content =
            fs::read_to_string(&release_config_path).expect("Failed to read release config");
        assert!(release_content.contains("commit: v1.0.0/rc.1:test"));
    }

    #[test]
    fn test_release_config_preserves_structure() {
        let (_temp_dir, workspace_path) = create_test_workspace();

        // Create a config with dependencies and build commands
        let config_content = r#"
mirror: /tmp/test-mirror

copy_files:
  - source: os-dependencies.yml
    dest: os-dependencies.yml

gits:
  - name: base-repo
    url: https://github.com/test/base.git
    commit: main
    build:
      - "make configure"
      - "make all"

  - name: dependent-repo
    url: https://github.com/test/dependent.git
    commit: develop
    depends_on:
      - base-repo
    build:
      - "cmake ."
      - "make"

  - name: simple-repo
    url: https://github.com/test/simple.git
    commit: feature-xyz
"#;
        let config_path = workspace_path.join(SDK_CONFIG_FILE);
        fs::write(&config_path, config_content).expect("Failed to write test config");

        let tag = "v3.0.0";
        let exclude_regex = None;
        let skipped_repos = vec![];
        let tagged_repos = vec![];

        let result = generate_release_config(
            &config_path,
            Some(tag),
            &exclude_regex,
            &skipped_repos,
            &tagged_repos,
        );
        assert!(result.is_ok());

        let release_config_path = workspace_path.join("sdk_v3_0_0.yml");
        let release_content =
            fs::read_to_string(&release_config_path).expect("Failed to read release config");

        // Verify structure is preserved
        assert!(release_content.contains("mirror: /tmp/test-mirror"));
        assert!(release_content.contains("copy_files:"));

        // Verify dependencies are preserved
        assert!(release_content.contains("depends_on:"));
        assert!(release_content.contains("- base-repo"));

        // Verify build commands are preserved
        assert!(release_content.contains("build:"));
        assert!(release_content.contains("- \"make configure\""));
        assert!(release_content.contains("- \"cmake .\""));

        // Verify commits are updated
        assert!(release_content.contains("commit: v3.0.0"));
        assert!(!release_content.contains("commit: main"));
        assert!(!release_content.contains("commit: develop"));
        assert!(!release_content.contains("commit: feature-xyz"));
    }

    #[test]
    fn test_regex_compilation_and_matching() {
        // Test that our regex patterns work as expected
        let pattern = "optee.*";
        let regex = Regex::new(pattern).expect("Failed to compile regex");

        assert!(regex.is_match("optee_os"));
        assert!(regex.is_match("optee_client"));
        assert!(regex.is_match("optee_test"));
        assert!(!regex.is_match("linux"));
        assert!(!regex.is_match("buildroot"));

        // Test more complex pattern
        let complex_pattern = "^(optee|test)_.*";
        let complex_regex = Regex::new(complex_pattern).expect("Failed to compile complex regex");

        assert!(complex_regex.is_match("optee_os"));
        assert!(complex_regex.is_match("test_repo"));
        assert!(!complex_regex.is_match("linux_optee"));
    }

    #[test]
    fn test_release_config_edge_cases() {
        let (_temp_dir, workspace_path) = create_test_workspace();

        // Test with config that has no gits section
        let minimal_config = r#"
mirror: /tmp/test-mirror
gits:
"#;
        let config_path = workspace_path.join(SDK_CONFIG_FILE);
        fs::write(&config_path, minimal_config).expect("Failed to write minimal config");

        let result = generate_release_config(&config_path, Some("v1.0.0"), &None, &[], &[]);
        assert!(result.is_ok());

        let release_config_path = workspace_path.join("sdk_v1_0_0.yml");
        assert!(release_config_path.exists());
    }

    #[test]
    fn test_release_config_indentation_preservation() {
        let (_temp_dir, workspace_path) = create_test_workspace();

        // Test with various indentation patterns
        let config_content = r#"
mirror: /tmp/test-mirror
gits:
  - name: repo1
    url: https://github.com/test/repo1.git
    commit: main
  - name: repo2
    url: https://github.com/test/repo2.git
    commit: develop
    depends_on:
      - repo1
"#;
        let config_path = workspace_path.join(SDK_CONFIG_FILE);
        fs::write(&config_path, config_content).expect("Failed to write indented config");

        let result = generate_release_config(&config_path, Some("v1.0.0"), &None, &[], &[]);
        assert!(result.is_ok());

        let release_config_path = workspace_path.join("sdk_v1_0_0.yml");
        let release_content =
            fs::read_to_string(&release_config_path).expect("Failed to read release config");

        // Check that indentation is preserved for commit lines
        assert!(release_content.contains("    commit: v1.0.0"));
        assert!(release_content.contains("  - name: repo1"));
        assert!(release_content.contains("      - repo1"));
    }

    #[test]
    fn test_invalid_regex_pattern() {
        // Test that invalid regex patterns are handled gracefully
        let invalid_patterns = vec![
            "[",     // Unclosed bracket
            "\\",    // Trailing backslash
            "(?P<)", // Invalid named group
        ];

        for pattern in invalid_patterns {
            let result = Regex::new(pattern);
            assert!(result.is_err(), "Pattern '{}' should be invalid", pattern);
        }
    }

    #[test]
    fn test_sync_copy_files_expands_wildcard_sources() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let source_dir = temp_dir.path().join("source");
        let workspace_dir = temp_dir.path().join("workspace");
        let patches_dir = source_dir.join("patches");
        fs::create_dir_all(&patches_dir).expect("Failed to create patches directory");
        fs::create_dir_all(&workspace_dir).expect("Failed to create workspace directory");
        fs::write(patches_dir.join("one.patch"), "one").expect("Failed to write first patch");
        fs::write(patches_dir.join("two.patch"), "two").expect("Failed to write second patch");

        let copy_file = config::CopyFileConfig {
            source: "patches/*.patch".to_string(),
            dest: "patches/".to_string(),
            cache: None,
            symlink: None,
            sha256: None,
            post_data: None,
            headers: None,
            basic_auth: None,
            os: None,
        };
        let ctx = SyncFilesContext {
            workspace_path: &workspace_dir,
            mirror_path: temp_dir.path(),
            config_source_dir: &source_dir,
            mode_str: "",
            dry_run: false,
            force: true,
        };
        let mut counts = SyncCounts::default();

        process_local_copy_file(&copy_file, &ctx, &mut counts);

        assert_eq!(counts.synced, 2);
        assert_eq!(counts.failed, 0);
        assert_eq!(
            fs::read_to_string(workspace_dir.join("patches/one.patch"))
                .expect("Failed to read copied patch"),
            "one"
        );
        assert_eq!(
            fs::read_to_string(workspace_dir.join("patches/two.patch"))
                .expect("Failed to read copied patch"),
            "two"
        );
    }

    #[test]
    fn test_sync_copy_files_resolves_inherited_local_sources() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let source_root = temp_dir.path().join("manifests");
        let base_dir = source_root.join("targets/base");
        let derived_dir = source_root.join("targets/derived");
        let workspace_dir = temp_dir.path().join("workspace");
        let overlays_dir = workspace_dir.join(dsdk_cli::workspace::OVERLAYS_DIR);
        fs::create_dir_all(&base_dir).expect("Failed to create base target");
        fs::create_dir_all(&derived_dir).expect("Failed to create derived target");
        fs::create_dir_all(&overlays_dir).expect("Failed to create overlays directory");
        fs::create_dir_all(&workspace_dir).expect("Failed to create workspace");
        fs::write(base_dir.join("motd.txt"), "base message")
            .expect("Failed to write base copy file");

        let base_sdk = "gits: []\ncopy_files:\n  - source: motd.txt\n    dest: motd.txt\n";
        let derived_sdk = "extends: base\ngits: []\n";
        fs::write(base_dir.join(SDK_CONFIG_FILE), base_sdk).expect("Failed to write base config");
        fs::write(derived_dir.join(SDK_CONFIG_FILE), derived_sdk)
            .expect("Failed to write derived config");
        fs::write(
            overlays_dir.join(format!("base-{}", SDK_CONFIG_FILE)),
            base_sdk,
        )
        .expect("Failed to write workspace base config");
        let workspace_config = workspace_dir.join(SDK_CONFIG_FILE);
        fs::write(&workspace_config, derived_sdk).expect("Failed to write workspace config");

        let mut sdk_config = dsdk_cli::workspace::load_config_with_extends(&workspace_config)
            .expect("Failed to load workspace config");
        resolve_local_extends_copy_file_sources(&mut sdk_config, &derived_dir)
            .expect("Failed to resolve inherited source");

        let copy_file = &sdk_config.copy_files.as_ref().expect("Missing copy_files")[0];
        assert_eq!(
            copy_file.source,
            base_dir.join("motd.txt").to_string_lossy()
        );

        let ctx = SyncFilesContext {
            workspace_path: &workspace_dir,
            mirror_path: temp_dir.path(),
            config_source_dir: &derived_dir,
            mode_str: "",
            dry_run: false,
            force: true,
        };
        let mut counts = SyncCounts::default();
        process_local_copy_file(copy_file, &ctx, &mut counts);

        assert_eq!(counts.synced, 1);
        assert_eq!(counts.failed, 0);
        assert_eq!(
            fs::read_to_string(workspace_dir.join("motd.txt")).expect("Failed to read synced file"),
            "base message"
        );
    }

    /// Verify that manifest variables are resolved in copy_files entries before
    /// sync-copy-files processes them, so ${{ VAR }} paths reach the file system
    /// layer already expanded.
    #[test]
    fn test_sync_copy_files_manifest_var_expansion() {
        use dsdk_cli::workspace::{expand_manifest_vars, resolve_variables};
        use std::collections::HashMap;

        // Simulate the variables section of an sdk.yml
        let mut raw_vars: HashMap<String, String> = HashMap::new();
        raw_vars.insert("HOME_FOLDER".to_string(), "/home/testuser".to_string());
        raw_vars.insert("PLATFORM".to_string(), "linux/amd64".to_string());

        let vars = resolve_variables(&raw_vars);

        // copy_files source containing a manifest variable
        let source = "${{ HOME_FOLDER }}/.bashrc".to_string();
        let dest = "configs/${{ PLATFORM }}/init.sh".to_string();

        let expanded_source = expand_manifest_vars(&source, &vars);
        let expanded_dest = expand_manifest_vars(&dest, &vars);

        assert_eq!(
            expanded_source, "/home/testuser/.bashrc",
            "source path must have ${{{{ HOME_FOLDER }}}} expanded"
        );
        assert_eq!(
            expanded_dest, "configs/linux/amd64/init.sh",
            "dest path must have ${{{{ PLATFORM }}}} expanded"
        );

        // An unreferenced variable must be left unchanged (not silently swallowed)
        let unknown = "${{ UNKNOWN_VAR }}/file".to_string();
        assert_eq!(
            expand_manifest_vars(&unknown, &vars),
            "${{ UNKNOWN_VAR }}/file",
            "unknown variables must remain unchanged"
        );
    }

    /// Verify that manifest variables are resolved in copy_files entries before
    /// hash-copy-files processes them, so ${{ VAR }} paths reach ensure_file_in_mirror
    /// already expanded.
    #[test]
    fn test_hash_copy_files_manifest_var_expansion() {
        use dsdk_cli::workspace::{expand_manifest_vars, resolve_variables};
        use std::collections::HashMap;

        let mut raw_vars: HashMap<String, String> = HashMap::new();
        raw_vars.insert("HOME_FOLDER".to_string(), "/home/testuser".to_string());
        raw_vars.insert(
            "ARTIFACTS".to_string(),
            "https://example.com/files".to_string(),
        );

        let vars = resolve_variables(&raw_vars);

        // Local path with manifest variable
        let source = "${{ HOME_FOLDER }}/.bashrc".to_string();
        assert_eq!(
            expand_manifest_vars(&source, &vars),
            "/home/testuser/.bashrc",
            "local source must have ${{{{ HOME_FOLDER }}}} expanded before path resolution"
        );

        // URL with manifest variable
        let url_source = "${{ ARTIFACTS }}/tool.tar.gz".to_string();
        assert_eq!(
            expand_manifest_vars(&url_source, &vars),
            "https://example.com/files/tool.tar.gz",
            "URL source must have manifest variable expanded"
        );

        // Unknown variable must remain unchanged, not silently become empty
        let unknown = "${{ NOT_DEFINED }}/config".to_string();
        assert_eq!(
            expand_manifest_vars(&unknown, &vars),
            "${{ NOT_DEFINED }}/config",
            "unresolved variables must be left as-is"
        );
    }

    /// Verify that ensure_file_in_mirror returns the source path successfully
    /// when given a pre-expanded absolute path to an existing file.
    #[test]
    fn test_ensure_file_in_mirror_expanded_source() {
        use dsdk_cli::config::CopyFileConfig;

        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let mirror_dir = TempDir::new().expect("Failed to create mirror dir");

        // Create a real source file
        let source_file = temp_dir.path().join("test_source.txt");
        fs::write(&source_file, "hello").expect("Failed to write test file");

        let copy_file = CopyFileConfig {
            source: source_file.to_string_lossy().to_string(),
            dest: "output.txt".to_string(),
            cache: None,
            symlink: None,
            sha256: None,
            post_data: None,
            headers: None,
            basic_auth: None,
            os: None,
        };

        let result = ensure_file_in_mirror(&copy_file, temp_dir.path(), mirror_dir.path());
        assert!(
            result.is_ok(),
            "ensure_file_in_mirror must succeed for an existing absolute path: {:?}",
            result.err()
        );
        assert_eq!(result.unwrap(), source_file);
    }

    /// Verify that ensure_file_in_mirror returns an error for an unexpanded
    /// manifest variable token, confirming that calling code must expand variables
    /// before passing CopyFileConfig entries to this helper.
    #[test]
    fn test_ensure_file_in_mirror_unexpanded_var_returns_error() {
        use dsdk_cli::config::CopyFileConfig;

        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let mirror_dir = TempDir::new().expect("Failed to create mirror dir");

        let copy_file = CopyFileConfig {
            source: "${{ HOME_FOLDER }}/.bashrc".to_string(),
            dest: ".bashrc".to_string(),
            cache: None,
            symlink: None,
            sha256: None,
            post_data: None,
            headers: None,
            basic_auth: None,
            os: None,
        };

        let result = ensure_file_in_mirror(&copy_file, temp_dir.path(), mirror_dir.path());
        assert!(
            result.is_err(),
            "ensure_file_in_mirror must return an error when source contains an unexpanded \
             manifest variable"
        );
    }

    /// Verify that update_sdk_yaml_hash inserts a sha256 field when the entry
    /// has none and add_missing is true, and skips when add_missing is false.
    #[test]
    fn test_update_sdk_yaml_hash_add_missing() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");

        // A minimal sdk.yml with a copy_files entry that has no sha256 field
        let yaml = "\
copy_files:\n\
  - source: /home/user/.bashrc\n\
    dest: .bashrc\n";

        let config_path = temp_dir.path().join(SDK_CONFIG_FILE);
        fs::write(&config_path, yaml).expect("Failed to write sdk.yml");

        let fake_hash = "abc123def456";

        // Without --add-missing the function should skip and return Ok(None)
        let result =
            update_sdk_yaml_hash(&config_path, ".bashrc", fake_hash, false, false).unwrap();
        assert_eq!(result, None, "should return None when add_missing is false");

        // The file must be unchanged
        let content = fs::read_to_string(&config_path).unwrap();
        assert!(
            !content.contains("sha256:"),
            "sha256 must not be inserted when add_missing is false"
        );

        // With --add-missing the function should insert the sha256 line and return Ok(Some(true))
        let result = update_sdk_yaml_hash(&config_path, ".bashrc", fake_hash, false, true).unwrap();
        assert_eq!(
            result,
            Some(true),
            "should return Some(true) when sha256 is inserted"
        );

        let updated = fs::read_to_string(&config_path).unwrap();
        assert!(
            updated.contains(&format!("sha256: {}", fake_hash)),
            "sha256 field must be present after add_missing insertion"
        );

        // A second call with the same hash should report no change (Some(false))
        let result2 =
            update_sdk_yaml_hash(&config_path, ".bashrc", fake_hash, false, true).unwrap();
        assert_eq!(
            result2,
            Some(false),
            "second call with same hash should report no change"
        );
    }

    /// Verify that --add-missing in dry_run mode does not modify the file.
    #[test]
    fn test_update_sdk_yaml_hash_add_missing_dry_run() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");

        let yaml = "\
copy_files:\n\
  - source: /home/user/.bashrc\n\
    dest: .bashrc\n";

        let config_path = temp_dir.path().join(SDK_CONFIG_FILE);
        fs::write(&config_path, yaml).expect("Failed to write sdk.yml");

        let result = update_sdk_yaml_hash(&config_path, ".bashrc", "deadbeef", true, true).unwrap();
        assert_eq!(
            result,
            Some(true),
            "dry_run + add_missing should return Some(true)"
        );

        // File must remain unchanged in dry_run mode
        let content = fs::read_to_string(&config_path).unwrap();
        assert!(
            !content.contains("sha256:"),
            "sha256 must not be inserted in dry_run mode"
        );
    }

    // -----------------------------------------------------------------
    // generate_release_config tests with an embedded overlay: section
    // (extends:-scoped release)
    // -----------------------------------------------------------------

    #[test]
    fn test_generate_release_config_freezes_nested_overlay_gits_too() {
        let (_temp_dir, workspace_path) = create_test_workspace();

        // A single sdk.yml with both a top-level gits: list (this target's
        // own new entries) and a nested overlay: gits: modify: list (this
        // target's diff against the inherited base gits). One freeze pass
        // must update both sections in the same output file.
        let config_content = r#"
extends: platform-sdk
gits:
  - name: drone-camera
    url: https://example.com/camera.git
    commit: main
overlay:
  gits:
    remove:
      - mcuboot
    modify:
      - name: zephyr
        commit: v4.4.0
"#;
        let config_path = workspace_path.join(SDK_CONFIG_FILE);
        fs::write(&config_path, config_content).expect("Failed to write sdk.yml");

        let tagged_repos = vec!["drone-camera".to_string(), "zephyr".to_string()];
        let skipped_repos = vec![];

        let result = generate_release_config(
            &config_path,
            Some("v1.0.0"),
            &None,
            &skipped_repos,
            &tagged_repos,
        );
        assert!(result.is_ok());

        let output_path = workspace_path.join("sdk_v1_0_0.yml");
        assert!(output_path.exists());
        let content = fs::read_to_string(&output_path).expect("Failed to read output");

        // Both the top-level entry (drone-camera) and the nested overlay:
        // gits: modify: entry (zephyr) got the tag frozen in.
        assert_eq!(content.matches("commit: v1.0.0").count(), 2);
        assert!(!content.contains("commit: main"));
        assert!(!content.contains("commit: v4.4.0"));
        // remove: list is untouched (still a plain string, no commit: line to freeze).
        assert!(content.contains("mcuboot"));
    }

    // -----------------------------------------------------------------
    // load_extends_owned_entries tests
    // -----------------------------------------------------------------

    #[test]
    fn test_load_extends_owned_entries_non_extends_returns_none() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let config_path = create_test_sdk_config(&workspace_path);

        let result = load_extends_owned_entries(&config_path).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_load_extends_owned_entries_extends_with_overlay() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let config_path = workspace_path.join(SDK_CONFIG_FILE);
        fs::write(
            &config_path,
            "extends: base-sdk\ngits:\n  - name: drone-camera\n    url: https://example.com/camera.git\n    commit: main\noverlay:\n  gits:\n    modify:\n      - name: zephyr\n        commit: v4.5.0\n",
        )
        .expect("Failed to write sdk.yml");

        let (base_target, _raw_primary, owned) = load_extends_owned_entries(&config_path)
            .unwrap()
            .expect("should detect extends");
        assert_eq!(base_target, "base-sdk");
        // Owned via sdk.yml's own new gits: entry.
        assert!(owned.gits.contains("drone-camera"));
        // Owned via sdk.yml's overlay: key's modify:.
        assert!(owned.gits.contains("zephyr"));
    }

    #[test]
    fn test_load_extends_owned_entries_extends_without_overlay_key() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let config_path = workspace_path.join(SDK_CONFIG_FILE);
        fs::write(&config_path, "gits: []\nextends: base-sdk\n").expect("Failed to write sdk.yml");
        // No overlay: key present -- should still succeed, with empty owned entries.

        let (base_target, _raw_primary, owned) = load_extends_owned_entries(&config_path)
            .unwrap()
            .expect("should detect extends");
        assert_eq!(base_target, "base-sdk");
        assert!(owned.gits.is_empty());
    }
}
