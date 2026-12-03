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

use crate::cli::DocsCommand;
use crate::install_cmd::{
    ensure_docs_dependencies, install_git_python_deps, is_container_environment,
};
use crate::makefile::generate_makefile_content;
use crate::update_cmd::{update_mirror_repos, update_workspace_repos_with_result};
use crate::version::spawn_version_check;
use dsdk_cli::config::SdkConfigCore;
use dsdk_cli::download::{copy_yaml_files_to_workspace, process_copy_files};
use dsdk_cli::manifest_index::{
    discover_targets, resolve_manifest_path, ManifestSelection, PROJECT_CONFIG_FILE,
};
use dsdk_cli::workspace::{
    create_workspace_marker, download_config_from_url, expand_env_vars,
    expand_manifest_vars_in_config, get_all_sources_from_config, get_home_dir, is_git_source,
    is_url, load_config_with_extends, load_config_with_user_overrides, require_workspace_config,
    resolve_mirror, resolve_target_config_from_git, CreateWorkspaceMarkerParams, OS_DEPS_FILE,
    OVERLAYS_DIR, PYTHON_DEPS_FILE, SDK_CONFIG_FILE, WORKSPACE_MARKER_FILE,
};
use dsdk_cli::{
    config, doc_manager, git_operations, messages, overlay, toolchain_manager, vscode_tasks_manager,
};
use regex::Regex;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Handle documentation commands
pub(crate) fn handle_docs_command(docs_command: &DocsCommand) {
    let (workspace_path, config_path) = match require_workspace_config() {
        Ok(paths) => paths,
        Err(e) => {
            messages::error(&e);
            return;
        }
    };

    // For docs commands, we only need core config (git repos, mirror) - not os-dependencies
    let sdk_config = match load_config_with_extends(&config_path) {
        Ok(config) => config,
        Err(e) => {
            messages::error(&format!("Error loading config: {}", e));
            return;
        }
    };

    if let Err(e) =
        dsdk_cli::workspace::sync_python_version_file(&workspace_path, sdk_config.python_version())
    {
        messages::error(&e.to_string());
        return;
    }

    // Ensure documentation dependencies are available before any docs operations
    if let Err(e) = ensure_docs_dependencies(
        &workspace_path,
        sdk_config.direnv(),
        sdk_config.python_version(),
    ) {
        messages::error(&format!(
            "Error setting up documentation dependencies: {}",
            e
        ));
        messages::error("You can try manually running: cim install pip");
        return;
    }

    // Load user config (optional - will gracefully handle missing config)
    let user_config = config::UserConfig::load().ok().flatten();

    let mut doc_manager = doc_manager::DocManager::new(workspace_path);
    if let Some(direnv_cfg) = sdk_config.direnv() {
        doc_manager = doc_manager.with_venv_dir_name(direnv_cfg.venv_path_or_default().to_string());
    }

    match docs_command {
        DocsCommand::Create {
            force,
            theme,
            symlink,
            verbose,
            cert_validation: _cert_validation,
        } => {
            messages::status("Creating unified documentation...");

            // Discover documentation sources
            let doc_sources =
                match doc_manager.discover_doc_sources(&sdk_config, user_config.as_ref(), *verbose)
                {
                    Ok(sources) => sources,
                    Err(e) => {
                        messages::error(&format!("Error discovering documentation sources: {}", e));
                        return;
                    }
                };

            if doc_sources.is_empty() {
                messages::status("No documentation sources found in any repositories.");
                messages::status("Make sure repositories have a 'docs' folder with 'index.rst'");
                return;
            }

            messages::status(&format!(
                "Found {} documentation source(s)",
                doc_sources.len()
            ));

            // Create unified documentation (cert_validation is stored for future use if needed)
            match doc_manager.create_unified_docs(&doc_sources, theme, *force, *symlink) {
                Ok(_) => messages::success("Unified documentation created successfully!"),
                Err(e) => messages::error(&format!("Error creating unified documentation: {}", e)),
            }
        }
        DocsCommand::Build { format } => match doc_manager.build_docs(format) {
            Ok(_) => messages::success("Documentation built successfully!"),
            Err(e) => {
                messages::error(&format!("Error building documentation: {}", e));
                messages::info("Hint: If sphinx-build is not found, make sure you have:");
                messages::info("  1. Installed Python packages: cim install pip");
                messages::info("  2. Activated your Python virtual environment (if using one)");
                messages::info(
                    "  3. Or installed Sphinx globally: pip3 install sphinx sphinx-rtd-theme",
                );
            }
        },
        DocsCommand::Serve { port, host } => {
            // In container environments, use 0.0.0.0 to accept external connections
            // unless user explicitly specified a different host
            let effective_host = if is_container_environment() && host == "localhost" {
                "0.0.0.0"
            } else {
                host
            };

            messages::status(&format!(
                "Serving documentation on {}:{}",
                effective_host, port
            ));
            if is_container_environment() && effective_host == "0.0.0.0" {
                messages::status(
                    "Container detected: Server accessible from host via port forwarding",
                );
                messages::status(&format!(
                    "Run: docker run -p {}:{} ... to forward port",
                    port, port
                ));
            }
            match doc_manager.serve_docs(effective_host, *port) {
                Ok(_) => {}
                Err(e) => messages::error(&format!("Error serving documentation: {}", e)),
            }
        }
    }
}

/// Add a new git repository entry to the config file
pub(crate) fn handle_add_command(name: &str, url: &str, commit: &str) {
    let (_workspace_path, config_path) = match require_workspace_config() {
        Ok(paths) => paths,
        Err(e) => {
            messages::error(&e);
            return;
        }
    };

    // First load the config to check for duplicates
    let sdk_config = match config::load_config(&config_path) {
        Ok(cfg) => cfg,
        Err(e) => {
            messages::error(&format!(
                "Failed to load config file {}: {}",
                config_path.display(),
                e
            ));
            return;
        }
    };

    // Check for duplicate by name
    if sdk_config.gits().iter().any(|g| g.name == name) {
        messages::info(&format!(
            "Repository '{}' already exists in config file.",
            name
        ));
        return;
    }

    // Read the original file content to preserve structure
    let original_content = match std::fs::read_to_string(&config_path) {
        Ok(content) => content,
        Err(e) => {
            messages::error(&format!(
                "Failed to read config file {}: {}",
                config_path.display(),
                e
            ));
            return;
        }
    };

    // Create the new git entry YAML
    let new_git_yaml = format!(
        "\n  - name: {}\n    url: {}\n    commit: {}",
        name, url, commit
    );

    // Insert the new entry into the gits section
    let updated_content = match dsdk_cli::workspace::insert_yaml_section_entry(
        &original_content,
        "gits",
        &new_git_yaml,
    ) {
        Ok(content) => content,
        Err(e) => {
            messages::error(&e);
            return;
        }
    };

    // Write back to file
    match std::fs::write(&config_path, updated_content) {
        Ok(_) => messages::success(&format!(
            "Added '{}' to config file {}.",
            name,
            config_path.display()
        )),
        Err(e) => messages::error(&format!(
            "Failed to write config file {}: {}",
            config_path.display(),
            e
        )),
    }
}

/// Execute a command in each git repository workspace
pub(crate) fn handle_foreach_command(
    command: &str,
    match_pattern: Option<&str>,
    include_group: Option<&str>,
    exclude_group: Option<&str>,
) {
    let (workspace_path, config_path) = match require_workspace_config() {
        Ok(paths) => paths,
        Err(e) => {
            messages::error(&e);
            return;
        }
    };
    messages::status(&format!(
        "Executing command in workspace: {}",
        workspace_path.display()
    ));

    let sdk_config = match load_config_with_user_overrides(&config_path, false) {
        Ok(config) => config,
        Err(e) => {
            messages::error(&format!("Error loading config: {}", e));
            messages::error(
                "Make sure you run 'update' command first to initialize the workspace.",
            );
            return;
        }
    };

    // Compile regex pattern if provided
    let match_regex = if let Some(pattern) = match_pattern {
        match compile_match_regex(pattern) {
            Ok(regex) => {
                messages::status(&format!("Filtering repositories with pattern: {}", pattern));
                Some(regex)
            }
            Err(e) => {
                messages::error(&e);
                return;
            }
        }
    } else {
        None
    };

    let include_groups = include_group.map(parse_group_list).unwrap_or_default();
    let exclude_groups = exclude_group.map(parse_group_list).unwrap_or_default();

    // Create filtered config based on match pattern and group selection
    let filtered_config =
        create_filtered_sdk_config(&sdk_config, &match_regex, &include_groups, &exclude_groups);

    messages::status(&format!(
        "Executing '{}' in each repository workspace...\n",
        command
    ));

    for git_cfg in &filtered_config.gits {
        messages::status(&format!("=== {} ===", git_cfg.name));
        let repo_path = workspace_path.join(&git_cfg.name);

        if !repo_path.exists() {
            messages::info(&format!(
                "Repository {} does not exist in workspace",
                git_cfg.name
            ));
            continue;
        }

        match Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(&repo_path)
            .status()
        {
            Ok(status) if status.success() => {
                messages::success(&format!("Command succeeded in {}", git_cfg.name));
            }
            Ok(s) => {
                messages::error(&format!(
                    "Command failed in {} (exit code {})",
                    git_cfg.name, s
                ));
            }
            Err(e) => {
                messages::error(&format!("Error running command in {}: {}", git_cfg.name, e));
            }
        }
        messages::status(""); // Add blank line between repos for readability
    }
}

/// Resolve target name to configuration file path
pub(crate) fn resolve_target_config(
    target_name_or_url: &str,
    config_root: &Path,
) -> Result<PathBuf, anyhow::Error> {
    if is_url(target_name_or_url) {
        // Handle URL target - download the config file
        let config_url = if target_name_or_url.ends_with(SDK_CONFIG_FILE) {
            target_name_or_url.to_string()
        } else if target_name_or_url.ends_with('/') {
            format!("{}{}", target_name_or_url, SDK_CONFIG_FILE)
        } else {
            format!("{}/{}", target_name_or_url, SDK_CONFIG_FILE)
        };

        download_config_from_url(&config_url)
            .map_err(|e| anyhow::anyhow!("Failed to download config from URL: {}", e))
    } else {
        // Handle local target name
        let target_dir = config_root.join("targets").join(target_name_or_url);
        let main_config = target_dir.join(SDK_CONFIG_FILE);

        if !main_config.exists() {
            return Err(anyhow::anyhow!(
                "Target '{}' not found. Expected config at: {}",
                target_name_or_url,
                main_config.display()
            ));
        }

        Ok(main_config)
    }
}

/// List the target names a source repository exposes (see
/// [`discover_targets`]).
pub(crate) fn list_available_targets(config_root: &Path) -> Result<Vec<String>, anyhow::Error> {
    Ok(discover_targets(config_root)?
        .into_iter()
        .map(|target| target.name)
        .collect())
}

/// Result of resolving a target from one or more manifest sources.
pub(crate) struct ResolvedTarget {
    /// Path to the resolved sdk.yml
    pub config_path: PathBuf,
    /// Manifest path relative to the source repository
    pub manifest_path: PathBuf,
    /// The source URL or path that matched
    pub source_path: String,
    /// Whether the source was a remote git repo (or local with version checkout)
    pub is_git_source: bool,
    /// Index of the matched source (0 = default)
    pub source_index: usize,
}

/// Returns "default" for index 0, "alternate" for any other index.
pub(crate) fn source_label(index: usize) -> &'static str {
    if index == 0 {
        "default"
    } else {
        "alternate"
    }
}

/// Return `source` as an absolute path when it names an existing local
/// directory, otherwise unchanged (URLs, `file://`, ...).
///
/// Git sources are recorded in the `.workspace` marker and re-cloned later
/// (e.g. by `cim release`) from inside the workspace, so a relative path like
/// `../manifest.git` must not be stored as-is.
fn absolute_local_source(source: &str) -> String {
    let p = Path::new(source);
    if p.is_dir() {
        if let Ok(abs) = p.canonicalize() {
            return abs.to_string_lossy().to_string();
        }
    }
    source.to_string()
}

/// Search multiple manifest sources for a target, returning the first match.
///
/// Iterates through `sources` in order, attempting URL-based git resolution,
/// local git resolution (when `version` is set), or direct local path resolution.
/// Returns the first successful match.
///
/// # Arguments
///
/// * `target` - Target name to find
/// * `version` - Optional version (branch/tag) to checkout
/// * `sources` - Ordered list of source URLs or paths to search
/// * `persistent_dir` - Optional directory for extracted files. If None, uses tempfile with mem::forget
pub(crate) fn resolve_target_from_sources(
    target: &str,
    version: Option<&str>,
    sources: &[String],
    selection: ManifestSelection<'_>,
    persistent_dir: Option<&Path>,
) -> Result<ResolvedTarget, String> {
    let multi_source = sources.len() > 1;

    for (i, source_path) in sources.iter().enumerate() {
        if is_git_source(source_path) {
            match resolve_target_config_from_git(
                source_path,
                target,
                version,
                selection,
                persistent_dir,
            ) {
                Ok(manifest) => {
                    return Ok(ResolvedTarget {
                        config_path: manifest.config_path,
                        manifest_path: manifest.manifest_path,
                        source_path: absolute_local_source(source_path),
                        is_git_source: true,
                        source_index: i,
                    });
                }
                Err(e) => {
                    if !multi_source {
                        return Err(e.to_string());
                    }
                    messages::verbose(&format!(
                        "  Target '{}' not found in source: {}",
                        target, source_path
                    ));
                }
            }
        } else {
            let source_root = PathBuf::from(source_path);

            if let Some(v) = version {
                if source_root.join(".git").exists() {
                    match resolve_target_config_from_git(
                        source_path,
                        target,
                        Some(v),
                        selection,
                        persistent_dir,
                    ) {
                        Ok(manifest) => {
                            return Ok(ResolvedTarget {
                                config_path: manifest.config_path,
                                manifest_path: manifest.manifest_path,
                                source_path: absolute_local_source(source_path),
                                is_git_source: true,
                                source_index: i,
                            });
                        }
                        Err(e) => {
                            if !multi_source {
                                return Err(e.to_string());
                            }
                            messages::verbose(&format!("  Skipping {}: {}", source_path, e));
                        }
                    }
                } else {
                    if !multi_source {
                        return Err(format!(
                            "Version specified but source is not a git repository: {}",
                            source_path
                        ));
                    }
                    messages::verbose(&format!(
                        "  Skipping {} (version specified but source is not a git repo)",
                        source_path
                    ));
                }
            } else {
                match resolve_manifest_path(&source_root, target, selection) {
                    Ok(path) => {
                        return Ok(ResolvedTarget {
                            config_path: source_root.join(&path),
                            manifest_path: path,
                            source_path: source_path.clone(),
                            is_git_source: false,
                            source_index: i,
                        });
                    }
                    Err(e) => {
                        if !multi_source {
                            let custom_manifest = match selection {
                                ManifestSelection::Explicit(_) => true,
                                ManifestSelection::Discover => {
                                    source_root.join(PROJECT_CONFIG_FILE).exists()
                                }
                                ManifestSelection::TargetsLayout => false,
                            };
                            if custom_manifest {
                                return Err(e.to_string());
                            }
                            let mut msg =
                                format!("Target '{}' not found in source {}", target, source_path);
                            if let Ok(targets) = list_available_targets(&source_root) {
                                msg.push_str("\nAvailable targets:");
                                for t in targets {
                                    msg.push_str(&format!("\n  - {}", t));
                                }
                            }
                            return Err(msg);
                        }
                    }
                }
            }
        }
    }

    // No source had the target
    let mut msg = format!(
        "Target '{}' not found in any configured manifest source.",
        target
    );
    msg.push_str("\nSearched sources:");
    for (i, src) in sources.iter().enumerate() {
        msg.push_str(&format!("\n  - {} ({})", src, source_label(i)));
    }
    msg.push_str("\n  Use 'cim list-targets' to see all available targets");
    Err(msg)
}

/// Rewrite copy_files entries' local (non-URL, non-absolute) `source` paths
/// to be absolute, resolved against `base_dir` (the directory containing
/// the sdk.yml that declared them).
///
/// The primary target's own entries never need this: `process_copy_files`
/// already resolves them against the primary's directory. But entries
/// contributed by an `extends:` ancestor (or its own `overlay:` key) must
/// resolve against THAT ancestor's own manifest directory instead --
/// otherwise, for example, a base target's `source: extra.mk` would
/// incorrectly be looked up inside the derived target's directory and
/// silently fail to be found.
pub(crate) fn resolve_local_copy_file_sources(
    copy_files: &mut [config::CopyFileConfig],
    base_dir: &Path,
) {
    for entry in copy_files.iter_mut() {
        if !is_url(&entry.source) && !Path::new(&entry.source).is_absolute() {
            entry.source = base_dir.join(&entry.source).to_string_lossy().to_string();
        }
    }
}

/// Find `os-dependencies.yml`/`python-dependencies.yml` sitting next to a
/// single level's own sdk.yml (at `config_path`), returning `TargetFilePair`
/// entries for whichever of the two exist, named the same way sdk.yml is:
/// bare for the primary target, `<target>-<file>` for an ancestor. These
/// files are not overlay-able -- each level's own file (if any) is simply
/// copied in as-is; `cim install os-deps`/`cim install pip` process every
/// discovered file independently (see `workspace::discover_dependency_files`).
fn discover_sibling_dep_files(
    config_path: &Path,
    target: &str,
    is_primary: bool,
) -> Vec<TargetFilePair> {
    let dir = config_path.parent().unwrap_or_else(|| Path::new("."));
    let mut pairs = Vec::new();
    for base_filename in [OS_DEPS_FILE, PYTHON_DEPS_FILE] {
        let source_path = dir.join(base_filename);
        if source_path.exists() {
            let dest_name = if is_primary {
                base_filename.to_string()
            } else {
                format!("{}-{}", target, base_filename)
            };
            pairs.push(TargetFilePair {
                dest_name,
                dest_subdir: ancestor_dest_subdir(is_primary),
                source_path,
            });
        }
    }
    pairs
}

/// `Some(workspace::OVERLAYS_DIR)` for an extends: ancestor's file, `None`
/// for the primary target's own (bare-named, workspace-root) file.
fn ancestor_dest_subdir(is_primary: bool) -> Option<&'static str> {
    if is_primary {
        None
    } else {
        Some(OVERLAYS_DIR)
    }
}

/// One target's sdk.yml that must be copied into the workspace, along with
/// the destination filename/subfolder it should get there. The primary
/// (originally-requested) target always keeps the bare `sdk.yml` name at
/// the workspace root; every ancestor in an `extends:` chain gets a
/// `<target>-sdk.yml` name instead, placed under the
/// `.cim/target-overlays/` subfolder (`workspace::OVERLAYS_DIR`).
#[derive(Debug)]
pub(crate) struct TargetFilePair {
    pub(crate) dest_name: String,
    pub(crate) dest_subdir: Option<&'static str>,
    pub(crate) source_path: PathBuf,
}

/// Result of resolving a target's `extends:` chain against its manifest
/// source(s): the fully merged, in-memory config (used for this init run's
/// immediate actions), and the list of original files to copy into the
/// workspace verbatim (nothing is ever flattened/serialized to disk).
#[derive(Debug)]
pub(crate) struct ExtendsResolution {
    pub(crate) merged: config::SdkConfig,
    pub(crate) files_to_copy: Vec<TargetFilePair>,
}

/// Maximum `extends:` chain depth, as a belt-and-braces safety net alongside
/// cycle detection.
const MAX_EXTENDS_DEPTH: usize = 20;

/// Resolve a target's sdk.yml (and, if it declares `extends:`, its whole
/// base chain) against its manifest source(s).
///
/// `config_path` must already point at a fetched/resolved sdk.yml for
/// `target` (as produced by `resolve_target_config`/`resolve_target_from_sources`).
/// `sources` is the list of manifest sources to search for ancestor targets
/// that don't specify an explicit `extends.source` override.
pub(crate) fn resolve_extends_chain_from_source(
    config_path: &Path,
    target: &str,
    sources: &[String],
) -> Result<ExtendsResolution, String> {
    resolve_extends_chain_from_source_inner(
        config_path,
        target,
        sources,
        &mut std::collections::HashSet::new(),
        0,
    )
}

fn resolve_extends_chain_from_source_inner(
    config_path: &Path,
    target: &str,
    sources: &[String],
    visited: &mut std::collections::HashSet<String>,
    depth: usize,
) -> Result<ExtendsResolution, String> {
    if depth > MAX_EXTENDS_DEPTH {
        return Err(format!(
            "extends: chain exceeds the maximum depth of {} (possible misconfiguration \
             or unintended cycle involving target '{}')",
            MAX_EXTENDS_DEPTH, target
        ));
    }

    let mut derived = config::load_config(config_path)
        .map_err(|e| format!("Failed to load config for target '{}': {}", target, e))?;

    let is_primary = depth == 0;
    let sdk_dest_name = if is_primary {
        SDK_CONFIG_FILE.to_string()
    } else {
        format!("{}-{}", target, SDK_CONFIG_FILE)
    };

    // Ancestor-contributed copy_files entries with a local (non-URL,
    // non-absolute) source path must resolve against THAT ancestor's own
    // manifest directory, not the primary target's directory -- otherwise
    // e.g. a base target's `source: extra.mk` would be looked up (and fail
    // to be found) inside the derived target's own directory instead. The
    // primary's own entries need no rewriting: process_copy_files already
    // resolves them against the primary's directory.
    if !is_primary {
        if let Some(copy_files) = &mut derived.copy_files {
            let ancestor_dir = config_path.parent().unwrap_or_else(|| Path::new("."));
            // The rewritten paths are later tested with `is_absolute()` by
            // process_copy_files; a relative `--source .` would otherwise
            // leave them relative and re-rooted under the primary target.
            let ancestor_dir =
                std::path::absolute(ancestor_dir).unwrap_or_else(|_| ancestor_dir.to_path_buf());
            resolve_local_copy_file_sources(copy_files, &ancestor_dir);
        }
    }

    let Some(extends) = derived.extends.clone() else {
        let mut files_to_copy = vec![TargetFilePair {
            dest_name: sdk_dest_name,
            dest_subdir: ancestor_dest_subdir(is_primary),
            source_path: config_path.to_path_buf(),
        }];
        files_to_copy.extend(discover_sibling_dep_files(config_path, target, is_primary));
        return Ok(ExtendsResolution {
            merged: derived,
            files_to_copy,
        });
    };

    if !visited.insert(target.to_string()) {
        return Err(format!(
            "extends: cycle detected involving target '{}' (already visited: {})",
            target,
            visited.iter().cloned().collect::<Vec<_>>().join(", ")
        ));
    }

    let base_sources: Vec<String> = match &extends.source {
        Some(src) => vec![src.clone()],
        None => sources.to_vec(),
    };

    let resolved_base = resolve_target_from_sources(
        &extends.target,
        extends.version.as_deref(),
        &base_sources,
        ManifestSelection::Discover,
        None,
    )
    .map_err(|e| {
        format!(
            "extends: failed to resolve base target '{}' (declared by '{}'): {}",
            extends.target, target, e
        )
    })?;

    let base_resolution = resolve_extends_chain_from_source_inner(
        &resolved_base.config_path,
        &extends.target,
        &base_sources,
        visited,
        depth + 1,
    )?;

    let mut overlay_config = derived.overlay.clone().unwrap_or_default();

    // Same rewriting as above, but for copy_files entries modified by this
    // level's own `overlay:` key (only relevant when this level isn't the
    // primary target). New entries never go through `overlay:`'s add: --
    // they live directly in that ancestor's own sdk.yml, already handled
    // by the `derived.copy_files` rewrite above.
    if !is_primary {
        if let Some(copy_files_overlay) = &mut overlay_config.copy_files {
            let ancestor_dir = config_path.parent().unwrap_or_else(|| Path::new("."));
            for patch in &mut copy_files_overlay.modify {
                if let Some(source) = &patch.source {
                    if !is_url(source) && !Path::new(source).is_absolute() {
                        patch.source =
                            Some(ancestor_dir.join(source).to_string_lossy().to_string());
                    }
                }
            }
        }
    }

    let mut files_to_copy = vec![TargetFilePair {
        dest_name: sdk_dest_name,
        dest_subdir: ancestor_dest_subdir(is_primary),
        source_path: config_path.to_path_buf(),
    }];
    files_to_copy.extend(discover_sibling_dep_files(config_path, target, is_primary));
    files_to_copy.extend(base_resolution.files_to_copy);

    let merged = overlay::apply_overlay(base_resolution.merged, derived, &overlay_config)
        .map_err(|e| format!("Failed to apply overlay for target '{}': {}", target, e))?;

    Ok(ExtendsResolution {
        merged,
        files_to_copy,
    })
}

/// Helper function to install OS dependencies during init if they exist
/// This function is called by init --full to install OS packages before other components
pub(crate) fn install_os_deps_if_available(
    workspace_path: &Path,
    skip_prompt: bool,
    no_sudo: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Processes every os-dependencies.yml-family file in the workspace: the
    // primary target's own file, plus one per extends: ancestor.
    if !crate::install_cmd::install_os_deps_from_workspace(workspace_path, skip_prompt, no_sudo) {
        messages::status(
            "No os-dependencies.yml found in workspace, skipping OS dependencies installation",
        );
    }

    Ok(())
}

/// Helper function to install toolchains during init if they exist
/// This function is called by init --install to set up toolchains before running make install-all
pub(crate) fn install_toolchains_if_available(
    workspace_path: &Path,
    config_path: &Path,
    mirror_path: &Path,
    symlink: bool,
    _verbose: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Load the SDK config with user overrides to check for toolchains
    let full_config = match load_config_with_user_overrides(config_path, false) {
        Ok(config) => config,
        Err(e) => {
            messages::info(&format!(
                "Skipping toolchain installation: Failed to load config: {}",
                e
            ));
            return Ok(()); // Non-fatal, continue with next steps
        }
    };

    // Check if toolchains are defined
    if full_config.toolchains.is_none() || full_config.toolchains.as_ref().unwrap().is_empty() {
        messages::status("No toolchains configured in sdk.yml, skipping toolchain installation");
        return Ok(());
    }

    messages::status("");
    messages::status("Installing toolchains...");

    // Create toolchain manager and install toolchains
    let toolchain_manager = toolchain_manager::ToolchainManager::new(
        workspace_path.to_path_buf(),
        mirror_path.to_path_buf(),
    );

    match toolchain_manager.install_toolchains(
        full_config.toolchains.as_ref(),
        false,   // force = false
        symlink, // symlink = from parameter
        None,    // cert_validation = None
    ) {
        Ok(_) => {
            messages::success("Toolchains installed successfully");
            Ok(())
        }
        Err(e) => {
            messages::error(&format!("Warning: Toolchain installation failed: {}", e));
            messages::info("Continuing with remaining installation steps...");
            Ok(()) // Non-fatal, continue with next steps
        }
    }
}

/// Helper function to install Python packages during init if they exist
/// This function is called by init --install to set up Python packages before running make install-all
pub(crate) fn install_pip_packages_if_available(
    workspace_path: &Path,
    config_path: &Path,
    mirror_path: &Path,
    symlink: bool,
    pattern_regex: &Option<Regex>,
    include_groups: &[String],
    exclude_groups: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    // Load the SDK config to validate the manifest parses.
    let sdk_config = match load_config_with_user_overrides(config_path, false) {
        Ok(config) => config,
        Err(e) => {
            messages::info(&format!(
                "Skipping pip installation: Failed to load config: {}",
                e
            ));
            return Ok(()); // Non-fatal, continue with next steps
        }
    };

    // Install per-repo Python deps declared in sdk.yml gits: entries into
    // isolated venvs at .cim/<git>/.venv. This is independent of
    // python-dependencies.yml, so it runs even when that file is absent.
    // Only consider gits that survived the same match/group filtering used
    // to decide which repos actually got cloned -- otherwise this reaches
    // into checkouts that were deliberately excluded and don't exist.
    let group_filtered_gits = filter_git_configs_by_group(
        &sdk_config.gits,
        include_groups,
        exclude_groups,
        sdk_config.build_folder.as_deref(),
    );
    let filtered_gits = filter_git_configs(&group_filtered_gits, pattern_regex);
    for git in &filtered_gits {
        if let Some(reqs) = &git.python_deps {
            messages::status("");
            install_git_python_deps(
                workspace_path,
                &git.name,
                reqs,
                false,
                sdk_config.python_version(),
                None,
            )?;
        }
    }

    // Install Python packages from every python-dependencies.yml-family
    // file in the workspace: the primary target's own file, plus one per
    // extends: ancestor. Each file's own default profile is used.
    messages::status("");
    match crate::install_cmd::install_pip_from_workspace(
        workspace_path,
        &crate::install_cmd::PipInstallOptions {
            force: false,
            symlink,
            profile_override: None, // use each file's own default
            mirror_path,
            direnv_cfg: sdk_config.direnv(),
            python_version: sdk_config.python_version(),
            cert_validation: None, // not exposed via `cim init` yet
        },
    ) {
        Ok(true) => {
            messages::success("Python packages installation completed");
        }
        Ok(false) => {
            messages::status(
                "No python-dependencies.yml found in workspace, skipping pip installation",
            );
        }
        Err(e) => return Err(e),
    }

    Ok(())
}

/// Configuration for the init command
pub(crate) struct InitConfig<'a> {
    pub(crate) target: String,
    pub(crate) source: Option<String>,
    pub(crate) manifest_path: Option<PathBuf>,
    pub(crate) version: Option<String>,
    pub(crate) workspace: Option<PathBuf>,
    pub(crate) no_mirror: bool,
    pub(crate) mirror: Option<PathBuf>,
    pub(crate) force: bool,
    pub(crate) match_pattern: Option<&'a str>,
    pub(crate) include_group: Option<&'a str>,
    pub(crate) exclude_group: Option<&'a str>,
    pub(crate) verbose: bool,
    pub(crate) install: bool,
    pub(crate) full: bool,
    pub(crate) no_sudo: bool,
    pub(crate) symlink: bool,
    pub(crate) yes: bool,
    pub(crate) _cert_validation: Option<&'a str>,
}

/// Write .envrc and trust the workspace with direnv.
///
/// In symlink mode, `.venv` points to a shared mirror environment and the
/// generated file resolves that target. Unpinned work retains the historical
/// behavior of creating a host-Python venv. A pinned workspace never creates
/// one implicitly; it directs the user back to CIM's verified backend.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn render_direnv_content(
    venv: &str,
    symlink: bool,
    python_version: Option<&str>,
) -> Result<String, Box<dyn std::error::Error>> {
    let venv_assignment = format!("_cim_venv={}\n", shell_quote(venv));
    if let Some(version) = python_version {
        let (major, minor, patch) = dsdk_cli::config::parse_python_version_pin(version)?;
        let expected = match patch {
            Some(patch) => format!("({}, {}, {})", major, minor, patch),
            None => format!("({}, {})", major, minor),
        };
        let match_expression = match patch {
            Some(_) => "actual == expected",
            None => "actual[:2] == expected",
        };
        let activate = format!(
            "if \"$_cim_venv/bin/python3\" -c 'import sys; actual=(sys.version_info.major, sys.version_info.minor, sys.version_info.micro); expected={expected}; raise SystemExit(0 if sys.version_info.releaselevel == \"final\" and {match_expression} else 1)' >/dev/null 2>&1 ; then\n      . \"$_cim_venv/bin/activate\"\n    else\n      echo \"CIM: $_cim_venv does not use required Python {version}; run cim install pip --force\" >&2\n    fi"
        );
        if symlink {
            Ok(format!(
                "{venv_assignment}if [ -L \"$_cim_venv\" ] ; then\n  _venv_target=\"$(readlink \"$_cim_venv\")\"\n  case \"$_venv_target\" in\n    /*) ;;\n    *) _venv_target=\"$(cd \"$(dirname \"$_cim_venv\")\" && pwd)/$_venv_target\" ;;\n  esac\n  if [ ! -d \"$_venv_target\" ] ; then\n    echo 'CIM: Python {version} environment is missing; run cim install pip --symlink' >&2\n  else\n    {activate}\n  fi\nelif [ ! -d \"$_cim_venv\" ] ; then\n  echo 'CIM: Python {version} environment is missing; run cim install pip' >&2\nelse\n  {activate}\nfi\n"
            ))
        } else {
            Ok(format!(
                "{venv_assignment}if [ ! -d \"$_cim_venv\" ] ; then\n  echo 'CIM: Python {version} environment is missing; run cim install pip' >&2\nelse\n  {activate}\nfi\n"
            ))
        }
    } else if symlink {
        Ok(format!(
            "{venv_assignment}if [ -L \"$_cim_venv\" ] ; then\n  _venv_target=\"$(readlink \"$_cim_venv\")\"\n  case \"$_venv_target\" in\n    /*) ;;\n    *) _venv_target=\"$(cd \"$(dirname \"$_cim_venv\")\" && pwd)/$_venv_target\" ;;\n  esac\n  if [ ! -d \"$_venv_target\" ] ; then\n    python3 -m venv \"$_venv_target\"\n  fi\nelif [ ! -d \"$_cim_venv\" ] ; then\n  python3 -m venv \"$_cim_venv\"\nfi\n. \"$_cim_venv/bin/activate\"\n"
        ))
    } else {
        Ok(format!(
            "{venv_assignment}if [ ! -d \"$_cim_venv\" ] ; then\n  python3 -m venv \"$_cim_venv\"\nfi\n. \"$_cim_venv/bin/activate\"\n"
        ))
    }
}

fn render_legacy_direnv_content(venv: &str, symlink: bool) -> String {
    if symlink {
        format!(
            "if [ -L \"{venv}\" ] ; then\n  _venv_target=\"$(readlink \"{venv}\")\"\n  case \"$_venv_target\" in\n    /*) ;;\n    *) _venv_target=\"$(cd \"$(dirname \"{venv}\")\" && pwd)/$_venv_target\" ;;\n  esac\n  if [ ! -d \"$_venv_target\" ] ; then\n    python3 -m venv \"$_venv_target\"\n  fi\nelif [ ! -d \"{venv}\" ] ; then\n  python3 -m venv {venv}\nfi\n. {venv}/bin/activate\n"
        )
    } else {
        format!(
            "if [ ! -d \"{venv}\" ] ; then\n  python3 -m venv {venv}\nfi\n. {venv}/bin/activate\n"
        )
    }
}

pub(crate) fn workspace_direnv_file_is_refreshable(
    workspace_path: &Path,
    venv: &str,
) -> Result<bool, Box<dyn std::error::Error>> {
    match dsdk_cli::workspace::workspace_marker_direnv_ownership(workspace_path)? {
        Some(managed) => Ok(managed),
        None => {
            let current = std::fs::read_to_string(workspace_path.join(".envrc"))?;
            Ok(current == render_legacy_direnv_content(venv, false)
                || current == render_legacy_direnv_content(venv, true))
        }
    }
}

pub(crate) fn setup_direnv(
    workspace_path: &std::path::Path,
    direnv_cfg: &dsdk_cli::config::DirenvConfig,
    symlink: bool,
    python_version: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let envrc_content =
        render_direnv_content(direnv_cfg.venv_path_or_default(), symlink, python_version)?;
    let envrc_path = workspace_path.join(".envrc");
    let marker_path = workspace_path.join(dsdk_cli::workspace::WORKSPACE_MARKER_FILE);
    if envrc_path.exists() && !marker_path.exists() {
        return Err(format!(
            "{} already exists and is not marked as CIM-managed",
            envrc_path.display()
        )
        .into());
    }
    if envrc_path.exists()
        && marker_path.exists()
        && !workspace_direnv_file_is_refreshable(workspace_path, direnv_cfg.venv_path_or_default())?
    {
        return Err(format!(
            "{} is user-managed and will not be overwritten",
            envrc_path.display()
        )
        .into());
    }

    let previous_envrc = envrc_path
        .exists()
        .then(|| std::fs::read_to_string(&envrc_path))
        .transpose()?;
    std::fs::write(&envrc_path, &envrc_content)?;
    if marker_path.exists() {
        if let Err(e) = dsdk_cli::workspace::mark_direnv_file_managed(workspace_path) {
            let rollback_result = match previous_envrc {
                Some(content) => std::fs::write(&envrc_path, content).map_err(|rollback| {
                    format!("Failed to restore {}: {rollback}", envrc_path.display())
                }),
                None => std::fs::remove_file(&envrc_path).map_err(|rollback| {
                    format!("Failed to remove {}: {rollback}", envrc_path.display())
                }),
            };
            if let Err(rollback) = rollback_result {
                return Err(format!("{e}; {rollback}").into());
            }
            return Err(e);
        }
    }

    // Trust the workspace with direnv (best-effort; direnv may not be installed yet).
    let _ = std::process::Command::new("direnv")
        .arg("allow")
        .arg(".")
        .current_dir(workspace_path)
        .status();

    messages::status("");
    messages::success("direnv: wrote .envrc");
    messages::status("   To activate direnv automatically, add to your ~/.bashrc (or ~/.zshrc):");
    messages::status("    eval \"$(direnv hook bash)\"   # replace 'bash' with zsh/fish as needed");

    Ok(())
}

/// Resolve the workspace directory `cim init` (and `cim bootstrap`, which needs to know
/// this path before/after delegating to init) will use for `target`.
///
/// Resolution order: `workspace_override` (`--workspace`/`-w`) > user config
/// `default_workspace` > `{workspace_prefix}{target}` under the home directory. The
/// result has environment variables expanded and, if it doesn't yet exist, is made
/// absolute (relative to the current directory) without touching the filesystem.
pub(crate) fn resolve_workspace_path(
    workspace_override: Option<PathBuf>,
    target: &str,
    user_config: Option<&config::UserConfig>,
) -> PathBuf {
    let workspace_path = workspace_override.unwrap_or_else(|| {
        if let Some(uc) = user_config {
            if let Some(ref dw) = uc.workspace.default_workspace {
                return dw.clone();
            }
        }
        // Get workspace prefix from user config, default to "dsdk-"
        let prefix = user_config
            .and_then(|uc| uc.workspace.workspace_prefix.clone())
            .unwrap_or_else(|| "dsdk-".to_string());
        // Use {prefix}{target-name} as default workspace name
        let workspace_name = format!("{}{}", prefix, target);
        get_home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(workspace_name)
    });

    // Expand environment variables in workspace path (e.g., $HOME, ~/path)
    let workspace_path = PathBuf::from(expand_env_vars(&workspace_path.to_string_lossy()));

    // Canonicalize the workspace path if it exists, or make it absolute if it's relative.
    // Strip the Windows extended-length prefix \\?\ that canonicalize() adds on Windows,
    // since git does not accept that prefix in destination paths.
    if workspace_path.exists() {
        git_operations::strip_unc_prefix(workspace_path.canonicalize().unwrap_or(workspace_path))
    } else if workspace_path.is_relative() {
        env::current_dir()
            .ok()
            .map(|cwd| cwd.join(&workspace_path))
            .unwrap_or(workspace_path)
    } else {
        workspace_path
    }
}

/// Everything resolved about where a target's sdk.yml came from: the
/// on-disk path plus enough provenance to write the workspace marker and
/// resolve any URL-relative copy_files/YAML references later.
struct ResolvedTargetConfig {
    config_path: PathBuf,
    manifest_path: Option<PathBuf>,
    config_url: Option<String>,
    is_remote_git_source: bool,
    resolved_source_path: Option<String>,
}

/// Load the user config file, logging where it came from. Never fails init: a
/// missing or unreadable user config just means every setting falls back to
/// its built-in default.
fn load_user_config_for_init() -> Option<config::UserConfig> {
    match config::UserConfig::load() {
        Ok(Some(uc)) => {
            messages::verbose(&format!(
                "Loaded user config from {}",
                config::UserConfig::default_path().display()
            ));
            Some(uc)
        }
        Ok(None) => None,
        Err(e) => {
            messages::info(&format!("Warning: Failed to load user config: {}", e));
            None
        }
    }
}

/// Determine which manifest source(s) to search: an explicit `--source`
/// always wins and searches only that one; otherwise every source configured
/// in config.toml (default + alternates) is searched in order.
fn determine_manifest_sources(
    source_override: Option<&str>,
    target: &str,
    user_config: Option<&config::UserConfig>,
) -> Vec<String> {
    let sources: Vec<String> = match source_override {
        Some(src) => vec![src.to_string()],
        None => get_all_sources_from_config(user_config),
    };

    if sources.len() > 1 {
        messages::verbose(&format!(
            "Searching {} manifest sources for target '{}'",
            sources.len(),
            target
        ));
    }

    sources
}

/// Resolve `config.target` to an on-disk sdk.yml, either by treating it as a
/// direct URL or by searching `sources` in order. Prints the "Setting up for
/// target..." status line on success; prints the error and returns `Err(())`
/// on failure.
fn resolve_target_config_path(
    config: &InitConfig<'_>,
    sources: &[String],
    user_config: Option<&config::UserConfig>,
) -> Result<ResolvedTargetConfig, ()> {
    if is_url(&config.target) {
        if config.manifest_path.is_some() {
            messages::error(
                "--manifest-path cannot be used when --target is a URL to an sdk.yml; pass the repository with --source",
            );
            return Err(());
        }
        return match resolve_target_config(&config.target, &PathBuf::new()) {
            Ok(path) => Ok(ResolvedTargetConfig {
                config_path: path,
                manifest_path: None,
                config_url: Some(config.target.clone()),
                is_remote_git_source: false,
                resolved_source_path: None,
            }),
            Err(e) => {
                messages::error(&e.to_string());
                Err(())
            }
        };
    }

    match resolve_target_from_sources(
        &config.target,
        config.version.as_deref(),
        sources,
        ManifestSelection::from_override(config.manifest_path.as_deref()),
        None, // Use tempfile with mem::forget for init
    ) {
        Ok(resolved) => {
            let version_info = if let Some(v) = &config.version {
                format!(" ({})", v)
            } else if resolved.is_git_source {
                " (latest)".to_string()
            } else {
                String::new()
            };
            let label = if sources.len() > 1 {
                format!(" ({} source)", source_label(resolved.source_index))
            } else if config.source.is_none()
                && user_config
                    .and_then(|uc| uc.sources.default_source.as_ref())
                    .is_some()
            {
                " (user config default_source)".to_string()
            } else {
                String::new()
            };
            messages::status(&format!(
                "Setting up for target '{}'{} using source: {}{}",
                config.target, version_info, resolved.source_path, label
            ));
            Ok(ResolvedTargetConfig {
                config_path: resolved.config_path,
                manifest_path: Some(resolved.manifest_path),
                config_url: None,
                is_remote_git_source: resolved.is_git_source,
                resolved_source_path: Some(resolved.source_path),
            })
        }
        Err(e) => {
            messages::error(&e);
            Err(())
        }
    }
}

/// Load a target's sdk.yml (and its full `extends:` chain, if any), validate
/// cross-references, and apply user config overrides -- everything needed
/// before the merged config can actually be used.
fn load_and_prepare_sdk_config(
    config_path: &Path,
    target: &str,
    sources: &[String],
    user_config: Option<&config::UserConfig>,
    verbose: bool,
) -> Result<ExtendsResolution, ()> {
    messages::verbose(&format!(
        "Loading configuration from {}",
        config_path.display()
    ));

    // Load and validate config, resolving extends:/overlay: against the
    // manifest source(s) if the target declares extends:
    let mut extends_resolution =
        match resolve_extends_chain_from_source(config_path, target, sources) {
            Ok(resolution) => resolution,
            Err(e) => {
                messages::error(&format!("Failed to load config: {}", e));
                return Err(());
            }
        };

    // Validate that build_depends_on/git_depends_on/install depends_on all
    // resolve after merging the extends: chain (a no-op check when the
    // target doesn't use extends: at all).
    if let Err(e) = overlay::validate_dependencies(&extends_resolution.merged) {
        messages::error(&e);
        return Err(());
    }

    // Apply user config overrides if present
    if let Some(uc) = user_config {
        let override_count = uc.apply_to_sdk_config(&mut extends_resolution.merged, verbose);
        if override_count > 0 && verbose {
            messages::verbose(&format!(
                "Applied {} override(s) from user config",
                override_count
            ));
        }
    }

    Ok(extends_resolution)
}

/// Resolve the mirror directory and expand `${{ VAR }}`/env-var references in
/// the merged sdk_config in place (git URLs, then any other manifest fields).
/// Returns the resolved mirror path.
fn expand_sdk_config_vars(
    sdk_config: &mut config::SdkConfig,
    mirror_override: Option<&Path>,
) -> PathBuf {
    // Resolve the mirror directory: --mirror flag > user config > built-in default.
    let mirror_path = resolve_mirror(mirror_override);
    messages::verbose(&format!("Mirror: {}", mirror_path.display()));

    // Expand environment variables in git repository URLs
    for git in &mut sdk_config.gits {
        let expanded = expand_env_vars(&git.url);
        if expanded != git.url {
            messages::verbose(&format!("Expanded git URL: {} -> {}", git.url, expanded));
            git.url = expanded;
        }
    }

    // Expand manifest ${{ VAR }} variables in path/URL fields
    expand_manifest_vars_in_config(sdk_config);

    mirror_path
}

/// Ensure `workspace_path` exists and is ready to receive a fresh init:
/// remove it first if `force` is set (moving out of it first if the current
/// directory happens to be inside it), or fail if it's already an
/// initialized workspace.
fn prepare_workspace_directory(workspace_path: &Path, force: bool) -> Result<(), ()> {
    // Check if workspace already exists and handle force flag
    if workspace_path.exists() {
        if force {
            // Check if current working directory is inside the workspace being removed
            // If so, change to a safe directory first to avoid issues with git operations
            if let Ok(cwd) = env::current_dir() {
                // Canonicalize paths to handle symlinks and relative paths
                if let (Ok(canonical_cwd), Ok(canonical_workspace)) =
                    (cwd.canonicalize(), workspace_path.canonicalize())
                {
                    if canonical_cwd.starts_with(&canonical_workspace) {
                        // We're inside the workspace, change to parent directory
                        if let Some(parent) = canonical_workspace.parent() {
                            messages::verbose(&format!(
                                "Changing directory from {} to {} before removing workspace",
                                canonical_cwd.display(),
                                parent.display()
                            ));
                            if let Err(e) = env::set_current_dir(parent) {
                                messages::info(&format!(
                                    "Failed to change directory before removing workspace: {}",
                                    e
                                ));
                                messages::info(
                                    "This may cause git operations to fail. Consider running from outside the workspace.",
                                );
                            }
                        }
                    }
                }
            }

            if let Err(e) = fs::remove_dir_all(workspace_path) {
                messages::error(&format!(
                    "Error removing existing workspace directory: {}",
                    e
                ));
                return Err(());
            }
            messages::success("Removed existing workspace directory");
        } else {
            let marker_path = workspace_path.join(WORKSPACE_MARKER_FILE);
            if marker_path.exists() {
                messages::error(&format!(
                    "Workspace already initialized at {}",
                    workspace_path.display()
                ));
                messages::error("Use 'cim update' to update an existing workspace, or use --force to overwrite.");
                return Err(());
            }
        }
    }

    messages::status(&format!(
        "Initializing workspace at: {}",
        workspace_path.display()
    ));

    // Create workspace directory
    if let Err(e) = fs::create_dir_all(workspace_path) {
        messages::error(&format!("Error creating workspace directory: {}", e));
        return Err(());
    }

    Ok(())
}

/// Copy a target's own sdk.yml (and, for an `extends:` chain, every
/// ancestor's file under `.cim/target-overlays/`) plus any other referenced
/// YAML files into the freshly created workspace. Returns the workspace's own
/// copy of sdk.yml (`dest_config_path`).
fn populate_workspace_files(
    workspace_path: &Path,
    files_to_copy: &[TargetFilePair],
    config_path: &Path,
    config_url: Option<&str>,
) -> Result<PathBuf, ()> {
    // Copy config file(s) to workspace. For a plain (non-extends) target this
    // is just sdk.yml, byte-for-byte, exactly as before. For an extends:
    // target, every level of the chain is copied verbatim under its own
    // name: sdk.yml (and os/python deps files) for the primary target at
    // the workspace root, <target>-sdk.yml (and <target>-os/python-deps
    // files) for each ancestor under the .cim/target-overlays/ subfolder --
    // nothing is ever flattened.
    for file_pair in files_to_copy {
        let dest_dir = match file_pair.dest_subdir {
            Some(subdir) => {
                let dir = workspace_path.join(subdir);
                if let Err(e) = fs::create_dir_all(&dir) {
                    messages::error(&format!(
                        "Error creating {} directory: {}",
                        dir.display(),
                        e
                    ));
                    return Err(());
                }
                dir
            }
            None => workspace_path.to_path_buf(),
        };
        let dest_path = dest_dir.join(&file_pair.dest_name);
        if let Err(e) = fs::copy(&file_pair.source_path, &dest_path) {
            messages::error(&format!(
                "Error copying {} to workspace: {}",
                file_pair.dest_name, e
            ));
            return Err(());
        }
    }
    let dest_config_path = workspace_path.join(SDK_CONFIG_FILE);
    messages::verbose("Copied configuration to workspace as sdk.yml");

    // Copy other YAML files to workspace. Use the config_url if the config
    // was loaded from a URL.
    if let Err(e) = copy_yaml_files_to_workspace(workspace_path, config_path, config_url) {
        messages::info(&format!(
            "Failed to copy some YAML files to workspace: {}",
            e
        ));
    }

    Ok(dest_config_path)
}

/// Inputs needed to create a workspace's `.workspace` marker file, gathered
/// here purely to keep `create_marker_and_get_skip_mirror`'s own signature
/// from ballooning into a dozen positional parameters.
struct MarkerParams<'a> {
    workspace_path: &'a Path,
    config_path: &'a Path,
    manifest_path: Option<&'a Path>,
    mirror_path: &'a Path,
    target: &'a str,
    version: Option<&'a str>,
    is_remote_git_source: bool,
    resolved_source_path: Option<&'a str>,
    match_pattern: Option<&'a str>,
    include_group: Option<&'a str>,
    exclude_group: Option<&'a str>,
    no_mirror_flag: bool,
    user_config: Option<&'a config::UserConfig>,
}

/// Compute whether mirror operations should be skipped (`--no-mirror` or the
/// user config's `no_mirror`) and write the workspace's `.workspace` marker
/// file recording it. Returns the computed `skip_mirror` for later use.
fn create_marker_and_get_skip_mirror(params: MarkerParams<'_>) -> Result<bool, ()> {
    // Determine if we should skip mirror (command line flag OR user config setting)
    // This needs to be calculated before creating workspace marker
    let skip_mirror = params.no_mirror_flag
        || params
            .user_config
            .and_then(|uc| uc.workspace.no_mirror)
            .unwrap_or(false);

    // Create workspace marker file
    // Always use target name as original identifier for both URL-based and local targets
    if let Err(e) = create_workspace_marker(CreateWorkspaceMarkerParams {
        workspace_path: params.workspace_path,
        config_name: SDK_CONFIG_FILE,
        original_config_path: params.config_path,
        manifest_path: if params.is_remote_git_source {
            params.manifest_path
        } else {
            None
        },
        mirror_path: params.mirror_path,
        original_identifier: Some(params.target),
        target_version: params.version,
        skip_mirror,
        source_path: if params.is_remote_git_source {
            params.resolved_source_path
        } else {
            None
        },
        match_pattern: params.match_pattern,
        include_group: params.include_group,
        exclude_group: params.exclude_group,
    }) {
        messages::error(&format!("Error creating workspace marker: {}", e));
        return Err(());
    }

    Ok(skip_mirror)
}

/// Clone/update every configured repository into the mirror (unless skipped)
/// and then into the workspace. Returns whether anything failed.
fn sync_workspace_repos(
    filtered_config: &FilteredSdkConfig,
    workspace_path: &Path,
    mirror_path: &Path,
    no_mirror_flag: bool,
    skip_mirror: bool,
) -> bool {
    if skip_mirror {
        if no_mirror_flag {
            messages::info("Skipping mirror operations (--no-mirror enabled)");
        } else {
            messages::info("Skipping mirror operations (no_mirror = true in user config)");
        }
        update_workspace_repos_with_result(filtered_config, workspace_path, true, None)
    } else {
        messages::verbose(&format!("Mirror: {}", mirror_path.display()));

        // Update mirror repositories
        update_mirror_repos(filtered_config, mirror_path);

        // Update workspace repositories
        update_workspace_repos_with_result(filtered_config, workspace_path, true, Some(mirror_path))
    }
}

/// Process sdk.yml's `copy_files:` entries (downloads/local copies not tied
/// to a git repo) after the git repos above are in place. Returns whether
/// anything failed.
fn process_workspace_copy_files(
    sdk_config: &config::SdkConfig,
    workspace_path: &Path,
    config_path: &Path,
    mirror_path: &Path,
    is_remote_git_source: bool,
) -> bool {
    let Some(copy_files) = &sdk_config.copy_files else {
        return false;
    };
    if copy_files.is_empty() {
        return false;
    }

    messages::verbose(&format!(
        "Processing {} copy_files entries",
        copy_files.len()
    ));
    let config_source_dir = config_path.parent().unwrap_or(Path::new("."));
    if let Err(e) = process_copy_files(
        workspace_path,
        config_source_dir,
        copy_files,
        mirror_path,
        is_remote_git_source,
    ) {
        messages::info(&format!("Failed to process copy_files: {}", e));
        return true;
    }

    false
}

/// Generate the workspace's Makefile (and VS Code tasks.json) and, if
/// sdk.yml has any `install:` sections, run `make install-all` to complete
/// `--install`/`--full`'s original behavior.
fn generate_makefile_and_install_all(
    sdk_config: &config::SdkConfig,
    workspace_path: &Path,
    match_regex: &Option<Regex>,
    include_groups: &[String],
    exclude_groups: &[String],
    user_config: Option<&config::UserConfig>,
) {
    let makefile_path = workspace_path.join("Makefile");
    let makefile_sdk_config =
        filtered_sdk_config_for_makefile(sdk_config, match_regex, include_groups, exclude_groups);

    // Check if there are install sections before trying to run make install-all
    let has_install_sections = makefile_sdk_config.install.is_some()
        && makefile_sdk_config
            .install
            .as_ref()
            .map(|i| !i.is_empty())
            .unwrap_or(false);

    let dividers = !user_config
        .and_then(|uc| uc.build.no_dividers)
        .unwrap_or(false);
    let makefile_content =
        generate_makefile_content(&makefile_sdk_config, dividers, Some(workspace_path));
    match std::fs::write(&makefile_path, makefile_content) {
        Ok(_) => {
            messages::verbose(&format!(
                "Generated Makefile at {}",
                makefile_path.display()
            ));

            // Generate VS Code tasks.json
            if let Err(e) =
                vscode_tasks_manager::generate_tasks_json(workspace_path, &makefile_path)
            {
                messages::verbose(&format!("Could not generate VS Code tasks.json: {}", e));
            }

            // Only run make install-all if there are install sections in sdk.yml
            if has_install_sections {
                messages::status("");
                messages::status("Running install-all to complete SDK setup...");

                let make_status = std::process::Command::new("make")
                    .arg("install-all")
                    .current_dir(workspace_path)
                    .status();

                match make_status {
                    Ok(status) => {
                        if status.success() {
                            messages::status("");
                            messages::success("All SDK components installed successfully");
                        } else {
                            messages::status("");
                            messages::error("Warning: Some components failed to install");
                            messages::status(&format!(
                                "You can retry with: cd {} && make install-all",
                                workspace_path.display()
                            ));
                        }
                    }
                    Err(e) => {
                        messages::error(&format!("Warning: Failed to run make install-all: {}", e));
                        messages::status(&format!("Make sure 'make' is installed, or run manually: cd {} && make install-all", workspace_path.display()));
                    }
                }
            } else {
                messages::status("");
                messages::status("No install targets in sdk.yml, skipping install-all step");
                messages::success("Workspace setup completed");
            }
        }
        Err(e) => {
            messages::error(&format!("Warning: Failed to write Makefile: {}", e));
            messages::status("You can generate it later with 'cim makefile'");
        }
    }
}

/// Inputs needed to run the post-clone install steps (OS deps, toolchains,
/// pip packages, Makefile + install-all), gathered here purely to keep
/// `run_install_steps`'s own signature from ballooning into nine positional
/// parameters.
struct InstallStepsParams<'a> {
    config: &'a InitConfig<'a>,
    sdk_config: &'a config::SdkConfig,
    workspace_path: &'a Path,
    dest_config_path: &'a Path,
    mirror_path: &'a Path,
    match_regex: &'a Option<Regex>,
    include_groups: &'a [String],
    exclude_groups: &'a [String],
    user_config: Option<&'a config::UserConfig>,
}

/// Run every `--install`/`--full` step in order: OS deps (only for `--full`),
/// toolchains, pip packages, then Makefile generation + `make install-all`.
fn run_install_steps(params: InstallStepsParams<'_>) {
    messages::status("");
    if params.config.full {
        messages::status("Setting up SDK components with --full...");

        // Step 0: Install OS dependencies if --full is specified
        if let Err(e) = install_os_deps_if_available(
            params.workspace_path,
            params.config.yes,
            params.config.no_sudo,
        ) {
            messages::info(&format!(
                "Note: OS dependencies installation encountered an issue: {}",
                e
            ));
        }
    } else {
        messages::status("Setting up SDK components with --install...");
    }

    // Step 1: Install toolchains if available
    if let Err(e) = install_toolchains_if_available(
        params.workspace_path,
        params.dest_config_path,
        params.mirror_path,
        params.config.symlink,
        params.config.verbose,
    ) {
        messages::info(&format!(
            "Note: Toolchain installation encountered an issue: {}",
            e
        ));
    }

    // Step 2: Install Python packages if available
    if let Err(e) = install_pip_packages_if_available(
        params.workspace_path,
        params.dest_config_path,
        params.mirror_path,
        params.config.symlink,
        params.match_regex,
        params.include_groups,
        params.exclude_groups,
    ) {
        messages::error(&format!("Failed to install Python packages: {}", e));
        messages::error("Workspace creation failed");
        std::process::exit(1);
    }

    // Step 3: Generate Makefile and run install-all (original --install behavior)
    generate_makefile_and_install_all(
        params.sdk_config,
        params.workspace_path,
        params.match_regex,
        params.include_groups,
        params.exclude_groups,
        params.user_config,
    );
}

/// Write `.envrc` and trust the workspace with direnv, if sdk.yml's
/// `direnv:` section opts in. In symlink mode, install may create a `.venv`
/// symlink, and `.envrc` should respect that canonical target path.
fn setup_direnv_if_used(sdk_config: &config::SdkConfig, workspace_path: &Path, symlink: bool) {
    if let Some(direnv_cfg) = sdk_config.direnv() {
        if direnv_cfg.used {
            if let Err(e) = setup_direnv(
                workspace_path,
                direnv_cfg,
                symlink,
                sdk_config.python_version(),
            ) {
                messages::info(&format!("Note: direnv setup encountered an issue: {}", e));
            }
        }
    }
}

/// Initialize a new workspace
pub(crate) fn handle_init_command(config: InitConfig) -> bool {
    // Start background version check so it runs concurrently with the rest of init
    let version_check = spawn_version_check();

    // Set verbose mode for this command
    messages::set_verbose(config.verbose);

    let user_config = load_user_config_for_init();
    let sources = determine_manifest_sources(
        config.source.as_deref(),
        &config.target,
        user_config.as_ref(),
    );

    let Ok(resolved) = resolve_target_config_path(&config, &sources, user_config.as_ref()) else {
        return false;
    };

    let Ok(extends_resolution) = load_and_prepare_sdk_config(
        &resolved.config_path,
        &config.target,
        &sources,
        user_config.as_ref(),
        config.verbose,
    ) else {
        return false;
    };
    let mut sdk_config = extends_resolution.merged;

    let mirror_path = expand_sdk_config_vars(&mut sdk_config, config.mirror.as_deref());

    // Compile regex pattern if provided
    let match_regex = if let Some(pattern) = config.match_pattern {
        match compile_match_regex(pattern) {
            Ok(regex) => {
                messages::verbose(&format!("Filtering repositories with pattern: {}", pattern));
                Some(regex)
            }
            Err(e) => {
                messages::error(&e);
                return false;
            }
        }
    } else {
        None
    };

    // Parse group include/exclude selections, if provided
    let include_groups = config
        .include_group
        .map(parse_group_list)
        .unwrap_or_default();
    let exclude_groups = config
        .exclude_group
        .map(parse_group_list)
        .unwrap_or_default();

    // Determine workspace path (default: $HOME/{prefix}{target-name} or user config)
    let workspace_path = resolve_workspace_path(
        config.workspace.clone(),
        &config.target,
        user_config.as_ref(),
    );

    if prepare_workspace_directory(&workspace_path, config.force).is_err() {
        return false;
    }

    let Ok(dest_config_path) = populate_workspace_files(
        &workspace_path,
        &extends_resolution.files_to_copy,
        &resolved.config_path,
        resolved.config_url.as_deref(),
    ) else {
        return false;
    };

    let Ok(skip_mirror) = create_marker_and_get_skip_mirror(MarkerParams {
        workspace_path: &workspace_path,
        config_path: &resolved.config_path,
        manifest_path: resolved.manifest_path.as_deref(),
        mirror_path: &mirror_path,
        target: &config.target,
        version: config.version.as_deref(),
        is_remote_git_source: resolved.is_remote_git_source,
        resolved_source_path: resolved.resolved_source_path.as_deref(),
        match_pattern: config.match_pattern,
        include_group: config.include_group,
        exclude_group: config.exclude_group,
        no_mirror_flag: config.no_mirror,
        user_config: user_config.as_ref(),
    }) else {
        return false;
    };

    // Create filtered config based on match pattern
    let filtered_config =
        create_filtered_sdk_config(&sdk_config, &match_regex, &include_groups, &exclude_groups);

    // Show workspace status (similar to update command)
    messages::verbose(&format!("Workspace: {}", workspace_path.display()));

    // Now proceed with mirror and workspace setup
    let any_failed = sync_workspace_repos(
        &filtered_config,
        &workspace_path,
        &mirror_path,
        config.no_mirror,
        skip_mirror,
    );

    // Process copy_files after git repositories are cloned
    let copy_files_failed = process_workspace_copy_files(
        &sdk_config,
        &workspace_path,
        &resolved.config_path,
        &mirror_path,
        resolved.is_remote_git_source,
    );

    if any_failed || copy_files_failed {
        messages::error("Workspace initialization completed with errors!");
        if any_failed {
            messages::info("Some repositories failed to clone or checkout.");
        }
        if copy_files_failed {
            messages::info("Some files failed to copy or download.");
        }
        std::process::exit(1);
    }

    if let Err(e) =
        dsdk_cli::workspace::sync_python_version_file(&workspace_path, sdk_config.python_version())
    {
        messages::error(&e.to_string());
        return false;
    }

    messages::success(&format!(
        "Workspace initialized successfully at: {}",
        workspace_path.display()
    ));
    messages::verbose(&format!("Config: {}", dest_config_path.display()));
    messages::verbose(&format!(
        "To use the workspace: cd {}",
        workspace_path.display()
    ));

    // Silently copy workspace path to clipboard for convenience
    if let Ok(mut clipboard) = arboard::Clipboard::new() {
        let _ = clipboard.set_text(workspace_path.display().to_string());
    }

    // Run installation steps if --install or --full flag was provided
    // (--full implies --install)
    if config.install || config.full {
        run_install_steps(InstallStepsParams {
            config: &config,
            sdk_config: &sdk_config,
            workspace_path: &workspace_path,
            dest_config_path: &dest_config_path,
            mirror_path: &mirror_path,
            match_regex: &match_regex,
            include_groups: &include_groups,
            exclude_groups: &exclude_groups,
            user_config: user_config.as_ref(),
        });
    }

    setup_direnv_if_used(&sdk_config, &workspace_path, config.symlink);

    // Print any available update notice after the main work is done
    crate::version::print_update_notice(version_check);
    true
}

/// Temporary struct to hold filtered git configurations for operations
pub(crate) struct FilteredSdkConfig {
    pub(crate) gits: Vec<config::GitConfig>,
    pub(crate) makefile_include: Option<config::MakefileInclude>,
    pub(crate) build_folder: Option<String>,
    pub(crate) envsetup: Option<config::SdkTarget>,
    pub(crate) test: Option<config::SdkTarget>,
}

impl config::SdkConfigCore for FilteredSdkConfig {
    fn gits(&self) -> &Vec<config::GitConfig> {
        &self.gits
    }

    fn install(&self) -> &Option<Vec<config::InstallConfig>> {
        &None
    }

    fn makefile_include(&self) -> Option<&config::MakefileInclude> {
        self.makefile_include.as_ref()
    }

    fn build_folder(&self) -> &Option<String> {
        &self.build_folder
    }

    fn envsetup(&self) -> &Option<config::SdkTarget> {
        &self.envsetup
    }

    fn test(&self) -> &Option<config::SdkTarget> {
        &self.test
    }

    fn clean(&self) -> &Option<config::SdkTarget> {
        &None
    }

    fn build(&self) -> &Option<config::SdkTarget> {
        &None
    }

    fn flash(&self) -> &Option<config::SdkTarget> {
        &None
    }

    fn help(&self) -> &Option<config::SdkTarget> {
        &None
    }

    fn variables(&self) -> &Option<std::collections::HashMap<String, String>> {
        &None
    }

    fn phases(&self) -> Vec<String> {
        config::default_phases()
    }

    fn phase_target(&self, phase: &str) -> Option<&config::SdkTarget> {
        match phase {
            "envsetup" => self.envsetup.as_ref(),
            "test" => self.test.as_ref(),
            _ => None,
        }
    }

    fn direnv(&self) -> Option<&config::DirenvConfig> {
        None
    }
}

/// Compile a match pattern string into a regex.
/// Supports comma-separated values which are converted to regex alternation.
/// For example, "lwip,adi" becomes "(lwip|adi)".
pub(crate) fn compile_match_regex(pattern: &str) -> Result<Regex, String> {
    // Split on commas, trim whitespace, filter empties
    let parts: Vec<&str> = pattern
        .split(',')
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();

    let combined = if parts.len() == 1 {
        parts[0].to_string()
    } else {
        format!("({})", parts.join("|"))
    };

    Regex::new(&combined).map_err(|e| format!("Invalid regex pattern '{}': {}", combined, e))
}

/// Filter git configurations based on regex pattern
pub(crate) fn filter_git_configs(
    gits: &[config::GitConfig],
    pattern_regex: &Option<Regex>,
) -> Vec<config::GitConfig> {
    match pattern_regex {
        Some(regex) => {
            let filtered: Vec<_> = gits
                .iter()
                .filter(|git_cfg| regex.is_match(&git_cfg.name))
                .cloned()
                .collect();

            if filtered.len() != gits.len() {
                messages::status(&format!(
                    "Filtered {} repositories out of {} total:",
                    filtered.len(),
                    gits.len()
                ));
                for git_cfg in &filtered {
                    messages::status(&format!("  - {}", git_cfg.name));
                }
            }

            filtered
        }
        None => gits.to_vec(),
    }
}

/// Name of the implicit group a repository belongs to when it has no
/// explicit `group:` entries set in sdk.yml.
pub(crate) const DEFAULT_GROUP: &str = "default";

/// Name of the git whose checkout is the folder holding the per-git
/// `<name>.mk` fragments: the first workspace-relative component of
/// `build_folder` (default `build`). `None` if the folder is outside the
/// workspace.
pub(crate) fn build_fragment_git(build_folder: Option<&str>) -> Option<String> {
    let mut vars = std::collections::HashMap::new();
    vars.insert("WORKSPACE".to_string(), ".".to_string());
    let expanded =
        dsdk_cli::workspace::expand_manifest_vars(build_folder.unwrap_or("build"), &vars);
    let path = Path::new(&expanded);
    if path.is_absolute() {
        return None;
    }
    path.components().find_map(|c| match c {
        std::path::Component::Normal(n) => n.to_str().map(String::from),
        _ => None,
    })
}

/// Split a comma-separated `--include-group`/`--exclude-group` value into a
/// trimmed, non-empty list of group names.
pub(crate) fn parse_group_list(pattern: &str) -> Vec<String> {
    pattern
        .split(',')
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .map(|p| p.to_string())
        .collect()
}

/// Filter git configurations by group membership.
///
/// A repository with no `group:` set implicitly belongs to the "default"
/// group. When `include` is non-empty, only repositories whose group set
/// intersects `include` are kept. Repositories whose group set intersects
/// `exclude` are then dropped. Both lists empty is a no-op.
///
/// The git that provides the `<build_folder>/<name>.mk` fragments (see
/// `build_fragment_git`) is exempt: without it the workspace has no
/// `<git>-<phase>` targets at all, whichever groups were selected.
pub(crate) fn filter_git_configs_by_group(
    gits: &[config::GitConfig],
    include: &[String],
    exclude: &[String],
    build_folder: Option<&str>,
) -> Vec<config::GitConfig> {
    if include.is_empty() && exclude.is_empty() {
        return gits.to_vec();
    }

    let fragment_git = build_fragment_git(build_folder);

    fn groups_of(git_cfg: &config::GitConfig) -> Vec<&str> {
        match &git_cfg.group {
            Some(groups) if !groups.is_empty() => groups.iter().map(|g| g.as_str()).collect(),
            _ => vec![DEFAULT_GROUP],
        }
    }

    let filtered: Vec<_> = gits
        .iter()
        .filter(|git_cfg| {
            let groups = groups_of(git_cfg);
            let included =
                include.is_empty() || groups.iter().any(|g| include.iter().any(|i| i == g));
            let excluded = groups.iter().any(|g| exclude.iter().any(|e| e == g));
            if fragment_git.as_deref() == Some(git_cfg.name.as_str()) {
                if !included || excluded {
                    messages::info(&format!(
                        "Keeping '{}' despite group selection: it provides the build fragments",
                        git_cfg.name
                    ));
                }
                return true;
            }
            included && !excluded
        })
        .cloned()
        .collect();

    if filtered.len() != gits.len() {
        messages::status(&format!(
            "Filtered {} repositories out of {} total by group:",
            filtered.len(),
            gits.len()
        ));
        for git_cfg in &filtered {
            messages::status(&format!("  - {}", git_cfg.name));
        }
    }

    filtered
}

/// Prune install steps whose `depends_on_gits` references a git that isn't
/// in `available_gits` (all-of semantics: any missing name prunes the
/// step), then cascade that removal through `depends_on` chains: any
/// surviving install step that depends on a pruned one is pruned too,
/// repeated to a fixed point so multi-level chains (C -> B -> A) are fully
/// resolved. Steps with `depends_on_gits: None` always survive the first
/// pass. Used to keep `install-all` (and its per-target Makefile rules)
/// consistent with whichever gits survived group/pattern filtering and
/// overlay resolution, regardless of which mechanism removed them.
pub(crate) fn filter_install_configs_by_gits(
    installs: &[config::InstallConfig],
    available_gits: &std::collections::HashSet<&str>,
) -> Vec<config::InstallConfig> {
    let mut survivors: Vec<config::InstallConfig> = installs
        .iter()
        .filter(|install| match &install.depends_on_gits {
            Some(gits) => gits.iter().all(|g| available_gits.contains(g.as_str())),
            None => true,
        })
        .cloned()
        .collect();

    loop {
        let surviving_names: std::collections::HashSet<String> =
            survivors.iter().map(|i| i.name.clone()).collect();
        let before = survivors.len();
        survivors.retain(|install| match &install.depends_on {
            Some(deps) => deps.iter().all(|d| surviving_names.contains(d)),
            None => true,
        });
        if survivors.len() == before {
            break;
        }
    }

    if survivors.len() != installs.len() {
        let survivor_names: std::collections::HashSet<&str> =
            survivors.iter().map(|i| i.name.as_str()).collect();
        messages::status(&format!(
            "Pruned {} install step(s) out of {} total (missing git dependency or cascade):",
            installs.len() - survivors.len(),
            installs.len()
        ));
        for install in installs {
            if !survivor_names.contains(install.name.as_str()) {
                messages::status(&format!("  - {}", install.name));
            }
        }
    }

    survivors
}

/// Create a filtered SDK config for operations
pub(crate) fn create_filtered_sdk_config<T: config::SdkConfigCore>(
    sdk_config: &T,
    pattern_regex: &Option<Regex>,
    include_groups: &[String],
    exclude_groups: &[String],
) -> FilteredSdkConfig {
    let group_filtered_gits = filter_git_configs_by_group(
        sdk_config.gits(),
        include_groups,
        exclude_groups,
        sdk_config.build_folder().as_deref(),
    );
    let filtered_gits = filter_git_configs(&group_filtered_gits, pattern_regex);
    FilteredSdkConfig {
        gits: filtered_gits,
        makefile_include: sdk_config.makefile_include().cloned(),
        build_folder: sdk_config.build_folder().clone(),
        envsetup: sdk_config.envsetup().clone(),
        test: sdk_config.test().clone(),
    }
}

/// Drop `install-<name>` entries from a phase target's `depends_on` list
/// when `<name>` is no longer a surviving install step. Unlike install-to-
/// install pruning, phase targets (`sdk-envsetup`, `sdk-build`, ...) are
/// never removed themselves -- only the dangling reference is stripped, so
/// `make sdk-envsetup` never fails with "No rule to make target".
fn strip_removed_install_refs_from_target(
    target: &mut Option<config::SdkTarget>,
    removed_install_refs: &std::collections::HashSet<String>,
) {
    if let Some(config::SdkTarget::CommandsWithDeps {
        depends_on: Some(deps),
        ..
    }) = target
    {
        deps.retain(|d| !removed_install_refs.contains(d));
    }
}

/// Filter a full `SdkConfig`'s `gits` list by match pattern/group selection while
/// keeping every other section (install, build, clean, flash, variables, direnv,
/// ...) intact. Unlike `create_filtered_sdk_config`/`FilteredSdkConfig` (which only
/// carries enough fields to drive git cloning), this is safe to pass into
/// `generate_makefile_content` without silently dropping Makefile sections.
///
/// Also prunes `install:` steps whose `os:` doesn't match the host or whose
/// `depends_on_gits` names a git that didn't survive filtering (cascading
/// through `depends_on` chains, see
/// `filter_install_configs_by_gits`), and strips any now-dangling
/// `install-<name>` reference left behind in `envsetup`/`build`/`test`/
/// `clean`/`flash`/`help`'s `depends_on` or in a git's `build_depends_on` --
/// those targets are never removed themselves, so a dangling reference
/// there would otherwise break `make` with "No rule to make target".
pub(crate) fn filtered_sdk_config_for_makefile(
    sdk_config: &config::SdkConfig,
    pattern_regex: &Option<Regex>,
    include_groups: &[String],
    exclude_groups: &[String],
) -> config::SdkConfig {
    let mut filtered = sdk_config.clone();
    let group_filtered_gits = filter_git_configs_by_group(
        &sdk_config.gits,
        include_groups,
        exclude_groups,
        sdk_config.build_folder.as_deref(),
    );
    filtered.gits = filter_git_configs(&group_filtered_gits, pattern_regex);

    let git_names: std::collections::HashSet<&str> =
        filtered.gits.iter().map(|g| g.name.as_str()).collect();
    let installs_before = sdk_config.install.clone().unwrap_or_default();
    let host_info = dsdk_cli::host::detect_host_info();
    filtered.install = filtered.install.map(|installs| {
        let host_installs: Vec<config::InstallConfig> =
            dsdk_cli::host::applicable_entries(&installs, &host_info, "install step", |i| &i.name)
                .into_iter()
                .cloned()
                .collect();
        filter_install_configs_by_gits(&host_installs, &git_names)
    });

    let surviving_install_refs: std::collections::HashSet<String> = filtered
        .install
        .as_ref()
        .map(|installs| {
            installs
                .iter()
                .map(|i| format!("install-{}", i.name))
                .collect()
        })
        .unwrap_or_default();
    let removed_install_refs: std::collections::HashSet<String> = installs_before
        .iter()
        .map(|i| format!("install-{}", i.name))
        .filter(|r| !surviving_install_refs.contains(r))
        .collect();

    if !removed_install_refs.is_empty() {
        strip_removed_install_refs_from_target(&mut filtered.envsetup, &removed_install_refs);
        strip_removed_install_refs_from_target(&mut filtered.build, &removed_install_refs);
        strip_removed_install_refs_from_target(&mut filtered.test, &removed_install_refs);
        strip_removed_install_refs_from_target(&mut filtered.clean, &removed_install_refs);
        strip_removed_install_refs_from_target(&mut filtered.flash, &removed_install_refs);
        strip_removed_install_refs_from_target(&mut filtered.help, &removed_install_refs);
        for git in &mut filtered.gits {
            if let Some(deps) = &mut git.build_depends_on {
                deps.retain(|d| !removed_install_refs.contains(d));
            }
        }
    }

    filtered
}

/// List available targets from either a local directory or git repository
pub(crate) fn list_targets_from_source(source_path: &str) -> Result<Vec<String>, anyhow::Error> {
    if is_git_source(source_path) {
        // For git sources (URLs, file://, bare repos), create a temporary
        // shallow clone to list targets
        list_targets_from_git_repo(source_path)
    } else {
        // Local directory approach
        let path = PathBuf::from(source_path);
        list_available_targets(&path)
    }
}

/// List available targets from a remote git repository using temporary clone
pub(crate) fn list_targets_from_git_repo(git_url: &str) -> Result<Vec<String>, anyhow::Error> {
    // Create a temporary directory for shallow clone
    let temp_dir = tempfile::tempdir()
        .map_err(|e| anyhow::anyhow!("Failed to create temp directory: {}", e))?;

    let temp_path = temp_dir.path();

    // Perform shallow clone of just the main branch
    let clone_result = git_operations::clone_repo_shallow(git_url, temp_path, 1)?;

    if !clone_result.is_success() {
        return Err(anyhow::anyhow!("Git clone failed: {}", clone_result.stderr));
    }

    // Reuse the shared target discovery
    list_available_targets(temp_path)
}

/// List available versions for a specific target from git repository
pub(crate) fn list_target_versions(
    source_path: &str,
    target_name: &str,
) -> Result<Vec<String>, anyhow::Error> {
    if is_git_source(source_path) {
        // Use git ls-remote to list branches and tags (works for remote
        // URLs, file:// URLs and bare repository paths alike)
        let refs = git_operations::ls_remote(source_path, true, true)?;

        let mut versions = Vec::new();
        let target_prefix = format!("{}-", target_name);

        for (_, ref_name) in refs {
            // Extract branch/tag name from refs/heads/ or refs/tags/
            let name = if let Some(branch_name) = ref_name.strip_prefix("refs/heads/") {
                branch_name
            } else if let Some(tag_name) = ref_name.strip_prefix("refs/tags/") {
                tag_name
            } else {
                continue;
            };

            // Skip peeled annotated-tag entries ("<tag>^{}") so each tag is
            // listed once
            if name.ends_with("^{}") {
                continue;
            }

            // Filter for branches/tags starting with target prefix
            if name.starts_with(&target_prefix) {
                versions.push(name.to_string());
            }
        }

        versions.sort();
        Ok(versions)
    } else {
        // For local directories, check if it's a git repository and list tags and branches
        let source_path_buf = std::path::PathBuf::from(source_path);
        if source_path_buf.join(".git").exists() {
            let mut versions = Vec::new();
            let target_prefix = format!("{}-", target_name);

            // Get tags
            if let Ok(tags) = git_operations::list_local_tags(&source_path_buf) {
                for tag in tags {
                    // Filter for tags starting with target prefix
                    if tag.starts_with(&target_prefix) {
                        versions.push(tag);
                    }
                }
            }

            // Get branches
            if let Ok(branches) = git_operations::list_local_branches(&source_path_buf) {
                for branch in branches {
                    // Filter for branches starting with target prefix
                    if branch.starts_with(&target_prefix) {
                        versions.push(branch);
                    }
                }
            }

            versions.sort();
            Ok(versions)
        } else {
            // Not a git repository, return empty
            Ok(Vec::new())
        }
    }
}

/// Check if a commit reference is a branch (vs tag or commit hash)
pub(crate) fn is_branch_reference(repo_path: &Path, commit_ref: &str) -> bool {
    git_operations::is_branch_reference(repo_path, commit_ref)
}

/// Get the latest commit hash for a branch
pub(crate) fn get_latest_commit_for_branch(repo_path: &Path, branch_name: &str) -> Option<String> {
    git_operations::get_latest_commit_for_branch(repo_path, branch_name)
}

/// Get the latest commit hash for a branch, checking `preferred_remote` first.
pub(crate) fn get_latest_commit_for_branch_with_remote(
    repo_path: &Path,
    branch_name: &str,
    preferred_remote: Option<&str>,
) -> Option<String> {
    git_operations::get_latest_commit_for_branch_with_remote(
        repo_path,
        branch_name,
        preferred_remote,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use dsdk_cli::config::DirenvConfig;
    use dsdk_cli::git_operations;
    use std::fs;
    use tempfile::TempDir;

    // Test helper function to create a temporary workspace
    fn create_test_workspace() -> (TempDir, PathBuf) {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let workspace_path = temp_dir.path().to_path_buf();
        (temp_dir, workspace_path)
    }

    fn write_test_workspace_marker(workspace_path: &Path, direnv_file_managed: Option<bool>) {
        let ownership = direnv_file_managed
            .map(|managed| format!("direnv_file_managed: {managed}\n"))
            .unwrap_or_default();
        fs::write(
            workspace_path.join(".workspace"),
            format!(
                "workspace_version: '1'\n\
                 created_at: '0'\n\
                 config_file: sdk.yml\n\
                 target: test\n\
                 target_version: latest\n\
                 config_sha256: test\n\
                 mirror_path: /tmp/mirror\n\
                 cim_version: test\n\
                 cim_sha256: test\n\
                 cim_commit: test\n\
                 {ownership}"
            ),
        )
        .unwrap();
    }

    #[test]
    fn test_setup_direnv_non_symlink_content() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let direnv_cfg = DirenvConfig {
            used: true,
            venv_path: None,
        };

        setup_direnv(&workspace_path, &direnv_cfg, false, None).expect("Failed to write .envrc");

        let envrc =
            fs::read_to_string(workspace_path.join(".envrc")).expect("Failed to read .envrc");
        assert!(envrc.contains("_cim_venv='.venv'"));
        assert!(envrc.contains("if [ ! -d \"$_cim_venv\" ] ; then"));
        assert!(envrc.contains("python3 -m venv \"$_cim_venv\""));
        assert!(envrc.contains(". \"$_cim_venv/bin/activate\""));
        assert!(!envrc.contains("readlink"));
    }

    #[test]
    fn test_setup_direnv_symlink_content() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let direnv_cfg = DirenvConfig {
            used: true,
            venv_path: Some(".venv".to_string()),
        };

        setup_direnv(&workspace_path, &direnv_cfg, true, None).expect("Failed to write .envrc");

        let envrc =
            fs::read_to_string(workspace_path.join(".envrc")).expect("Failed to read .envrc");
        assert!(envrc.contains("if [ -L \"$_cim_venv\" ] ; then"));
        assert!(envrc.contains("readlink \"$_cim_venv\""));
        assert!(envrc.contains("python3 -m venv \"$_venv_target\""));
        assert!(envrc.contains(". \"$_cim_venv/bin/activate\""));
    }

    #[test]
    fn test_setup_direnv_pinned_python_never_creates_host_venv() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let direnv_cfg = DirenvConfig {
            used: true,
            venv_path: None,
        };

        setup_direnv(&workspace_path, &direnv_cfg, false, Some("3.13"))
            .expect("Failed to write .envrc");

        let envrc =
            fs::read_to_string(workspace_path.join(".envrc")).expect("Failed to read .envrc");
        assert!(envrc.contains("Python 3.13 environment is missing"));
        assert!(envrc.contains("run cim install pip"));
        assert!(envrc.contains("actual[:2] == expected"));
        assert!(envrc.contains("does not use required Python 3.13"));
        assert!(!envrc.contains("python3 -m venv"));
        #[cfg(unix)]
        assert!(
            std::process::Command::new("sh")
                .args(["-n", ".envrc"])
                .current_dir(&workspace_path)
                .status()
                .expect("sh should be available")
                .success(),
            "generated .envrc should be valid POSIX shell"
        );
    }

    #[test]
    fn test_setup_direnv_preserves_unowned_existing_file() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let direnv_cfg = DirenvConfig {
            used: true,
            venv_path: None,
        };
        let envrc_path = workspace_path.join(".envrc");
        fs::write(&envrc_path, "user configuration\n").unwrap();

        let err = setup_direnv(&workspace_path, &direnv_cfg, false, Some("3.13")).unwrap_err();

        assert!(err.to_string().contains("not marked as CIM-managed"));
        assert_eq!(
            fs::read_to_string(envrc_path).unwrap(),
            "user configuration\n"
        );
    }

    #[test]
    fn test_setup_direnv_migrates_exact_legacy_content() {
        for symlink in [false, true] {
            let (_temp_dir, workspace_path) = create_test_workspace();
            let direnv_cfg = DirenvConfig {
                used: true,
                venv_path: None,
            };
            write_test_workspace_marker(&workspace_path, None);
            let envrc_path = workspace_path.join(".envrc");
            fs::write(&envrc_path, render_legacy_direnv_content(".venv", symlink)).unwrap();

            setup_direnv(&workspace_path, &direnv_cfg, symlink, Some("3.13")).unwrap();

            let envrc = fs::read_to_string(envrc_path).unwrap();
            assert!(envrc.contains("Python 3.13 environment is missing"));
            assert!(!envrc.contains("python3 -m venv"));
            assert!(dsdk_cli::workspace::workspace_marker_manages_direnv(&workspace_path).unwrap());
        }
    }

    #[test]
    fn test_setup_direnv_preserves_edited_legacy_content() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let direnv_cfg = DirenvConfig {
            used: true,
            venv_path: None,
        };
        write_test_workspace_marker(&workspace_path, None);
        let envrc_path = workspace_path.join(".envrc");
        let mut envrc = render_legacy_direnv_content(".venv", false);
        envrc.push_str("export USER_SETTING=1\n");
        fs::write(&envrc_path, &envrc).unwrap();

        let err = setup_direnv(&workspace_path, &direnv_cfg, false, Some("3.13")).unwrap_err();

        assert!(err.to_string().contains("user-managed"));
        assert_eq!(fs::read_to_string(envrc_path).unwrap(), envrc);
        assert!(!dsdk_cli::workspace::workspace_marker_manages_direnv(&workspace_path).unwrap());
    }

    #[test]
    fn test_setup_direnv_honors_explicit_unmanaged_marker() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let direnv_cfg = DirenvConfig {
            used: true,
            venv_path: None,
        };
        write_test_workspace_marker(&workspace_path, Some(false));
        let envrc_path = workspace_path.join(".envrc");
        let envrc = render_legacy_direnv_content(".venv", false);
        fs::write(&envrc_path, &envrc).unwrap();

        let err = setup_direnv(&workspace_path, &direnv_cfg, false, Some("3.13")).unwrap_err();

        assert!(err.to_string().contains("user-managed"));
        assert_eq!(fs::read_to_string(envrc_path).unwrap(), envrc);
    }

    #[cfg(unix)]
    #[test]
    fn test_setup_direnv_restores_legacy_file_when_marker_write_fails() {
        use std::os::unix::fs::PermissionsExt;

        let (_temp_dir, workspace_path) = create_test_workspace();
        let direnv_cfg = DirenvConfig {
            used: true,
            venv_path: None,
        };
        write_test_workspace_marker(&workspace_path, None);
        let marker_path = workspace_path.join(".workspace");
        let envrc_path = workspace_path.join(".envrc");
        let legacy_envrc = render_legacy_direnv_content(".venv", false);
        fs::write(&envrc_path, &legacy_envrc).unwrap();
        fs::set_permissions(&marker_path, fs::Permissions::from_mode(0o444)).unwrap();

        let err = setup_direnv(&workspace_path, &direnv_cfg, false, Some("3.13")).unwrap_err();

        assert_eq!(fs::read_to_string(envrc_path).unwrap(), legacy_envrc);
        assert!(
            err.to_string().contains("Permission denied"),
            "unexpected error: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_setup_direnv_pinned_rejects_mismatched_venv() {
        use std::os::unix::fs::PermissionsExt;

        let (_temp_dir, workspace_path) = create_test_workspace();
        let bin_dir = workspace_path.join(".venv/bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let fake_python = bin_dir.join("python3");
        fs::write(&fake_python, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&fake_python, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(bin_dir.join("activate"), "export CIM_TEST_ACTIVATED=1\n").unwrap();
        let direnv_cfg = DirenvConfig {
            used: true,
            venv_path: None,
        };

        setup_direnv(&workspace_path, &direnv_cfg, false, Some("3.13"))
            .expect("Failed to write .envrc");
        let output = std::process::Command::new("sh")
            .args(["-c", ". ./.envrc; printf '%s' \"${CIM_TEST_ACTIVATED:-}\""])
            .current_dir(&workspace_path)
            .output()
            .unwrap();

        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("does not use required Python 3.13")
        );
    }

    // Test cases for the new list-targets command functionality
    #[test]
    fn test_list_targets_from_source_local() {
        let (_temp_dir, workspace_path) = create_test_workspace();

        // Create a mock targets directory structure
        let targets_dir = workspace_path.join("targets");
        fs::create_dir_all(&targets_dir).expect("Failed to create targets dir");

        // Create valid target directories with sdk.yml
        let target1_dir = targets_dir.join("target1");
        fs::create_dir_all(&target1_dir).expect("Failed to create target1 dir");
        fs::write(
            target1_dir.join(SDK_CONFIG_FILE),
            "mirror: /tmp/mirror\ngits: []",
        )
        .expect("Failed to write target1 config");

        let target2_dir = targets_dir.join("target2");
        fs::create_dir_all(&target2_dir).expect("Failed to create target2 dir");
        fs::write(
            target2_dir.join(SDK_CONFIG_FILE),
            "mirror: /tmp/mirror\ngits: []",
        )
        .expect("Failed to write target2 config");

        // Create invalid target directory without sdk.yml
        let invalid_dir = targets_dir.join("invalid");
        fs::create_dir_all(&invalid_dir).expect("Failed to create invalid dir");

        // Test listing targets
        let result = list_targets_from_source(&workspace_path.to_string_lossy());
        assert!(result.is_ok());

        let targets = result.unwrap();
        assert_eq!(targets.len(), 2);
        assert!(targets.contains(&"target1".to_string()));
        assert!(targets.contains(&"target2".to_string()));
        assert!(!targets.contains(&"invalid".to_string()));
    }

    #[test]
    fn test_list_targets_from_source_nonexistent_path() {
        let result = list_targets_from_source("/nonexistent/path");
        assert!(result.is_err());

        let error_msg = format!("{}", result.unwrap_err());
        assert!(
            error_msg.contains("Targets directory not found")
                || error_msg.contains("Failed to read targets directory")
                || error_msg.contains("No such file or directory")
        );
    }

    #[test]
    fn test_list_targets_from_source_empty_directory() {
        let (_temp_dir, workspace_path) = create_test_workspace();

        // Create empty targets directory
        let targets_dir = workspace_path.join("targets");
        fs::create_dir_all(&targets_dir).expect("Failed to create targets dir");

        let result = list_targets_from_source(&workspace_path.to_string_lossy());
        assert!(result.is_ok());

        let targets = result.unwrap();
        assert!(targets.is_empty());
    }

    #[test]
    fn test_resolve_target_config_from_git_invalid_target() {
        // This test will create a temporary git repo and test with invalid target
        let (_temp_dir, workspace_path) = create_test_workspace();

        // Create a mock git repository structure
        let git_repo_dir = workspace_path.join("fake-git-repo");
        fs::create_dir_all(&git_repo_dir).expect("Failed to create git repo dir");

        let targets_dir = git_repo_dir.join("targets");
        fs::create_dir_all(&targets_dir).expect("Failed to create targets dir");

        // Create one valid target
        let valid_target_dir = targets_dir.join("valid-target");
        fs::create_dir_all(&valid_target_dir).expect("Failed to create valid target dir");
        fs::write(
            valid_target_dir.join(SDK_CONFIG_FILE),
            "mirror: /tmp\ngits: []",
        )
        .expect("Failed to write valid config");

        // Test with invalid target name - this will fail because we're not using real git
        // but we can test the error handling
        let result = resolve_target_config_from_git(
            &git_repo_dir.to_string_lossy(),
            "nonexistent-target",
            None,
            ManifestSelection::Discover,
            None,
        );
        // This should fail since it's not a real git repo, but the error should be about clone
        assert!(result.is_err());
        let error_msg = format!("{:?}", result.unwrap_err());
        assert!(
            error_msg.contains("clone")
                || error_msg.contains("Clone")
                || error_msg.contains("Git clone failed")
                || error_msg.contains("Failed to clone"),
            "Expected clone-related error, got: {}",
            error_msg
        );
    }

    #[test]
    fn test_manifest_path_with_url_target_is_rejected() {
        let config = InitConfig {
            target: "https://example.com/org/repo/raw/main/sdk.yml".to_string(),
            source: None,
            manifest_path: Some(PathBuf::from("other/sdk.yml")),
            version: None,
            workspace: None,
            no_mirror: true,
            mirror: None,
            force: false,
            match_pattern: None,
            include_group: None,
            exclude_group: None,
            verbose: false,
            install: false,
            full: false,
            no_sudo: false,
            symlink: false,
            yes: true,
            _cert_validation: None,
        };
        assert!(resolve_target_config_path(&config, &[], None).is_err());
    }

    #[test]
    fn test_resolve_target_config_from_git_uses_project_manifest_and_override() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let repo_path = workspace_path.join("project-repo");
        fs::create_dir_all(&repo_path).unwrap();
        git_operations::init_repo(&repo_path, false).unwrap();
        git_operations::config(&repo_path, "user.email", "test@example.com").unwrap();
        git_operations::config(&repo_path, "user.name", "Test User").unwrap();

        for path in ["cim/sdk.yml", "custom/sdk.yml"] {
            let manifest_path = repo_path.join(path);
            fs::create_dir_all(manifest_path.parent().unwrap()).unwrap();
            fs::write(&manifest_path, format!("gits: []\n# source: {path}\n")).unwrap();
        }
        fs::write(
            repo_path.join(SDK_CONFIG_FILE),
            "gits: []\n# source: root\n",
        )
        .unwrap();
        fs::write(repo_path.join("cim/patch.txt"), "patch").unwrap();
        fs::write(
            repo_path.join(".cim.yml"),
            "targets:\n  project: cim/sdk.yml\n",
        )
        .unwrap();
        git_operations::add_files(&repo_path, &["."]).unwrap();
        git_operations::commit(&repo_path, "Add project manifests").unwrap();

        let source = repo_path.to_string_lossy().to_string();
        let pointed_manifest = resolve_target_config_from_git(
            &source,
            "project",
            None,
            ManifestSelection::Discover,
            None,
        )
        .unwrap();
        assert_eq!(pointed_manifest.manifest_path, PathBuf::from("cim/sdk.yml"));
        assert!(pointed_manifest.config_path.exists());
        assert_eq!(
            fs::read_to_string(
                pointed_manifest
                    .config_path
                    .parent()
                    .unwrap()
                    .join("patch.txt")
            )
            .unwrap(),
            "patch"
        );

        let overridden_manifest = resolve_target_config_from_git(
            &source,
            "project",
            None,
            ManifestSelection::Explicit(Path::new("custom/sdk.yml")),
            None,
        )
        .unwrap();
        assert_eq!(
            overridden_manifest.manifest_path,
            PathBuf::from("custom/sdk.yml")
        );
        let content = fs::read_to_string(overridden_manifest.config_path).unwrap();
        assert!(content.contains("# source: custom/sdk.yml"));

        let root_manifest = resolve_target_config_from_git(
            &source,
            "project",
            None,
            ManifestSelection::Explicit(Path::new(SDK_CONFIG_FILE)),
            None,
        )
        .unwrap();
        assert_eq!(root_manifest.manifest_path, PathBuf::from(SDK_CONFIG_FILE));
        assert!(!root_manifest
            .config_path
            .parent()
            .unwrap()
            .join(".git")
            .exists());
    }

    #[test]
    fn test_project_targets_map_listing_and_resolution() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let repo_path = workspace_path.join("project-repo");
        fs::create_dir_all(&repo_path).unwrap();
        git_operations::init_repo(&repo_path, false).unwrap();
        git_operations::config(&repo_path, "user.email", "test@example.com").unwrap();
        git_operations::config(&repo_path, "user.name", "Test User").unwrap();
        for path in ["boards/h7/sdk.yml", "tools/docs/sdk.yml"] {
            let manifest = repo_path.join(path);
            fs::create_dir_all(manifest.parent().unwrap()).unwrap();
            fs::write(&manifest, "gits: []\n").unwrap();
        }
        fs::write(
            repo_path.join(".cim.yml"),
            "targets:\n  h7: boards/h7/sdk.yml\n  docs: tools/docs/sdk.yml\n",
        )
        .unwrap();
        git_operations::add_files(&repo_path, &["."]).unwrap();
        git_operations::commit(&repo_path, "Add project manifests").unwrap();

        let source = repo_path.to_string_lossy().to_string();
        assert_eq!(list_targets_from_source(&source).unwrap(), ["docs", "h7"]);

        let resolved = resolve_target_from_sources(
            "docs",
            None,
            std::slice::from_ref(&source),
            ManifestSelection::Discover,
            None,
        )
        .unwrap();
        assert_eq!(resolved.manifest_path, PathBuf::from("tools/docs/sdk.yml"));

        let err = resolve_target_from_sources(
            "unknown",
            None,
            std::slice::from_ref(&source),
            ManifestSelection::Discover,
            None,
        )
        .err()
        .unwrap();
        assert!(err.contains("available targets: docs, h7"), "{err}");
    }

    #[test]
    fn test_list_target_versions_local_source() {
        let (_temp_dir, workspace_path) = create_test_workspace();

        // For local sources, list_target_versions should return empty vector
        let result = list_target_versions(&workspace_path.to_string_lossy(), "any-target");
        assert!(result.is_ok());

        let versions = result.unwrap();
        assert!(versions.is_empty()); // Local directories don't support version listing yet
    }

    #[test]
    fn test_handle_list_targets_command_with_nonexistent_source() {
        // Test the command handler with a nonexistent source
        // This should print error message and exit with code 1
        // We can't easily test the exit behavior in unit tests, but we can test
        // that the function handles the error case

        // Since handle_list_targets_command calls std::process::exit(1) on error,
        // we need to test the underlying function instead
        let result = list_targets_from_source("/completely/nonexistent/path");
        assert!(result.is_err());
    }

    // Test cases for the updated init command functionality
    #[test]
    fn test_init_command_target_validation() {
        // Test that init command properly validates target parameter
        let (_temp_dir, workspace_path) = create_test_workspace();

        // Create a proper target-based config structure
        let targets_dir = workspace_path.join("targets");
        let target_dir = targets_dir.join("test-target");
        fs::create_dir_all(&target_dir).expect("Failed to create target dir");

        let config_content = r#"
mirror: /tmp/mirror
gits:
  - name: test-repo
    url: https://github.com/test/repo.git
    commit: main
"#;
        let config_path = target_dir.join(SDK_CONFIG_FILE);
        fs::write(&config_path, config_content).expect("Failed to write config");

        // Test resolve_target_config with valid target name
        let result = resolve_target_config("test-target", &workspace_path);
        assert!(result.is_ok());

        let resolved_path = result.unwrap();
        assert_eq!(resolved_path, config_path);
    }

    #[test]
    fn test_resolve_target_config_local_path() {
        let (_temp_dir, workspace_path) = create_test_workspace();

        // Test resolving local target-based config
        let targets_dir = workspace_path.join("targets");
        let target_dir = targets_dir.join("test-target");
        fs::create_dir_all(&target_dir).expect("Failed to create target dir");

        let config_content = r#"
mirror: /tmp/mirror
gits:
  - name: test-repo
    url: https://github.com/test/repo.git
    commit: main
"#;
        let config_path = target_dir.join(SDK_CONFIG_FILE);
        fs::write(&config_path, config_content).expect("Failed to write config");

        let result = resolve_target_config("test-target", &workspace_path);
        assert!(result.is_ok());

        let resolved_path = result.unwrap();
        assert_eq!(resolved_path, config_path);
    }

    #[test]
    fn test_resolve_target_config_invalid_target() {
        let (_temp_dir, workspace_path) = create_test_workspace();

        // Create targets directory but no target
        let targets_dir = workspace_path.join("targets");
        fs::create_dir_all(&targets_dir).expect("Failed to create targets dir");

        let result = resolve_target_config("nonexistent-target", &workspace_path);
        assert!(result.is_err());

        let error_msg = format!("{}", result.unwrap_err());
        assert!(error_msg.contains("Target 'nonexistent-target' not found"));
    }

    #[test]
    fn test_list_available_targets_with_mixed_content() {
        let (_temp_dir, workspace_path) = create_test_workspace();

        // Create targets directory with mixed valid/invalid content
        let targets_dir = workspace_path.join("targets");
        fs::create_dir_all(&targets_dir).expect("Failed to create targets dir");

        // Valid target with sdk.yml
        let valid_dir = targets_dir.join("valid-target");
        fs::create_dir_all(&valid_dir).expect("Failed to create valid dir");
        fs::write(valid_dir.join(SDK_CONFIG_FILE), "mirror: /tmp\ngits: []")
            .expect("Failed to write valid config");

        // Directory without sdk.yml
        let no_config_dir = targets_dir.join("no-config");
        fs::create_dir_all(&no_config_dir).expect("Failed to create no-config dir");

        // File instead of directory
        fs::write(targets_dir.join("not-a-dir.txt"), "content").expect("Failed to create file");

        // Hidden directory (should be ignored)
        let hidden_dir = targets_dir.join(".hidden");
        fs::create_dir_all(&hidden_dir).expect("Failed to create hidden dir");
        fs::write(hidden_dir.join(SDK_CONFIG_FILE), "mirror: /tmp\ngits: []")
            .expect("Failed to write hidden config");

        let result = list_available_targets(&workspace_path);
        assert!(result.is_ok());

        let targets = result.unwrap();
        assert_eq!(targets.len(), 2); // Both valid-target and .hidden have sdk.yml
        assert!(targets.contains(&"valid-target".to_string()));
        assert!(targets.contains(&".hidden".to_string())); // Hidden dirs with sdk.yml are included
        assert!(!targets.contains(&"no-config".to_string()));
        assert!(!targets.contains(&"not-a-dir.txt".to_string()));
    }

    #[test]
    fn test_is_branch_reference_with_mock_git_repo() {
        let (_temp_dir, workspace_path) = create_test_workspace();

        // Create a mock git repository structure
        let repo_path = workspace_path.join("test-repo");
        fs::create_dir_all(&repo_path).expect("Failed to create repo dir");

        // Initialize a git repo
        let init_result = git_operations::init_repo(&repo_path, false);

        if init_result.is_err() {
            // Skip this test if git is not available
            return;
        }

        // Configure git user for testing
        let _ = git_operations::config(&repo_path, "user.email", "test@example.com");
        let _ = git_operations::config(&repo_path, "user.name", "Test User");

        // Create a test file and commit
        fs::write(repo_path.join("test.txt"), "test content").expect("Failed to write test file");
        let _ = git_operations::add_files(&repo_path, &["test.txt"]);
        let _ = git_operations::commit(&repo_path, "Initial commit");

        // Create a branch
        let _ = git_operations::create_branch(&repo_path, "feature-branch", None);

        // Create a tag
        let _ = git_operations::create_tag(&repo_path, "v1.0.0");

        // Test branch detection
        assert!(
            is_branch_reference(&repo_path, "main") || is_branch_reference(&repo_path, "master")
        ); // Default branch
        assert!(is_branch_reference(&repo_path, "feature-branch")); // Created branch
        assert!(!is_branch_reference(&repo_path, "v1.0.0")); // Tag should not be detected as branch
        assert!(!is_branch_reference(&repo_path, "nonexistent")); // Non-existent reference
    }

    #[test]
    fn test_get_latest_commit_for_branch_functionality() {
        let (_temp_dir, workspace_path) = create_test_workspace();

        // Create a mock git repository
        let repo_path = workspace_path.join("test-repo");
        fs::create_dir_all(&repo_path).expect("Failed to create repo dir");

        // Initialize git repo
        let init_result = git_operations::init_repo(&repo_path, false);

        if init_result.is_err() {
            // Skip this test if git is not available
            return;
        }

        // Configure git user
        let _ = git_operations::config(&repo_path, "user.email", "test@example.com");
        let _ = git_operations::config(&repo_path, "user.name", "Test User");

        // Create and commit a file
        fs::write(repo_path.join("test.txt"), "test content").expect("Failed to write test file");
        let _ = git_operations::add_files(&repo_path, &["test.txt"]);
        let commit_result = git_operations::commit(&repo_path, "Initial commit");

        if commit_result.is_ok() {
            // Test getting latest commit
            let default_branch = if is_branch_reference(&repo_path, "main") {
                "main"
            } else {
                "master"
            };

            let latest_commit = get_latest_commit_for_branch(&repo_path, default_branch);
            assert!(latest_commit.is_some());

            if let Some(commit_hash) = latest_commit {
                // Commit hash should be 40 characters (SHA-1)
                assert_eq!(commit_hash.len(), 40);
                // Should be hexadecimal
                assert!(commit_hash.chars().all(|c| c.is_ascii_hexdigit()));
            }
        }

        // Test non-existent branch
        let non_existent = get_latest_commit_for_branch(&repo_path, "nonexistent-branch");
        assert!(non_existent.is_none());
    }

    #[test]
    fn test_branch_vs_tag_detection_edge_cases() {
        let (_temp_dir, workspace_path) = create_test_workspace();

        // Test detection with non-git directory
        assert!(!is_branch_reference(&workspace_path, "main"));
        assert!(!is_branch_reference(&workspace_path, "v1.0.0"));

        // Test with empty string
        assert!(!is_branch_reference(&workspace_path, ""));

        // Test get_latest_commit with non-git directory
        assert!(get_latest_commit_for_branch(&workspace_path, "main").is_none());
    }

    #[test]
    fn test_workspace_name_format_validation() {
        // Test that workspace names are correctly formatted with dsdk- prefix
        let test_cases = vec![
            ("simple", "dsdk-simple"),
            ("with-dashes", "dsdk-with-dashes"),
            ("with_underscores", "dsdk-with_underscores"),
            ("MixedCase", "dsdk-MixedCase"),
            ("123numeric", "dsdk-123numeric"),
        ];

        for (target, expected_name) in test_cases {
            let workspace_name = format!("dsdk-{}", target);
            assert_eq!(workspace_name, expected_name);
            assert!(workspace_name.starts_with("dsdk-"));
            assert!(workspace_name.len() > 5); // More than just "dsdk-"
        }
    }

    #[test]
    fn test_default_workspace_path_construction() {
        // Test the actual path construction logic used in handle_init_command
        let target = "adi-sdk";
        let workspace_name = format!("dsdk-{}", target);

        let workspace_path = env::var("HOME")
            .or_else(|_| env::var("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(workspace_name);

        // Verify path contains the target-based workspace name
        assert!(workspace_path.to_string_lossy().contains("dsdk-adi-sdk"));

        // Verify it doesn't contain the old default
        assert!(!workspace_path.to_string_lossy().ends_with("dsdk-workspace"));

        // Verify path is absolute or relative to current dir
        assert!(!workspace_path.to_string_lossy().is_empty());
    }

    #[test]
    fn test_workspace_prefix_default() {
        // Test that default prefix is "dsdk-" when no config is provided
        let target = "adi-sdk";
        let prefix = "dsdk-";
        let workspace_name = format!("{}{}", prefix, target);

        assert_eq!(workspace_name, "dsdk-adi-sdk");
        assert!(workspace_name.starts_with("dsdk-"));
    }

    #[test]
    fn test_workspace_prefix_custom() {
        // Test that custom prefixes work correctly
        let test_cases = vec![
            ("sdk-", "adi-sdk", "sdk-adi-sdk"),
            ("dev-", "optee-qemu-v8", "dev-optee-qemu-v8"),
            ("project-", "dummy1", "project-dummy1"),
            ("my_", "test", "my_test"),
        ];

        for (prefix, target, expected) in test_cases {
            let workspace_name = format!("{}{}", prefix, target);
            assert_eq!(workspace_name, expected);
        }
    }

    #[test]
    fn test_workspace_prefix_empty() {
        // Test that empty prefix works (no prefix at all)
        let target = "adi-sdk";
        let prefix = "";
        let workspace_name = format!("{}{}", prefix, target);

        assert_eq!(workspace_name, "adi-sdk");
        assert_eq!(workspace_name, target);
        assert!(!workspace_name.starts_with("dsdk-"));
    }

    #[test]
    fn test_workspace_prefix_with_path() {
        // Test prefix with full path construction
        let test_cases = vec![
            ("dsdk-", "adi-sdk", "dsdk-adi-sdk"),
            ("sdk-", "adi-sdk", "sdk-adi-sdk"),
            ("", "adi-sdk", "adi-sdk"),
            ("my-project-", "test", "my-project-test"),
        ];

        for (prefix, target, expected_name) in test_cases {
            let workspace_name = format!("{}{}", prefix, target);
            let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
            let workspace_path = PathBuf::from(&home).join(&workspace_name);

            assert!(workspace_path.to_string_lossy().contains(expected_name));
        }
    }

    #[test]
    fn test_workspace_prefix_priority() {
        // Test that workspace naming respects: CLI > config default_workspace > prefix+target
        let target = "test-target";
        let prefix = "sdk-";

        // Simulate different scenarios

        // Scenario 1: CLI workspace specified (highest priority)
        let cli_workspace = Some(PathBuf::from("/custom/path"));
        let result = if let Some(path) = cli_workspace {
            path
        } else {
            // Would check config.default_workspace here, skip for test
            let workspace_name = format!("{}{}", prefix, target);
            PathBuf::from(env::var("HOME").unwrap_or_else(|_| ".".to_string())).join(workspace_name)
        };
        assert_eq!(result, PathBuf::from("/custom/path"));

        // Scenario 2: No CLI, use prefix + target
        let workspace_name = format!("{}{}", prefix, target);
        let result = PathBuf::from(env::var("HOME").unwrap_or_else(|_| ".".to_string()))
            .join(&workspace_name);
        assert!(result.to_string_lossy().contains("sdk-test-target"));

        // Scenario 3: Empty prefix
        let empty_prefix = "";
        let workspace_name = format!("{}{}", empty_prefix, target);
        assert_eq!(workspace_name, target);
    }

    // ---------------------------------------------------------------
    // filter_install_configs_by_gits tests
    // ---------------------------------------------------------------

    fn install_step(
        name: &str,
        depends_on: Option<Vec<&str>>,
        depends_on_gits: Option<Vec<&str>>,
    ) -> config::InstallConfig {
        config::InstallConfig {
            name: name.to_string(),
            depends_on: depends_on.map(|v| v.into_iter().map(String::from).collect()),
            sentinel: None,
            commands: None,
            depends_on_gits: depends_on_gits.map(|v| v.into_iter().map(String::from).collect()),
            os: None,
        }
    }

    #[test]
    fn test_filter_install_configs_by_gits_keeps_generic_step() {
        let available: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let installs = vec![install_step("standalone-tool", None, None)];

        let result = super::filter_install_configs_by_gits(&installs, &available);

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "standalone-tool");
    }

    #[test]
    fn test_filter_install_configs_by_gits_keeps_step_when_all_gits_present() {
        let available: std::collections::HashSet<&str> = ["zephyr", "other-repo"].into();
        let installs = vec![install_step(
            "zephyr-python-deps",
            None,
            Some(vec!["zephyr"]),
        )];

        let result = super::filter_install_configs_by_gits(&installs, &available);

        assert_eq!(result.len(), 1);
    }

    #[test]
    fn test_filter_install_configs_by_gits_prunes_step_when_a_git_is_missing() {
        let available: std::collections::HashSet<&str> = ["other-repo"].into();
        let installs = vec![install_step(
            "zephyr-python-deps",
            None,
            Some(vec!["zephyr"]),
        )];

        let result = super::filter_install_configs_by_gits(&installs, &available);

        assert!(result.is_empty());
    }

    #[test]
    fn test_filter_install_configs_by_gits_all_of_semantics() {
        // Even though "other-repo" is present, "zephyr" is missing -- the step
        // needs all of its named gits, so it's pruned.
        let available: std::collections::HashSet<&str> = ["other-repo"].into();
        let installs = vec![install_step(
            "multi-repo-step",
            None,
            Some(vec!["zephyr", "other-repo"]),
        )];

        let result = super::filter_install_configs_by_gits(&installs, &available);

        assert!(result.is_empty());
    }

    #[test]
    fn test_filter_install_configs_by_gits_cascades_single_level() {
        let available: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let installs = vec![
            install_step("a", None, Some(vec!["missing-git"])),
            install_step("b", Some(vec!["a"]), None),
        ];

        let result = super::filter_install_configs_by_gits(&installs, &available);

        assert!(result.is_empty(), "expected both a and b to be pruned");
    }

    #[test]
    fn test_filter_install_configs_by_gits_cascades_multiple_levels() {
        let available: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let installs = vec![
            install_step("a", None, Some(vec!["missing-git"])),
            install_step("b", Some(vec!["a"]), None),
            install_step("c", Some(vec!["b"]), None),
            install_step("unrelated", None, None),
        ];

        let result = super::filter_install_configs_by_gits(&installs, &available);

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "unrelated");
    }

    fn git_config(name: &str, group: Option<Vec<&str>>) -> config::GitConfig {
        config::GitConfig {
            name: name.to_string(),
            url: format!("https://example.com/{}.git", name),
            commit: "main".to_string(),
            group: group.map(|v| v.into_iter().map(String::from).collect()),
            ..Default::default()
        }
    }

    #[test]
    fn test_filtered_sdk_config_for_makefile_strips_dangling_phase_depends_on() {
        // envsetup depends on an install step tied to a git that gets
        // excluded -- the install step is pruned, and the dangling
        // "install-zephyr-python-deps" reference must be stripped from
        // envsetup's own depends_on so `make sdk-envsetup` doesn't fail
        // with "No rule to make target".
        let mut sdk_config = config::SdkConfig {
            gits: vec![
                git_config("zephyr", Some(vec!["zephyr"])),
                git_config("other-repo", None),
            ],
            install: Some(vec![
                install_step("zephyr-python-deps", None, Some(vec!["zephyr"])),
                install_step("standalone-tool", None, None),
            ]),
            ..Default::default()
        };
        sdk_config.envsetup = Some(config::SdkTarget::CommandsWithDeps {
            commands: vec![],
            depends_on: Some(vec![
                "install-zephyr-python-deps".to_string(),
                "install-standalone-tool".to_string(),
                "other-repo".to_string(),
            ]),
        });

        let filtered =
            filtered_sdk_config_for_makefile(&sdk_config, &None, &[], &["zephyr".to_string()]);

        let install_names: Vec<&str> = filtered
            .install
            .as_ref()
            .unwrap()
            .iter()
            .map(|i| i.name.as_str())
            .collect();
        assert_eq!(install_names, vec!["standalone-tool"]);

        let envsetup_deps = filtered.envsetup.unwrap().depends_on().unwrap().to_vec();
        assert_eq!(
            envsetup_deps,
            vec![
                "install-standalone-tool".to_string(),
                "other-repo".to_string()
            ]
        );
    }

    #[test]
    fn test_filtered_sdk_config_for_makefile_strips_dangling_build_depends_on() {
        let mut sdk_config = config::SdkConfig {
            gits: vec![
                git_config("zephyr", Some(vec!["zephyr"])),
                git_config("other-repo", None),
            ],
            install: Some(vec![install_step(
                "zephyr-python-deps",
                None,
                Some(vec!["zephyr"]),
            )]),
            ..Default::default()
        };
        sdk_config.gits[1].build_depends_on = Some(vec![
            "install-zephyr-python-deps".to_string(),
            "zephyr".to_string(),
        ]);

        let filtered =
            filtered_sdk_config_for_makefile(&sdk_config, &None, &[], &["zephyr".to_string()]);

        let other_repo = filtered
            .gits
            .iter()
            .find(|g| g.name == "other-repo")
            .unwrap();
        assert_eq!(
            other_repo.build_depends_on,
            Some(vec!["zephyr".to_string()]),
            "dangling install-zephyr-python-deps reference should be stripped, \
             but the (now also gone) zephyr git name is left untouched -- \
             build_depends_on validation runs pre-filter, this only guards \
             the install-side dangling reference"
        );
    }

    #[test]
    fn test_filtered_sdk_config_for_makefile_drops_install_steps_for_other_os() {
        let host_os = dsdk_cli::host::detect_host_info().os;
        let any_os = install_step("any-os", None, None);
        let mut this_os = install_step("this-os", None, None);
        this_os.os = Some(host_os);
        let mut other_os = install_step("other-os", None, None);
        other_os.os = Some("not-a-real-os".to_string());
        let needs_other_os = install_step("needs-other-os", Some(vec!["other-os"]), None);

        let mut sdk_config = config::SdkConfig {
            install: Some(vec![any_os, this_os, other_os, needs_other_os]),
            ..Default::default()
        };
        sdk_config.envsetup = Some(config::SdkTarget::CommandsWithDeps {
            commands: vec![],
            depends_on: Some(vec![
                "install-other-os".to_string(),
                "install-this-os".to_string(),
            ]),
        });

        let filtered = filtered_sdk_config_for_makefile(&sdk_config, &None, &[], &[]);

        let install_names: Vec<&str> = filtered
            .install
            .as_ref()
            .unwrap()
            .iter()
            .map(|i| i.name.as_str())
            .collect();
        assert_eq!(install_names, vec!["any-os", "this-os"]);
        assert_eq!(
            filtered.envsetup.unwrap().depends_on().unwrap().to_vec(),
            vec!["install-this-os".to_string()]
        );
    }

    #[test]
    fn test_group_filter_keeps_build_fragment_git() {
        let gits = vec![
            git_config("build", Some(vec!["tesa"])),
            git_config("tesa-repo", Some(vec!["tesa"])),
            git_config("other", None),
        ];
        let exclude = vec!["tesa".to_string()];

        let names =
            |v: Vec<config::GitConfig>| -> Vec<String> { v.into_iter().map(|g| g.name).collect() };

        // Default build folder: the git named "build" survives exclusion.
        assert_eq!(
            names(filter_git_configs_by_group(&gits, &[], &exclude, None)),
            vec!["build", "other"]
        );
        // ... and inclusion of an unrelated group.
        let include = vec!["default".to_string()];
        assert_eq!(
            names(filter_git_configs_by_group(&gits, &include, &[], None)),
            vec!["build", "other"]
        );
        // Custom build folder: the git that backs it is kept instead.
        let gits = vec![
            git_config("build", Some(vec!["tesa"])),
            git_config("mk-files", Some(vec!["tesa"])),
        ];
        assert_eq!(
            names(filter_git_configs_by_group(
                &gits,
                &[],
                &exclude,
                Some("${{ WORKSPACE }}/mk-files")
            )),
            vec!["mk-files"]
        );
    }

    #[test]
    fn test_build_fragment_git() {
        assert_eq!(build_fragment_git(None).as_deref(), Some("build"));
        assert_eq!(build_fragment_git(Some("./fw/mk")).as_deref(), Some("fw"));
        assert_eq!(build_fragment_git(Some("/opt/mk")), None);
    }

    #[test]
    fn test_compile_match_regex_single_pattern() {
        let regex = super::compile_match_regex("lwip").unwrap();
        assert!(regex.is_match("lwip"));
        assert!(!regex.is_match("linux"));
    }

    #[test]
    fn test_compile_match_regex_comma_separated() {
        let regex = super::compile_match_regex("lwip,adi").unwrap();
        assert!(regex.is_match("lwip"));
        assert!(regex.is_match("adi-zephyr-sdk"));
        assert!(regex.is_match("adi-sdk"));
        assert!(regex.is_match("adi-vendor-ceva-bt"));
        assert!(!regex.is_match("linux"));
    }

    #[test]
    fn test_compile_match_regex_with_spaces() {
        let regex = super::compile_match_regex("lwip , adi").unwrap();
        assert!(regex.is_match("lwip"));
        assert!(regex.is_match("adi-sdk"));
    }

    #[test]
    fn test_compile_match_regex_pipe_still_works() {
        let regex = super::compile_match_regex("lwip|adi").unwrap();
        assert!(regex.is_match("lwip"));
        assert!(regex.is_match("adi-sdk"));
    }

    // ---------------------------------------------------------------
    // resolve_extends_chain_from_source tests (local, non-git sources)
    // ---------------------------------------------------------------

    /// Create a `targets/<name>/sdk.yml` file under `root`. When
    /// `overlay_yml` is `Some`, its content is nested under sdk.yml's own
    /// `overlay:` key (indented), rather than written to a separate file.
    fn write_target(root: &Path, name: &str, sdk_yml: &str, overlay_yml: Option<&str>) {
        let dir = root.join("targets").join(name);
        fs::create_dir_all(&dir).expect("Failed to create target dir");
        let mut content = sdk_yml.to_string();
        if let Some(overlay) = overlay_yml {
            if !content.ends_with('\n') {
                content.push('\n');
            }
            content.push_str("overlay:\n");
            for line in overlay.lines() {
                content.push_str("  ");
                content.push_str(line);
                content.push('\n');
            }
        }
        fs::write(dir.join(SDK_CONFIG_FILE), content).expect("Failed to write sdk.yml");
    }

    #[test]
    fn test_resolve_extends_chain_non_extends_target_is_passthrough() {
        let (_temp_dir, root) = create_test_workspace();
        write_target(
            &root,
            "plain-target",
            "gits:\n  - name: a\n    url: https://example.com/a.git\n    commit: main\n",
            None,
        );

        let config_path = resolve_target_config("plain-target", &root).expect("should resolve");
        let sources = vec![root.to_string_lossy().to_string()];
        let resolution = resolve_extends_chain_from_source(&config_path, "plain-target", &sources)
            .expect("should resolve non-extends target");

        assert_eq!(resolution.merged.gits.len(), 1);
        assert_eq!(resolution.files_to_copy.len(), 1);
        assert_eq!(resolution.files_to_copy[0].dest_name, SDK_CONFIG_FILE);
    }

    #[test]
    fn test_resolve_extends_chain_two_level_merges_and_names_files() {
        let (_temp_dir, root) = create_test_workspace();
        write_target(
            &root,
            "platform-sdk",
            "gits:\n  \
             - name: zephyr\n    url: https://example.com/zephyr.git\n    commit: v4.4.0\n  \
             - name: mcuboot\n    url: https://example.com/mcuboot.git\n    commit: main\n",
            None,
        );
        write_target(
            &root,
            "drone-target",
            "gits:\n  \
             - name: drone-camera\n    url: https://example.com/camera.git\n    commit: main\n\
             extends: platform-sdk\n",
            Some(
                "gits:\n  \
                 remove:\n    - mcuboot\n  \
                 modify:\n    - name: zephyr\n      commit: v4.5.0\n",
            ),
        );

        let config_path = resolve_target_config("drone-target", &root).expect("should resolve");
        let sources = vec![root.to_string_lossy().to_string()];
        let resolution = resolve_extends_chain_from_source(&config_path, "drone-target", &sources)
            .expect("should resolve extends chain");

        let names: Vec<&str> = resolution
            .merged
            .gits
            .iter()
            .map(|g| g.name.as_str())
            .collect();
        assert!(names.contains(&"zephyr"));
        assert!(names.contains(&"drone-camera"));
        assert!(!names.contains(&"mcuboot"));
        let zephyr = resolution
            .merged
            .gits
            .iter()
            .find(|g| g.name == "zephyr")
            .unwrap();
        assert_eq!(zephyr.commit, "v4.5.0");

        // primary target keeps the bare filename at the workspace root; the
        // ancestor gets a prefixed name under .cim/target-overlays/. There's
        // only ever one file per level -- the overlay: key lives inside
        // that same sdk.yml.
        let dest_names: Vec<&str> = resolution
            .files_to_copy
            .iter()
            .map(|f| f.dest_name.as_str())
            .collect();
        assert!(dest_names.contains(&"sdk.yml"));
        assert!(dest_names.contains(&"platform-sdk-sdk.yml"));
        assert_eq!(dest_names.len(), 2);

        let primary_subdir = resolution
            .files_to_copy
            .iter()
            .find(|f| f.dest_name == "sdk.yml")
            .unwrap()
            .dest_subdir;
        assert_eq!(primary_subdir, None);
        let ancestor_subdir = resolution
            .files_to_copy
            .iter()
            .find(|f| f.dest_name == "platform-sdk-sdk.yml")
            .unwrap()
            .dest_subdir;
        assert_eq!(ancestor_subdir, Some(OVERLAYS_DIR));
    }

    #[test]
    fn test_resolve_extends_chain_base_resolved_through_project_members() {
        let (_temp_dir, root) = create_test_workspace();
        let write = |rel: &str, content: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(".cim.yml", "members: [\"platforms/*\", \"products/*\"]\n");
        write(
            "platforms/base/sdk.yml",
            "gits:\n  - name: zephyr\n    url: https://example.com/zephyr.git\n    commit: v4.4.0\n",
        );
        write(
            "products/drone/sdk.yml",
            "gits:\n  - name: camera\n    url: https://example.com/camera.git\n    commit: main\nextends: base\n",
        );

        let config_path =
            root.join(resolve_manifest_path(&root, "drone", ManifestSelection::Discover).unwrap());
        let sources = vec![root.to_string_lossy().to_string()];
        let resolution = resolve_extends_chain_from_source(&config_path, "drone", &sources)
            .expect("base should resolve through .cim.yml members");

        let names: Vec<&str> = resolution
            .merged
            .gits
            .iter()
            .map(|g| g.name.as_str())
            .collect();
        assert!(
            names.contains(&"zephyr") && names.contains(&"camera"),
            "{names:?}"
        );
    }

    #[test]
    fn test_resolve_extends_chain_rewrites_ancestor_local_copy_file_sources() {
        // A base target's local (non-URL, non-absolute) copy_files source
        // must resolve against the BASE's own directory, not the derived
        // target's directory -- regression test for a real bug found while
        // testing the "example"-extending "overlay-example" manifest.
        let (_temp_dir, root) = create_test_workspace();
        write_target(
            &root,
            "base-sdk",
            "gits: []\ncopy_files:\n  - source: extra.mk\n    dest: extra.mk\n",
            None,
        );
        // Create the actual local file next to base-sdk's own sdk.yml.
        fs::write(
            root.join("targets").join("base-sdk").join("extra.mk"),
            "# extra makefile fragment\n",
        )
        .expect("Failed to write base-sdk/extra.mk");

        write_target(&root, "drone-target", "gits: []\nextends: base-sdk\n", None);

        let config_path = resolve_target_config("drone-target", &root).expect("should resolve");
        let sources = vec![root.to_string_lossy().to_string()];
        let resolution = resolve_extends_chain_from_source(&config_path, "drone-target", &sources)
            .expect("should resolve extends chain");

        let copy_files = resolution
            .merged
            .copy_files
            .expect("copy_files should be inherited from base-sdk");
        assert_eq!(copy_files.len(), 1);
        let resolved_source = PathBuf::from(&copy_files[0].source);
        assert!(
            resolved_source.is_absolute(),
            "expected an absolute path, got {}",
            copy_files[0].source
        );
        assert!(
            resolved_source.exists(),
            "resolved source {} should point at base-sdk's own extra.mk",
            resolved_source.display()
        );
    }

    #[test]
    fn test_resolve_extends_chain_tracks_os_and_python_deps_files_per_level() {
        let (_temp_dir, root) = create_test_workspace();

        // base-sdk has its own os-dependencies.yml and python-dependencies.yml
        write_target(&root, "base-sdk", "gits: []\n", None);
        fs::write(
            root.join("targets").join("base-sdk").join(OS_DEPS_FILE),
            "linux: {}\n",
        )
        .expect("Failed to write base-sdk os-dependencies.yml");
        fs::write(
            root.join("targets").join("base-sdk").join(PYTHON_DEPS_FILE),
            "profiles: {}\ndefault: docs\n",
        )
        .expect("Failed to write base-sdk python-dependencies.yml");

        // drone-target has only its own os-dependencies.yml (no python-deps)
        write_target(&root, "drone-target", "gits: []\nextends: base-sdk\n", None);
        fs::write(
            root.join("targets").join("drone-target").join(OS_DEPS_FILE),
            "linux: {}\n",
        )
        .expect("Failed to write drone-target os-dependencies.yml");

        let config_path = resolve_target_config("drone-target", &root).expect("should resolve");
        let sources = vec![root.to_string_lossy().to_string()];
        let resolution = resolve_extends_chain_from_source(&config_path, "drone-target", &sources)
            .expect("should resolve extends chain");

        let dest_names: Vec<&str> = resolution
            .files_to_copy
            .iter()
            .map(|f| f.dest_name.as_str())
            .collect();

        // Primary's own os-dependencies.yml keeps the bare name at the
        // workspace root.
        assert!(dest_names.contains(&"os-dependencies.yml"));
        // Primary has no python-dependencies.yml of its own.
        assert!(!dest_names.contains(&"python-dependencies.yml"));
        // Ancestor's files get the <target>-<file> prefix, destined for
        // .cim/target-overlays/.
        assert!(dest_names.contains(&"base-sdk-os-dependencies.yml"));
        assert!(dest_names.contains(&"base-sdk-python-dependencies.yml"));

        let primary_subdir = resolution
            .files_to_copy
            .iter()
            .find(|f| f.dest_name == "os-dependencies.yml")
            .unwrap()
            .dest_subdir;
        assert_eq!(primary_subdir, None);
        let ancestor_subdir = resolution
            .files_to_copy
            .iter()
            .find(|f| f.dest_name == "base-sdk-os-dependencies.yml")
            .unwrap()
            .dest_subdir;
        assert_eq!(ancestor_subdir, Some(OVERLAYS_DIR));
    }

    #[test]
    fn test_resolve_extends_chain_detects_cycle() {
        let (_temp_dir, root) = create_test_workspace();
        write_target(&root, "a-target", "gits: []\nextends: b-target\n", None);
        write_target(&root, "b-target", "gits: []\nextends: a-target\n", None);

        let config_path = resolve_target_config("a-target", &root).expect("should resolve");
        let sources = vec![root.to_string_lossy().to_string()];
        let err =
            resolve_extends_chain_from_source(&config_path, "a-target", &sources).unwrap_err();
        assert!(err.contains("cycle"));
    }

    #[test]
    fn test_resolve_extends_chain_derived_sdk_yml_own_gits_are_merged() {
        let (_temp_dir, root) = create_test_workspace();
        write_target(
            &root,
            "base-target",
            "gits:\n  - name: base-repo\n    url: https://example.com/base.git\n    commit: main\n",
            None,
        );
        write_target(
            &root,
            "derived-target",
            "extends: base-target\ngits:\n  - name: own-repo\n    url: https://example.com/x.git\n    commit: main\n",
            None,
        );

        let config_path = resolve_target_config("derived-target", &root).expect("should resolve");
        let sources = vec![root.to_string_lossy().to_string()];
        let resolution =
            resolve_extends_chain_from_source(&config_path, "derived-target", &sources)
                .expect("own gits should merge with the base's, not error");

        let names: Vec<&str> = resolution
            .merged
            .gits
            .iter()
            .map(|g| g.name.as_str())
            .collect();
        assert!(names.contains(&"base-repo"));
        assert!(names.contains(&"own-repo"));
    }

    #[test]
    fn test_resolve_extends_chain_own_git_colliding_with_base_errors() {
        let (_temp_dir, root) = create_test_workspace();
        write_target(
            &root,
            "base-target",
            "gits:\n  - name: shared-repo\n    url: https://example.com/base.git\n    commit: main\n",
            None,
        );
        write_target(
            &root,
            "bad-derived",
            "extends: base-target\ngits:\n  - name: shared-repo\n    url: https://example.com/x.git\n    commit: main\n",
            None,
        );

        let config_path = resolve_target_config("bad-derived", &root).expect("should resolve");
        let sources = vec![root.to_string_lossy().to_string()];
        let err =
            resolve_extends_chain_from_source(&config_path, "bad-derived", &sources).unwrap_err();
        assert!(err.contains("shared-repo"));
        assert!(err.contains("already exists"));
    }
}
