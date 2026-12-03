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

use crate::manifest_index::{resolve_manifest_path, ManifestSelection};
use crate::{config, git_operations, messages};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Filename for the main SDK configuration manifest. A target's `extends:`
/// remove/modify diff against its base lives in this same file's `overlay:`
/// key (see `overlay.rs`), not in a separate file.
pub const SDK_CONFIG_FILE: &str = "sdk.yml";
/// Filename for OS/system dependency definitions
pub const OS_DEPS_FILE: &str = "os-dependencies.yml";
/// Filename for Python dependency definitions
pub const PYTHON_DEPS_FILE: &str = "python-dependencies.yml";
/// Filename for the workspace marker
pub const WORKSPACE_MARKER_FILE: &str = ".workspace";
/// Subfolder (nested under the existing `.cim/` cim-internal directory,
/// alongside per-git venvs) holding every `extends:` ancestor's own
/// manifest/dependency files (`<target>-sdk.yml`,
/// `<target>-os-dependencies.yml`, `<target>-python-dependencies.yml`),
/// keeping the workspace root uncluttered with only the primary target's
/// bare-named files.
pub const OVERLAYS_DIR: &str = ".cim/target-overlays";

/// Discover every file matching `base_filename` for a workspace -- either
/// the bare name at `workspace_path` root (the primary target's own file,
/// e.g. `os-dependencies.yml`) or an ancestor-prefixed name
/// (`<target>-os-dependencies.yml`) under `workspace_path/.cim/target-overlays/`,
/// copied in verbatim from an `extends:` ancestor by `cim init`, mirroring
/// how `<target>-sdk.yml` is named.
///
/// Returns paths sorted with the bare-named file first (if present), then
/// ancestor files in alphabetical order, for deterministic output. Since
/// os-dependencies.yml/python-dependencies.yml are not overlay-able (each
/// level's file is applied independently, in full -- see the module docs in
/// `overlay.rs`), callers are expected to process every returned file
/// separately; running the same underlying install command more than once
/// (e.g. `brew install`/`apt install`/`pip install`) is expected and fine.
pub fn discover_dependency_files(workspace_path: &Path, base_filename: &str) -> Vec<PathBuf> {
    let bare_path = workspace_path.join(base_filename);
    let mut ancestor_paths: Vec<PathBuf> = Vec::new();

    let overlays_dir = workspace_path.join(OVERLAYS_DIR);
    if let Ok(entries) = fs::read_dir(&overlays_dir) {
        let suffix = format!("-{}", base_filename);
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.ends_with(&suffix) {
                ancestor_paths.push(path);
            }
        }
    }
    ancestor_paths.sort();

    let mut result = Vec::with_capacity(ancestor_paths.len() + 1);
    if bare_path.exists() {
        result.push(bare_path);
    }
    result.extend(ancestor_paths);
    result
}

/// Get the user's home directory path.
///
/// Tries `HOME` first (Unix/macOS), falls back to `USERPROFILE` (Windows).
/// Returns `None` if neither variable is set.
pub fn get_home_dir() -> Option<PathBuf> {
    env::var("HOME")
        .or_else(|_| env::var("USERPROFILE"))
        .ok()
        .map(PathBuf::from)
}

/// Hardcoded fallback for default manifest source (no config file I/O)
fn default_source_fallback() -> String {
    let home_path = get_home_dir().unwrap_or_else(|| PathBuf::from("."));
    let devel_dir = home_path.join("devel");

    // Check for new path: $HOME/devel/cim-manifests
    let new_path = devel_dir.join("cim-manifests");
    if new_path.exists() {
        return new_path.to_string_lossy().to_string();
    }

    // Check for legacy path: $HOME/devel/sdk-manager-manifests
    let legacy_path = devel_dir.join("sdk-manager-manifests");
    if legacy_path.exists() {
        messages::verbose(&format!(
            "Using legacy manifest location: {}",
            legacy_path.display()
        ));
        messages::verbose("Consider migrating to: $HOME/devel/cim-manifests");
        return legacy_path.to_string_lossy().to_string();
    }

    // Neither exists, return new path as default (for error messages)
    new_path.to_string_lossy().to_string()
}

/// Get the default manifest source location, considering user config
pub fn get_default_source() -> String {
    if let Ok(Some(user_config)) = config::UserConfig::load() {
        if let Some(ref default_source) = user_config.sources.default_source {
            return default_source.clone();
        }
    }
    default_source_fallback()
}

/// Get all manifest sources (default + alternates), deduplicated.
/// Accepts a pre-loaded UserConfig to avoid redundant file I/O.
pub fn get_all_sources_from_config(user_config: Option<&config::UserConfig>) -> Vec<String> {
    let default = match user_config.and_then(|uc| uc.sources.default_source.as_ref()) {
        Some(ds) => expand_env_vars(ds),
        None => default_source_fallback(),
    };
    let alternates = user_config
        .and_then(|uc| uc.sources.alternate_sources.as_ref())
        .cloned()
        .unwrap_or_default();
    let mut sources = vec![default.clone()];
    for alt in alternates {
        let cleaned = expand_env_vars(alt.url.trim());
        if !cleaned.is_empty() && cleaned != default {
            sources.push(cleaned);
        }
    }
    sources
}

/// Get all manifest sources (default + alternates), deduplicated.
/// Convenience wrapper that loads UserConfig internally.
pub fn get_all_sources() -> Vec<String> {
    let uc = config::UserConfig::load().ok().flatten();
    get_all_sources_from_config(uc.as_ref())
}

#[derive(Serialize, Deserialize, Debug)]
pub struct WorkspaceMarker {
    pub workspace_version: String,
    pub created_at: String,
    pub config_file: String,
    pub target: String,
    pub target_version: String,
    pub config_sha256: String,
    pub mirror_path: String,
    pub cim_version: String,
    pub cim_sha256: String,
    pub cim_commit: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_mirror: Option<bool>,
    /// Source repository URL/path or local manifest directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_source_dir: Option<String>,
    /// Manifest path relative to its source repository, when one was used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_path: Option<String>,
    /// Regex pattern used to filter repositories during init (--match option)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_pattern: Option<String>,
    /// Comma-separated group names to include, used to filter repositories
    /// during init (--include-group option)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_groups: Option<String>,
    /// Comma-separated group names to exclude, used to filter repositories
    /// during init (--exclude-group option)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclude_groups: Option<String>,
    /// Whether `.python-version` is generated and owned by CIM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub python_version_file_managed: Option<bool>,
    /// Whether `.envrc` is generated and owned by CIM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direnv_file_managed: Option<bool>,
}

/// Find the workspace root by walking up directories looking for .workspace marker
pub fn find_workspace_root() -> Option<PathBuf> {
    let mut current = env::current_dir().ok()?;

    loop {
        let marker_path = current.join(WORKSPACE_MARKER_FILE);
        if marker_path.exists() {
            return Some(current);
        }

        if !current.pop() {
            break;
        }
    }

    None
}

/// Parameters for creating a workspace marker
pub struct CreateWorkspaceMarkerParams<'a> {
    pub workspace_path: &'a Path,
    pub config_name: &'a str,
    pub original_config_path: &'a Path,
    pub mirror_path: &'a Path,
    pub original_identifier: Option<&'a str>,
    pub target_version: Option<&'a str>,
    pub skip_mirror: bool,
    /// Source repository URL/path, when the manifest was resolved from one.
    pub source_path: Option<&'a str>,
    /// Selected sdk.yml path relative to its source repository.
    pub manifest_path: Option<&'a Path>,
    pub match_pattern: Option<&'a str>,
    pub include_group: Option<&'a str>,
    pub exclude_group: Option<&'a str>,
}

/// Create workspace marker file
pub fn create_workspace_marker(
    params: CreateWorkspaceMarkerParams,
) -> Result<(), Box<dyn std::error::Error>> {
    // Calculate SHA256 of the original config file
    let config_content = fs::read(params.original_config_path)?;
    let mut hasher = Sha256::new();
    hasher.update(&config_content);
    let config_sha256 = format!("{:x}", hasher.finalize());

    let target_name = params.original_identifier.unwrap_or_else(|| {
        params
            .original_config_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown")
    });

    // Get Code in Motion version information
    let cim_version = env!("CARGO_PKG_VERSION").to_string();
    let cim_commit = env!("GIT_HASH").to_string();
    let cim_sha256 = match std::env::current_exe() {
        Ok(exe_path) => match std::fs::read(&exe_path) {
            Ok(binary_data) => {
                let mut h = Sha256::new();
                h.update(&binary_data);
                format!("{:x}", h.finalize())
            }
            Err(_) => "unknown".to_string(),
        },
        Err(_) => "unknown".to_string(),
    };

    // Get the source directory of the original config file
    let config_source_dir = match params.source_path {
        Some(source_path) if is_git_source(source_path) => Some(source_path.to_string()),
        Some(source_path) => Some(
            std::path::absolute(source_path)?
                .to_string_lossy()
                .to_string(),
        ),
        None => params
            .original_config_path
            .parent()
            .map(std::path::absolute)
            .transpose()?
            .map(|path| path.to_string_lossy().to_string()),
    };

    let marker_path = params.workspace_path.join(WORKSPACE_MARKER_FILE);
    let marker = WorkspaceMarker {
        workspace_version: "1".to_string(),
        created_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .to_string(),
        config_file: params.config_name.to_string(),
        target: target_name.to_string(),
        target_version: params.target_version.unwrap_or("latest").to_string(),
        config_sha256,
        mirror_path: params.mirror_path.to_string_lossy().to_string(),
        cim_version,
        cim_sha256,
        cim_commit,
        no_mirror: if params.skip_mirror { Some(true) } else { None },
        config_source_dir,
        manifest_path: params
            .manifest_path
            .map(|path| path.to_string_lossy().to_string()),
        match_pattern: params.match_pattern.map(|s| s.to_string()),
        include_groups: params.include_group.map(|s| s.to_string()),
        exclude_groups: params.exclude_group.map(|s| s.to_string()),
        python_version_file_managed: None,
        direnv_file_managed: None,
    };

    fs::write(&marker_path, noyalib::to_string(&marker)?)?;
    messages::verbose(&format!(
        "Created workspace marker: {}",
        marker_path.display()
    ));
    Ok(())
}

/// Update the match_pattern field in an existing workspace marker file.
/// Pass `None` to clear the stored match pattern.
pub fn update_workspace_marker_match_pattern(
    workspace_path: &Path,
    match_pattern: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let marker_path = workspace_path.join(WORKSPACE_MARKER_FILE);
    let content = fs::read_to_string(&marker_path)?;
    let mut marker: WorkspaceMarker = noyalib::from_str(&content)?;
    marker.match_pattern = match_pattern.map(|s| s.to_string());
    fs::write(&marker_path, noyalib::to_string(&marker)?)?;
    Ok(())
}

/// Update the include_groups/exclude_groups fields in an existing workspace
/// marker file. Pass `None` for either argument to clear that stored
/// selection.
pub fn update_workspace_marker_groups(
    workspace_path: &Path,
    include_groups: Option<&str>,
    exclude_groups: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let marker_path = workspace_path.join(WORKSPACE_MARKER_FILE);
    let content = fs::read_to_string(&marker_path)?;
    let mut marker: WorkspaceMarker = noyalib::from_str(&content)?;
    marker.include_groups = include_groups.map(|s| s.to_string());
    marker.exclude_groups = exclude_groups.map(|s| s.to_string());
    fs::write(&marker_path, noyalib::to_string(&marker)?)?;
    Ok(())
}

/// Record that CIM generated `.envrc`, so later updates may safely refresh it
/// when interpreter policy changes.
pub fn mark_direnv_file_managed(workspace_path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let marker_path = workspace_path.join(WORKSPACE_MARKER_FILE);
    let content = fs::read_to_string(&marker_path)?;
    let mut marker: WorkspaceMarker = noyalib::from_str(&content)?;
    marker.direnv_file_managed = Some(true);
    fs::write(&marker_path, noyalib::to_string(&marker)?)?;
    Ok(())
}

/// Return whether `.envrc` is owned by CIM and can be regenerated.
pub fn workspace_marker_manages_direnv(
    workspace_path: &Path,
) -> Result<bool, Box<dyn std::error::Error>> {
    Ok(workspace_marker_direnv_ownership(workspace_path)? == Some(true))
}

/// Return the explicit `.envrc` ownership state from the workspace marker.
///
/// `None` distinguishes markers written before CIM tracked file ownership from
/// an explicit user-managed state.
pub fn workspace_marker_direnv_ownership(
    workspace_path: &Path,
) -> Result<Option<bool>, Box<dyn std::error::Error>> {
    let content = fs::read_to_string(workspace_path.join(WORKSPACE_MARKER_FILE))?;
    let marker: WorkspaceMarker = noyalib::from_str(&content)?;
    Ok(marker.direnv_file_managed)
}

/// Recursively copy all files and directories from src to dst
pub fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), Box<dyn std::error::Error>> {
    // Create destination directory if it doesn't exist
    if !dst.exists() {
        fs::create_dir_all(dst)?;
    }

    // Iterate over directory entries
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let file_name = entry.file_name();
        let dest_path = dst.join(&file_name);

        if path.is_dir() {
            // Recursively copy subdirectories
            copy_dir_recursive(&path, &dest_path)?;
        } else {
            // Copy files
            fs::copy(&path, &dest_path)?;
        }
    }

    Ok(())
}

/// Clone `git_source` into `dest`, shallow when no `version` is requested and
/// the source is a URL (local paths and version checkouts get a full clone,
/// since a shallow clone can't check out arbitrary branches/tags).
fn clone_target_repo(
    git_source: &str,
    version: Option<&str>,
    dest: &Path,
) -> Result<(), anyhow::Error> {
    let clone_result = if version.is_some() {
        // For version checkout, we need full history to access branches/tags
        git_operations::clone_repo(git_source, dest, None)?
    } else if is_git_url(git_source) {
        // For main branch of a git URL (including file:// and ssh://), use
        // a shallow clone. git ignores --depth for plain local paths (e.g.
        // a bare repo given by path), so those take the full-clone branch.
        git_operations::clone_repo_shallow(git_source, dest, 1)?
    } else {
        // For local repos without version, still do full clone since shallow clone of local repos is not very useful
        git_operations::clone_repo(git_source, dest, None)?
    };

    if !clone_result.is_success() {
        return Err(anyhow::anyhow!("Git clone failed: {}", clone_result.stderr));
    }
    Ok(())
}

/// Checkout `version` in the repo at `repo_path`, if one was requested.
fn checkout_version_if_requested(
    repo_path: &Path,
    version: Option<&str>,
) -> Result<(), anyhow::Error> {
    let Some(v) = version else {
        return Ok(());
    };

    let checkout_result = git_operations::checkout(repo_path, v)?;
    if !checkout_result.is_success() {
        return Err(anyhow::anyhow!(
            "Git checkout of version '{}' failed: {}",
            v,
            checkout_result.stderr
        ));
    }
    Ok(())
}

/// Prepare the directory the target's files will be extracted into: either a
/// fresh subdirectory of the caller-provided `persistent_dir`, or a brand-new
/// tempdir when none was given. Returns the extraction path and, for the
/// tempdir case, the `TempDir` guard the caller must keep alive.
fn prepare_extraction_dir(
    persistent_dir: Option<&Path>,
    target: &str,
) -> Result<(PathBuf, Option<tempfile::TempDir>), anyhow::Error> {
    let Some(persist_dir) = persistent_dir else {
        // Create a persistent temporary directory for init command
        let persistent_temp_dir = tempfile::tempdir()
            .map_err(|e| anyhow::anyhow!("Failed to create persistent temp directory: {}", e))?;
        let persistent_path = persistent_temp_dir.path().to_path_buf();
        return Ok((persistent_path, Some(persistent_temp_dir)));
    };

    // Use provided persistent directory
    let target_extract_dir = persist_dir.join(target);
    if target_extract_dir.exists() {
        // Clean up existing directory
        fs::remove_dir_all(&target_extract_dir).map_err(|e| {
            anyhow::anyhow!(
                "Failed to remove existing directory {}: {}",
                target_extract_dir.display(),
                e
            )
        })?;
    }
    fs::create_dir_all(&target_extract_dir).map_err(|e| {
        anyhow::anyhow!(
            "Failed to create directory {}: {}",
            target_extract_dir.display(),
            e
        )
    })?;
    Ok((target_extract_dir, None))
}

/// Resolve target config from git repository with optional version checkout
///
/// # Arguments
///
/// * `git_source` - Git repository URL or local path
/// * `target` - Target name to extract
/// * `version` - Optional version (branch/tag) to checkout
/// * `selection` - How to locate the sdk.yml inside the repository
/// * `persistent_dir` - Optional directory to extract files to. If None, uses tempfile with mem::forget
///
/// When `persistent_dir` is Some, files are extracted there and caller is responsible for cleanup.
/// When `persistent_dir` is None, uses tempfile and mem::forget to keep files alive for process lifetime.
pub fn resolve_target_config_from_git(
    git_source: &str,
    target: &str,
    version: Option<&str>,
    selection: ManifestSelection<'_>,
    persistent_dir: Option<&Path>,
) -> Result<ResolvedManifest, anyhow::Error> {
    // Create a temporary directory for clone
    let temp_dir = tempfile::tempdir()
        .map_err(|e| anyhow::anyhow!("Failed to create temp directory: {}", e))?;
    let temp_path = temp_dir.path();

    clone_target_repo(git_source, version, temp_path)?;
    checkout_version_if_requested(temp_path, version)?;

    let manifest_path =
        resolve_manifest_path(temp_path, target, selection).map_err(|e| match version {
            Some(v) => anyhow::anyhow!("{} (at version '{}')", e, v),
            None => e,
        })?;
    let manifest_dir = temp_path.join(&manifest_path);
    let manifest_dir = manifest_dir.parent().ok_or_else(|| {
        anyhow::anyhow!(
            "Manifest path has no parent directory: {}",
            manifest_path.display()
        )
    })?;
    // A manifest at the repository root makes the whole clone the source of
    // the copy below; its git metadata is not part of the target.
    if manifest_dir == temp_path {
        fs::remove_dir_all(temp_path.join(".git"))
            .map_err(|e| anyhow::anyhow!("Failed to remove clone metadata: {}", e))?;
    }

    // Extract to persistent directory or create a temporary one
    let (extraction_path, temp_dir_keeper) = prepare_extraction_dir(persistent_dir, target)?;

    // Recursively copy all files and directories from target directory to extraction path
    // This ensures that any files referenced in copy_files are available, including
    // files in subdirectories like patches/qemu/*.patch
    copy_dir_recursive(manifest_dir, &extraction_path)
        .map_err(|e| anyhow::anyhow!("Failed to copy target directory contents: {}", e))?;

    let persistent_config = extraction_path.join(SDK_CONFIG_FILE);

    // If using tempfile, keep the directory alive by forgetting it (init command behavior)
    if let Some(temp_keeper) = temp_dir_keeper {
        std::mem::forget(temp_keeper);
    }

    Ok(ResolvedManifest {
        config_path: persistent_config,
        manifest_path,
    })
}

/// A manifest copied out of a source repository for workspace initialization.
#[derive(Debug)]
pub struct ResolvedManifest {
    pub config_path: PathBuf,
    pub manifest_path: PathBuf,
}

/// Resolve the config_source_dir from the workspace marker
///
/// If the config_source_dir is a git source (URL, `file://`, bare repo, or a
/// local checkout recorded together with a version), re-clones the repo at the
/// recorded version into a fresh TempDir and returns that target directory.
/// Returns the directory path and the TempDir (if created) to keep it alive
pub fn resolve_config_source_dir_from_marker(
    workspace_path: &Path,
    config_path: &Path,
) -> (PathBuf, Option<tempfile::TempDir>) {
    let marker_path = workspace_path.join(WORKSPACE_MARKER_FILE);
    if !marker_path.exists() {
        return (workspace_path.to_path_buf(), None);
    }

    let content = match fs::read_to_string(&marker_path) {
        Ok(c) => c,
        Err(_) => return (workspace_path.to_path_buf(), None),
    };

    let marker = match noyalib::from_str::<WorkspaceMarker>(&content) {
        Ok(m) => m,
        Err(_) => return (workspace_path.to_path_buf(), None),
    };

    if let Some(ref source_dir_str) = marker.config_source_dir {
        let version = if marker.target_version == "latest" {
            None
        } else {
            Some(marker.target_version.as_str())
        };
        // A local non-bare checkout used with `cim init -v` is recorded as
        // its repository root; the target was read from the committed tree
        // at that version, not from the live working tree, so it has to be
        // fetched through git again like any other git source.
        let local_checkout_at_version =
            version.is_some() && Path::new(source_dir_str).join(".git").exists();
        if is_git_source(source_dir_str) || local_checkout_at_version {
            // Git source (remote URL, file://, bare repo, or a local
            // checkout at a version): re-clone to a fresh temp dir
            let temp_dir = match tempfile::tempdir() {
                Ok(d) => d,
                Err(_) => return (workspace_path.to_path_buf(), None),
            };
            match resolve_target_config_from_git(
                source_dir_str,
                &marker.target,
                version,
                marker
                    .manifest_path
                    .as_deref()
                    .map_or(ManifestSelection::TargetsLayout, |path| {
                        ManifestSelection::Explicit(Path::new(path))
                    }),
                Some(temp_dir.path()),
            ) {
                Ok(manifest) => {
                    let dir = manifest
                        .config_path
                        .parent()
                        .unwrap_or(temp_dir.path())
                        .to_path_buf();
                    return (dir, Some(temp_dir));
                }
                Err(e) => {
                    messages::error(&format!("Failed to fetch remote source for sync: {}", e));
                    return (workspace_path.to_path_buf(), None);
                }
            }
        } else {
            // Local path: use if it exists
            let p = PathBuf::from(source_dir_str);
            if p.exists() {
                if let Some(manifest_path) = &marker.manifest_path {
                    let manifest = p.join(manifest_path);
                    if manifest.is_file() {
                        let dir = manifest.parent().unwrap_or(&p).to_path_buf();
                        return (dir, None);
                    }
                    messages::error(&format!(
                        "Manifest {} recorded in {} no longer exists",
                        manifest_path,
                        p.display()
                    ));
                    return (workspace_path.to_path_buf(), None);
                }
                return (p, None);
            }
        }
    }

    // Fall back to canonicalized config path parent
    config_path
        .canonicalize()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .map(|p| (p, None))
        .unwrap_or_else(|| (workspace_path.to_path_buf(), None))
}

/// Get workspace root and validate it's a proper workspace
pub fn get_current_workspace() -> Result<PathBuf, String> {
    find_workspace_root().ok_or_else(|| {
        "Not in a workspace. Run 'cim init' first to create a workspace.".to_string()
    })
}

/// Resolve the current workspace and verify that sdk.yml exists.
///
/// Returns the workspace path and the config file path. This is a convenience
/// function that combines the common pattern of getting the workspace, constructing
/// the config path, and checking that it exists.
pub fn require_workspace_config() -> Result<(PathBuf, PathBuf), String> {
    let workspace_path = get_current_workspace()?;
    let config_path = workspace_path.join(SDK_CONFIG_FILE);
    if !config_path.exists() {
        return Err(format!(
            "sdk.yml not found in workspace root: {}. \
             The workspace may be corrupted. Try running 'cim init' to reinitialize.",
            workspace_path.display()
        ));
    }
    Ok((workspace_path, config_path))
}

/// Check if a string represents a URL (http://, https://, or git@ SSH)
pub fn is_url(input: &str) -> bool {
    input.starts_with("http://") || input.starts_with("https://") || input.starts_with("git@")
}

/// Check if a manifest source string must be accessed through git (cloned or
/// queried with `git ls-remote`) rather than read as a local directory.
///
/// This is a superset of [`is_url`] meant only for classifying *manifest
/// sources* (`--source`, `default_source`, `extends.source`, the
/// `.workspace` marker's `config_source_dir`). It additionally accepts:
///
/// - `file://` and `ssh://` git URLs, and
/// - a local path to a bare git repository (a directory with a `HEAD` file
///   and an `objects/` directory but no `targets/` working tree).
///
/// [`is_url`] deliberately stays narrower, because it also decides whether a
/// `copy_files` source is downloaded over HTTP, where `file://` must not be
/// handed to the HTTP client.
pub fn is_git_source(input: &str) -> bool {
    is_git_url(input) || is_bare_git_repo(Path::new(input))
}

/// True for strings git understands as a repository URL: everything
/// [`is_url`] accepts plus the `file://` and `ssh://` schemes and any
/// scp-like `[user@]host:path` address (see [`is_scp_like`]).
fn is_git_url(input: &str) -> bool {
    is_url(input)
        || input.starts_with("file://")
        || input.starts_with("ssh://")
        || is_scp_like(input)
}

/// True for an scp-like SSH address such as `user@host:path`,
/// `host:org/repo.git` or an ssh-config alias `alias:org/repo`.
///
/// Follows git's own rule (`url_is_local_not_ssh()` in git's `connect.c`):
/// the string is scp-like when it contains a `:` and no `/` comes before the
/// first `:`. In addition:
///
/// - a single-letter host is a Windows drive (`C:\x`, `C:/x`), not a host,
/// - an empty host or empty path (`:foo`, `host:`) is not an address, and
/// - a string naming an existing local path stays local, so a directory
///   literally called `host:dir` is still read in place.
fn is_scp_like(input: &str) -> bool {
    let Some((host, path)) = input.split_once(':') else {
        return false;
    };
    if host.is_empty() || path.is_empty() || host.contains('/') || host.contains('\\') {
        return false;
    }
    if host.len() == 1 && host.chars().all(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    !Path::new(input).exists()
}

/// True when `path` looks like a bare git repository: it has a `HEAD` file
/// and an `objects/` directory, and no `targets/` directory (which would make
/// it a usable manifest working tree instead).
fn is_bare_git_repo(path: &Path) -> bool {
    path.join("HEAD").is_file() && path.join("objects").is_dir() && !path.join("targets").exists()
}

/// Expand environment variables in a path string
///
/// This function expands environment variables in path strings.
/// It supports Unix-style $VAR and ${VAR}, Windows-style %VAR%, and tilde (~) expansion.
/// If an environment variable is not found, it leaves the variable reference unchanged.
/// `$$` is Make's escape for a literal `$`, so `$$VAR` and `$${VAR}` are left
/// unchanged too.
///
/// # Examples
///
/// ```text
/// // Unix style (HOME=/Users/alice):
/// expand_env_vars("$HOME/workspace") => "/Users/alice/workspace"
/// expand_env_vars("${HOME}/tmp/mirror") => "/Users/alice/tmp/mirror"
/// expand_env_vars("~/workspace") => "/Users/alice/workspace"
/// expand_env_vars("$$HOME/bin") => "$$HOME/bin"
///
/// // Windows style (USERPROFILE=C:\Users\alice):
/// expand_env_vars("%USERPROFILE%\\workspace") => "C:\\Users\\alice\\workspace"
/// expand_env_vars("%HOME%/workspace") => "C:\\Users\\alice/workspace"
/// ```
pub fn expand_env_vars(path: &str) -> String {
    expand_env_vars_with_overrides(path, &std::collections::HashMap::new())
}

/// Expand environment variables in a path string, with caller-supplied overrides.
///
/// Overrides are checked before the process environment. This allows callers to
/// inject context-specific variables (e.g. PWD, WORKSPACE) that shadow any
/// real environment variable with the same name.
///
/// Supports Unix-style `$VAR` and `${VAR}`, Windows-style `%VAR%`, and tilde
/// (`~`) expansion.  Unknown variables are left unchanged, and so are `$$VAR`
/// and `$${VAR}`, since `$$` is Make's escape for a literal `$`.
pub fn expand_env_vars_with_overrides(
    path: &str,
    overrides: &std::collections::HashMap<&str, &str>,
) -> String {
    let mut result = path.to_string();

    /// Resolve a variable name: check overrides first, then env, with HOME fallback.
    fn resolve_var(
        name: &str,
        overrides: &std::collections::HashMap<&str, &str>,
    ) -> Option<String> {
        if let Some(&val) = overrides.get(name) {
            return Some(val.to_string());
        }
        if name == "HOME" {
            env::var("HOME").or_else(|_| env::var("USERPROFILE")).ok()
        } else {
            env::var(name).ok()
        }
    }

    // Handle tilde expansion first
    if result.starts_with("~/") || result == "~" {
        if let Some(home) = resolve_var("HOME", overrides) {
            if result == "~" {
                result = home;
            } else {
                // Use PathBuf to handle path separators correctly across platforms
                let rest_of_path = &result[2..]; // Skip "~/"
                result = PathBuf::from(home)
                    .join(rest_of_path)
                    .to_string_lossy()
                    .to_string();
            }
        }
    }

    // Handle Windows %VAR% syntax
    while let Some(start) = result.find('%') {
        if let Some(end) = result[start + 1..].find('%') {
            let var_name = &result[start + 1..start + 1 + end].to_string();
            if let Some(value) = resolve_var(var_name, overrides) {
                result.replace_range(start..start + end + 2, &value);
            } else {
                // If variable not found, break to avoid infinite loop
                break;
            }
        } else {
            break;
        }
    }

    // Handle ${VAR} syntax
    let mut search_from = 0;
    while let Some(rel) = result[search_from..].find("${") {
        let start = search_from + rel;
        // An even run of `$` ending here means this `$` is the second half
        // of a `$$` escape, so `$${VAR}` stays as is.
        let dollars = result[..=start]
            .bytes()
            .rev()
            .take_while(|&b| b == b'$')
            .count();
        if dollars % 2 == 0 {
            search_from = start + 1;
            continue;
        }
        search_from = start;
        if let Some(end) = result[start..].find('}') {
            let var_name = &result[start + 2..start + end].to_string();
            if let Some(value) = resolve_var(var_name, overrides) {
                result.replace_range(start..start + end + 1, &value);
            } else {
                // If variable not found, break to avoid infinite loop
                break;
            }
        } else {
            break;
        }
    }

    // Handle $VAR syntax (without braces)
    let mut chars: Vec<char> = result.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        if chars[i] == '$' && chars.get(i + 1) == Some(&'$') {
            // `$$` escape: keep both, so `$$VAR` is not expanded.
            i += 2;
        } else if chars[i] == '$' && i + 1 < chars.len() {
            // Find the end of the variable name
            let var_start = i + 1;
            let mut var_end = var_start;

            while var_end < chars.len()
                && (chars[var_end].is_alphanumeric() || chars[var_end] == '_')
            {
                var_end += 1;
            }

            if var_end > var_start {
                let var_name: String = chars[var_start..var_end].iter().collect();
                if let Some(value) = resolve_var(&var_name, overrides) {
                    // Replace $VAR with the actual value
                    let replacement: Vec<char> = value.chars().collect();
                    chars.splice(i..var_end, replacement);
                    i += value.len();
                } else {
                    i = var_end;
                }
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }

    chars.into_iter().collect()
}

/// Return `true` if `s` contains a `$` reference that neither cim nor Make
/// can make sense of.
///
/// This runs on manifest `variables:` values *after* host env expansion,
/// and those values end up verbatim (modulo `${{ VAR }}` → `$(VAR)`) on the
/// right-hand side of a `VAR ?= value` line in the generated Makefile. The
/// following are therefore **not** unresolved:
///
/// - `${{ VAR }}` manifest-variable references, which Makefile generation
///   converts to `$(VAR)` Make references.
/// - `$(NAME)` / `$(func args)` Make references and function calls (with
///   balanced parentheses). cim never expands these; Make does at build
///   time. Their contents are still checked, so `$(dir $UNSET)` is flagged.
/// - `$$`, Make's escape for a literal `$`.
///
/// Everything else is flagged:
///
/// - `$VAR` / `${VAR}` host env var references that [`expand_env_vars`]
///   could not resolve because the variable is unset (the user meant a
///   host variable that is missing).
/// - A `${{` with no closing `}}`, or an empty `${{ }}`.
/// - A `$(` with no matching `)`, or a trailing / otherwise stray `$`.
///
/// # Examples
///
/// ```
/// use dsdk_cli::workspace::has_unresolved_env_var_refs;
///
/// assert!(!has_unresolved_env_var_refs("https://example.com"));
/// assert!(!has_unresolved_env_var_refs("${{ WORKSPACE }}/bin"));
/// assert!(!has_unresolved_env_var_refs("${{ A }}/${{ B }}"));
/// assert!(!has_unresolved_env_var_refs("-j$$(nproc)"));
/// assert!(!has_unresolved_env_var_refs("${{ WORKSPACE }}/release/$(CUSTOMER)"));
/// assert!(has_unresolved_env_var_refs("$UNSET_HOST_VAR/path"));
/// assert!(has_unresolved_env_var_refs("${{ WORKSPACE }}/$UNSET"));
/// assert!(has_unresolved_env_var_refs("${{ WORKSPACE"));
/// ```
pub fn has_unresolved_env_var_refs(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            i += 1;
            continue;
        }
        match bytes.get(i + 1) {
            // `$$` is Make's escape for a literal `$`.
            Some(b'$') => {
                i += 2;
            }
            // `${{ VAR }}` manifest-variable reference.
            Some(b'{') if bytes.get(i + 2) == Some(&b'{') => match s[i + 3..].find("}}") {
                Some(rel) if !s[i + 3..i + 3 + rel].trim().is_empty() => {
                    i = i + 3 + rel + 2;
                }
                // Unterminated or empty: cim cannot turn it into `$(VAR)`.
                _ => return true,
            },
            // `$(...)` Make variable reference or function call.
            Some(b'(') => {
                let open = i + 2;
                let mut depth = 1usize;
                let mut j = open;
                while j < bytes.len() && depth > 0 {
                    match bytes[j] {
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                if depth > 0 {
                    // No matching `)`.
                    return true;
                }
                // `j` is one past the matching `)`.
                if has_unresolved_env_var_refs(&s[open..j - 1]) {
                    return true;
                }
                i = j;
            }
            // `$VAR`, `${VAR}` left unexpanded by `expand_env_vars`, or a
            // stray `$`.
            _ => return true,
        }
    }
    false
}

/// Return the name of the first unresolved `$VAR`/`${VAR}` host env var
/// reference in `s` (skipping `${{ … }}` manifest-variable references),
/// or `None` if there isn't one.
///
/// This is a sibling of [`has_unresolved_env_var_refs`] for callers that
/// need to name the specific missing variable in an error message (e.g.
/// `copy_files:` `headers`/`basic_auth`). It is kept separate rather than
/// having `has_unresolved_env_var_refs` delegate to it: that function
/// treats any bare `$` as unresolved even when nothing alphanumeric
/// follows it, a case this function can't name and would otherwise miss.
///
/// # Examples
///
/// ```
/// use dsdk_cli::workspace::find_unresolved_env_var_name;
///
/// assert_eq!(find_unresolved_env_var_name("https://example.com"), None);
/// assert_eq!(find_unresolved_env_var_name("${{ WORKSPACE }}/bin"), None);
/// assert_eq!(find_unresolved_env_var_name("$$UNSET_VAR/path"), None);
/// assert_eq!(
///     find_unresolved_env_var_name("$UNSET_HOST_VAR/path"),
///     Some("UNSET_HOST_VAR".to_string())
/// );
/// assert_eq!(
///     find_unresolved_env_var_name("${UNSET_VAR}/path"),
///     Some("UNSET_VAR".to_string())
/// );
/// ```
pub fn find_unresolved_env_var_name(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            // Skip a `$$` escape, so `$$VAR` is not reported.
            if bytes.get(i + 1) == Some(&b'$') {
                i += 2;
                continue;
            }
            // Skip a `${{ … }}` manifest-variable reference entirely.
            if bytes.get(i + 1) == Some(&b'{') && bytes.get(i + 2) == Some(&b'{') {
                if let Some(rel) = s[i + 3..].find("}}") {
                    i = i + 3 + rel + 2;
                    continue;
                }
            }
            // `${VAR}` form.
            if bytes.get(i + 1) == Some(&b'{') {
                if let Some(rel) = s[i + 2..].find('}') {
                    return Some(s[i + 2..i + 2 + rel].to_string());
                }
            }
            // `$VAR` form.
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            if end > start {
                return Some(s[start..end].to_string());
            }
        }
        i += 1;
    }
    None
}

/// Resolve manifest variable values by expanding host env vars within them.
///
/// Each value in the raw map is passed through [`expand_env_vars`]. If a value
/// still contains a reference that [`has_unresolved_env_var_refs`] considers
/// unresolved (typically an unset host env var such as `$FOO` / `${FOO}`), a
/// warning is logged so the user knows the variable is unresolved.
///
/// `${{ VAR }}` patterns are left in place intentionally: Makefile generation
/// will convert them to `$(VAR)` Make references at a later stage. Make
/// references such as `$(CUSTOMER)` are likewise passed through untouched
/// and do not warn, since Make resolves them at build time.
///
/// # Example
///
/// ```text
/// variables:
///   DOCKER_DEFAULT_PLATFORM: $HOST_DEFAULT_PLATFORM    # resolved from env
///   SDK_BASE_URL: https://example.com/sdk               # literal
///   TOOLCHAIN_PATH: ${{ WORKSPACE }}/toolchains/bin    # passed to Make
///   RELEASE_DIR: ${{ WORKSPACE }}/release/$(CUSTOMER)  # Make ref, no warning
/// ```
pub fn resolve_variables(
    raw: &std::collections::HashMap<String, String>,
) -> std::collections::HashMap<String, String> {
    raw.iter()
        .map(|(key, value)| {
            let resolved = expand_env_vars(value);
            if has_unresolved_env_var_refs(&resolved) {
                messages::info(&format!(
                    "Warning: manifest variable '{}' has an unresolved reference in value: '{}'",
                    key, resolved
                ));
            }
            (key.clone(), resolved)
        })
        .collect()
}

/// Convert a git entry name to its `_DIR` variable name.
///
/// Rules:
/// - Take the last path component (e.g., "zephyrproject/zephyr" -> "zephyr")
/// - Uppercase the result
/// - Replace hyphens and dots with underscores
/// - Append `_DIR`
///
/// # Examples
///
/// ```
/// use dsdk_cli::workspace::git_name_to_dir_var;
///
/// assert_eq!(git_name_to_dir_var("u-boot"), "U_BOOT_DIR");
/// assert_eq!(git_name_to_dir_var("linux-stable"), "LINUX_STABLE_DIR");
/// assert_eq!(git_name_to_dir_var("zephyrproject/zephyr"), "ZEPHYR_DIR");
/// ```
pub fn git_name_to_dir_var(name: &str) -> String {
    let component = name.rsplit('/').next().unwrap_or(name);
    let upper = component.to_uppercase();
    let sanitized = upper.replace(['-', '.'], "_");
    format!("{}_DIR", sanitized)
}

/// Check whether `venv_dir` holds a fully-created, usable Python virtual
/// environment: the directory exists *and* its interpreter binary
/// (`bin/python3` / `Scripts\python.exe`) is present.
///
/// This is the single source of truth for "does a venv exist" across cim.
/// A bare `Path::exists()` on the venv directory alone is not sufficient: a
/// venv can be half-built (e.g. an interrupted `ensurepip`/`uv venv --seed`
/// step) or have a dangling interpreter symlink (e.g. after a system Python
/// upgrade/removal, since venvs are created without `--copies`) while its
/// directory still exists on disk. Checks that only look at the directory
/// silently treat such a broken venv as "already installed".
///
/// # Examples
///
/// ```
/// use std::path::Path;
/// use dsdk_cli::workspace::venv_dir_is_functional;
///
/// // A nonexistent directory is never a functional venv.
/// assert!(!venv_dir_is_functional(Path::new("/nonexistent/.venv")));
/// ```
pub fn venv_dir_is_functional(venv_dir: &Path) -> bool {
    let python_exe = if cfg!(windows) {
        venv_dir.join("Scripts").join("python.exe")
    } else {
        venv_dir.join("bin").join("python3")
    };
    venv_dir.exists() && python_exe.exists()
}

/// Actually execute `venv_dir`'s python interpreter to confirm it runs,
/// rather than just checking that the interpreter file exists.
///
/// [`venv_dir_is_functional`] is deliberately cheap (used on every hot-path
/// reuse decision) and only checks for the interpreter file's presence,
/// which misses some real breakage: a dangling interpreter symlink, a
/// `pyvenv.cfg` pointing at a python that's since been upgraded/removed, or
/// a corrupted install that still has the right files on disk but can't
/// actually start. This deeper check is only meant for the `cim install pip
/// --repair` path, where the extra cost of spawning the interpreter is
/// acceptable.
pub fn venv_is_deeply_functional(venv_dir: &Path) -> bool {
    if !venv_dir_is_functional(venv_dir) {
        return false;
    }
    let python_exe = if cfg!(windows) {
        venv_dir.join("Scripts").join("python.exe")
    } else {
        venv_dir.join("bin").join("python3")
    };
    std::process::Command::new(&python_exe)
        .args(["-c", "import sys"])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// If `venv_dir`'s `pyvenv.cfg` declares a `home = ` python installation that
/// no longer exists on disk (the common "system python got
/// upgraded/removed/moved" breakage), return that stale path. Returns `None`
/// if the venv is fine, has no `pyvenv.cfg`, or the file can't be parsed --
/// callers should fall back to [`venv_is_deeply_functional`] either way.
pub fn pyvenv_cfg_stale_home(venv_dir: &Path) -> Option<PathBuf> {
    let contents = fs::read_to_string(venv_dir.join("pyvenv.cfg")).ok()?;
    for line in contents.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "home" {
            continue;
        }
        let home = PathBuf::from(value.trim());
        return if home.exists() { None } else { Some(home) };
    }
    None
}

/// Per-git Python virtual environment path: `<workspace>/.cim/<git-name>/.venv`.
///
/// Each git entry that declares `python-deps` gets its own isolated venv so
/// that repositories needing conflicting versions of the same package can
/// coexist in one workspace. The full git `name` (including any `/`) is used
/// for the path so that nested names like `zephyrproject/zephyr` map to a
/// stable, collision-free location.
///
/// # Examples
///
/// ```
/// use std::path::Path;
/// use dsdk_cli::workspace::git_venv_path;
///
/// let ws = Path::new("/ws");
/// assert_eq!(git_venv_path(ws, "u-boot"), Path::new("/ws/.cim/u-boot/.venv"));
/// assert_eq!(
///     git_venv_path(ws, "zephyrproject/zephyr"),
///     Path::new("/ws/.cim/zephyrproject/zephyr/.venv")
/// );
/// ```
pub fn git_venv_path(workspace: &Path, git_name: &str) -> PathBuf {
    workspace.join(".cim").join(git_name).join(".venv")
}

/// Convert a git entry name to its `_VENV` variable name.
///
/// Uses the same rules as [`git_name_to_dir_var`] (last path component,
/// uppercased, hyphens and dots replaced with underscores) but appends
/// `_VENV`. This variable points at [`git_venv_path`] and is emitted into the
/// generated Makefile so `.mk` fragments can activate the right venv with
/// `. $(ZEPHYR_VENV)/bin/activate`.
///
/// # Examples
///
/// ```
/// use dsdk_cli::workspace::git_name_to_venv_var;
///
/// assert_eq!(git_name_to_venv_var("u-boot"), "U_BOOT_VENV");
/// assert_eq!(git_name_to_venv_var("linux-stable"), "LINUX_STABLE_VENV");
/// assert_eq!(git_name_to_venv_var("zephyrproject/zephyr"), "ZEPHYR_VENV");
/// ```
pub fn git_name_to_venv_var(name: &str) -> String {
    let component = name.rsplit('/').next().unwrap_or(name);
    let upper = component.to_uppercase();
    let sanitized = upper.replace(['-', '.'], "_");
    format!("{}_VENV", sanitized)
}

/// Generate auto-derived `_DIR` variables from git entries.
///
/// Returns a map of variable names (e.g., `U_BOOT_DIR`) to their raw values
/// (e.g., `${{ WORKSPACE }}/u-boot`). The values use the `${{ WORKSPACE }}`
/// placeholder so they can be expanded by [`expand_manifest_vars`] or rendered
/// into Make syntax by `render_command_for_makefile`.
///
/// User-defined variables (from the `variables:` section) take precedence:
/// if a user already defines `U_BOOT_DIR`, the auto-generated one is skipped.
///
/// Returns `Err` with a descriptive message if two git entries produce the
/// same variable name (a naming conflict).
pub fn generate_git_dir_vars(
    gits: &[config::GitConfig],
    user_vars: Option<&std::collections::HashMap<String, String>>,
) -> Result<std::collections::HashMap<String, String>, String> {
    let mut dir_vars: std::collections::HashMap<String, String> = std::collections::HashMap::new();

    for git in gits {
        let var_name = git_name_to_dir_var(&git.name);

        if let Some(uv) = user_vars {
            if uv.contains_key(&var_name) {
                continue;
            }
        }

        if let Some(existing_value) = dir_vars.get(&var_name) {
            let existing_name = existing_value
                .strip_prefix("${{ WORKSPACE }}/")
                .unwrap_or(existing_value);
            return Err(format!(
                "Git name conflict: '{}' and '{}' both produce variable '{}'. \
                 Resolve by adding an explicit entry in the 'variables:' section.",
                existing_name, git.name, var_name
            ));
        }

        let value = format!("${{{{ WORKSPACE }}}}/{}", git.name);
        dir_vars.insert(var_name, value);
    }

    Ok(dir_vars)
}

/// Generate auto-derived `_VENV` variables for git entries that declare
/// `python-deps`.
///
/// Returns a map of variable names (e.g., `ZEPHYR_VENV`) to their raw values
/// (e.g., `${{ WORKSPACE }}/.cim/zephyrproject/zephyr/.venv`). These point at
/// the per-git virtual environment created by `cim install pip` so that
/// generated Makefile fragments can activate the right venv with
/// `. $(ZEPHYR_VENV)/bin/activate`.
///
/// Only gits with `python-deps` get a variable, to avoid cluttering the
/// Makefile with venvs that are never created. User-defined variables take
/// precedence, mirroring [`generate_git_dir_vars`]. Returns `Err` on a naming
/// conflict between two git entries.
pub fn generate_git_venv_vars(
    gits: &[config::GitConfig],
    user_vars: Option<&std::collections::HashMap<String, String>>,
) -> Result<std::collections::HashMap<String, String>, String> {
    let mut venv_vars: std::collections::HashMap<String, String> = std::collections::HashMap::new();

    for git in gits {
        if git.python_deps.is_none() {
            continue;
        }

        let var_name = git_name_to_venv_var(&git.name);

        if let Some(uv) = user_vars {
            if uv.contains_key(&var_name) {
                continue;
            }
        }

        if venv_vars.contains_key(&var_name) {
            return Err(format!(
                "Git name conflict: '{}' produces an already-used variable '{}'. \
                 Resolve by adding an explicit entry in the 'variables:' section.",
                git.name, var_name
            ));
        }

        let value = format!("${{{{ WORKSPACE }}}}/.cim/{}/.venv", git.name);
        venv_vars.insert(var_name, value);
    }

    Ok(venv_vars)
}

/// Expand `${{ VAR }}` manifest variable references in a string.
///
/// Looks up each `VAR` in the provided resolved variables map.  Unknown
/// variables are left as-is so that the caller can detect them or pass them
/// through to a later stage.
///
/// # Example
///
/// ```
/// use std::collections::HashMap;
/// use dsdk_cli::workspace::expand_manifest_vars;
///
/// let mut vars = HashMap::new();
/// vars.insert("PLATFORM".to_string(), "linux/amd64".to_string());
///
/// let result = expand_manifest_vars("DOCKER_DEFAULT_PLATFORM=${{ PLATFORM }}", &vars);
/// assert_eq!(result, "DOCKER_DEFAULT_PLATFORM=linux/amd64");
///
/// // Unknown variables are left unchanged
/// let result = expand_manifest_vars("path/${{ UNKNOWN }}/file", &vars);
/// assert_eq!(result, "path/${{ UNKNOWN }}/file");
/// ```
pub fn expand_manifest_vars(s: &str, vars: &std::collections::HashMap<String, String>) -> String {
    let mut result = s.to_string();
    // Repeatedly scan for ${{ ... }} patterns
    let mut search_start = 0;
    while let Some(open) = result[search_start..].find("${{") {
        let open_abs = search_start + open;
        let after_open = open_abs + 3; // skip "${{"
        if let Some(close_rel) = result[after_open..].find("}}") {
            let close_abs = after_open + close_rel;
            let var_name = result[after_open..close_abs].trim();
            if let Some(value) = vars.get(var_name) {
                // Substitute the entire "${{ VAR }}" token with the value
                let token_end = close_abs + 2; // skip "}}"
                result.replace_range(open_abs..token_end, value);
                // Next search from the insertion point so chained vars work
                search_start = open_abs + value.len();
            } else {
                // Unknown variable — skip past this token to avoid infinite loop
                search_start = after_open;
            }
        } else {
            break; // No closing "}}", stop searching
        }
    }
    result
}

/// Load an SDK config from a workspace, resolving `extends:` locally.
///
/// If the primary sdk.yml at `config_path` has no `extends:`, this behaves
/// exactly like `config::load_config`. Otherwise, it follows the chain of
/// `<target>-sdk.yml` files that `cim init` already copied into the
/// workspace's `.cim/target-overlays/` subfolder (no network access, no
/// source re-fetch — consistent with `cim update`'s existing "never
/// re-fetch from source" behavior), merging bottom-up via the overlay
/// engine (each level's own `overlay:` key against its base), and validates
/// dependency integrity once at the end.
pub fn load_config_with_extends(
    config_path: &Path,
) -> Result<config::SdkConfig, Box<dyn std::error::Error>> {
    let dir = config_path.parent().unwrap_or_else(|| Path::new("."));
    let primary = config::load_config(config_path)?;

    if primary.extends.is_none() {
        return Ok(primary);
    }

    let merged = resolve_local_extends_chain(dir, SDK_CONFIG_FILE, primary)?;
    crate::overlay::validate_dependencies(&merged)
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
    Ok(merged)
}

/// Write the effective Python pin where standard Python version managers can
/// discover it. CIM records ownership in the workspace marker so removing a
/// pin deletes only a file that CIM generated and preserves user-managed
/// `.python-version` files.
pub fn sync_python_version_file(
    workspace_path: &Path,
    python_version: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let marker_path = workspace_path.join(WORKSPACE_MARKER_FILE);
    let marker_content = fs::read_to_string(&marker_path)?;
    let mut marker: WorkspaceMarker = noyalib::from_str(&marker_content)?;
    let version_file = workspace_path.join(".python-version");
    let managed = marker.python_version_file_managed.unwrap_or(false);

    match python_version {
        Some(version) => {
            let normalized = version.trim();
            if version_file.exists() && !managed {
                let existing = fs::read_to_string(&version_file)?;
                if existing.trim() != normalized {
                    return Err(format!(
                        "{} already exists with Python '{}', but the manifest requires '{}'. \
                         Move or remove the user-managed file before running CIM.",
                        version_file.display(),
                        existing.trim(),
                        normalized
                    )
                    .into());
                }
                return Ok(());
            }

            let version_file_existed = version_file.exists();
            fs::write(&version_file, format!("{}\n", normalized))
                .map_err(|e| format!("Failed to write {}: {}", version_file.display(), e))?;
            marker.python_version_file_managed = Some(true);
            if let Err(e) = fs::write(&marker_path, noyalib::to_string(&marker)?) {
                if !version_file_existed {
                    let _ = fs::remove_file(&version_file);
                }
                return Err(e.into());
            }
        }
        None if managed => {
            if version_file.exists() {
                fs::remove_file(&version_file)
                    .map_err(|e| format!("Failed to remove {}: {}", version_file.display(), e))?;
            }
            marker.python_version_file_managed = None;
            fs::write(&marker_path, noyalib::to_string(&marker)?)?;
        }
        None => {}
    }

    Ok(())
}

/// Recursively resolve `extends:` for a single already-loaded config,
/// looking up ancestor files by naming convention under `dir`'s
/// `.cim/target-overlays/` subfolder.
fn resolve_local_extends_chain(
    dir: &Path,
    sdk_file_name: &str,
    derived: config::SdkConfig,
) -> Result<config::SdkConfig, Box<dyn std::error::Error>> {
    let Some(extends) = derived.extends.clone() else {
        return Ok(derived);
    };

    let overlays_dir = dir.join(OVERLAYS_DIR);
    let base_sdk_name = format!("{}-{}", extends.target, SDK_CONFIG_FILE);
    let base_sdk_path = overlays_dir.join(&base_sdk_name);
    if !base_sdk_path.exists() {
        return Err(format!(
            "extends: base target '{}' declared in {} but {} not found in {}. \
             Re-run 'cim init', or copy the file in manually.",
            extends.target,
            sdk_file_name,
            base_sdk_name,
            overlays_dir.display()
        )
        .into());
    }

    let base_derived = config::load_config(&base_sdk_path)?;
    let base_merged = resolve_local_extends_chain(dir, &base_sdk_name, base_derived)?;

    let overlay_config = derived.overlay.clone().unwrap_or_default();

    crate::overlay::apply_overlay(base_merged, derived, &overlay_config)
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })
}

/// Load SDK config from a path and apply user config overrides if available
///
/// This function encapsulates the common pattern of:
/// 1. Loading SDK config from sdk.yml
/// 2. Loading user config
/// 3. Applying user config overrides to SDK config
/// 4. Expanding environment variables in git repository URLs and manifest vars
///
/// # Arguments
///
/// * `config_path` - Path to the sdk.yml file
/// * `verbose` - Whether to print verbose output about config loading and overrides
///
/// # Returns
///
/// Result containing the SdkConfig with user overrides applied
pub fn load_config_with_user_overrides(
    config_path: &Path,
    verbose: bool,
) -> Result<config::SdkConfig, Box<dyn std::error::Error>> {
    // Load SDK config, resolving extends: locally if present
    let mut sdk_config = load_config_with_extends(config_path)?;

    // Load and apply user config overrides if present
    match config::UserConfig::load() {
        Ok(Some(user_config)) => {
            if verbose {
                messages::verbose(&format!(
                    "Loaded user config from {}",
                    config::UserConfig::default_path().display()
                ));
            }
            let override_count = user_config.apply_to_sdk_config(&mut sdk_config, verbose);
            if override_count > 0 && verbose {
                messages::verbose(&format!(
                    "Applied {} override(s) from user config",
                    override_count
                ));
            }
        }
        Ok(None) => {
            if verbose {
                messages::verbose("No user config found");
            }
        }
        Err(e) => {
            messages::info(&format!("Warning: Failed to load user config: {}", e));
        }
    }

    // Expand environment variables in git repository URLs
    for git in &mut sdk_config.gits {
        let expanded = expand_env_vars(&git.url);
        if expanded != git.url {
            if verbose {
                messages::verbose(&format!("Expanded git URL: {} -> {}", git.url, expanded));
            }
            git.url = expanded;
        }
    }

    // Expand manifest ${{ VAR }} variables in path/URL fields
    expand_manifest_vars_in_config(&mut sdk_config);

    Ok(sdk_config)
}

/// Expand `${{ VAR }}` manifest variables in all relevant fields of an SdkConfig.
///
/// Expands variables in git URLs, toolchain URLs/destinations/names, and
/// copy_files source/dest fields. The expansion context includes both
/// user-defined variables from the `variables:` section and auto-generated
/// `_DIR` variables derived from git entry names.
pub fn expand_manifest_vars_in_config(sdk_config: &mut config::SdkConfig) {
    let mut vars = if let Some(ref raw_vars) = sdk_config.variables {
        resolve_variables(raw_vars)
    } else {
        std::collections::HashMap::new()
    };

    // Merge auto-generated DIR vars (user-defined take precedence)
    if let Ok(dir_vars) = generate_git_dir_vars(&sdk_config.gits, sdk_config.variables.as_ref()) {
        for (k, v) in dir_vars {
            vars.entry(k).or_insert(v);
        }
    }

    if vars.is_empty() {
        return;
    }

    for git in &mut sdk_config.gits {
        git.url = expand_manifest_vars(&git.url, &vars);
    }

    if let Some(ref mut toolchains) = sdk_config.toolchains {
        for tc in toolchains.iter_mut() {
            if let Some(ref name) = tc.name.clone() {
                tc.name = Some(expand_manifest_vars(name, &vars));
            }
            tc.url = expand_manifest_vars(&tc.url.clone(), &vars);
            tc.destination = expand_manifest_vars(&tc.destination.clone(), &vars);
            if let Some(ref md) = tc.mirror_destination.clone() {
                tc.mirror_destination = Some(expand_manifest_vars(md, &vars));
            }
        }
    }

    if let Some(ref mut copy_files) = sdk_config.copy_files {
        for cf in copy_files.iter_mut() {
            cf.source = expand_manifest_vars(&cf.source.clone(), &vars);
            cf.dest = expand_manifest_vars(&cf.dest.clone(), &vars);
        }
    }
}

/// Resolve the effective mirror cache directory, highest priority first:
///
/// 1. `cli_override` — the `--mirror` flag passed to `init` / `update`.
/// 2. `mirror` under `[workspace]` in `~/.config/cim/config.toml` (the user config).
/// 3. The built-in default, `config::default_mirror()` (`$HOME/tmp/mirror`).
///
/// Environment variables (e.g. `$HOME`) in the chosen value are expanded.
pub fn resolve_mirror(cli_override: Option<&Path>) -> PathBuf {
    let raw = if let Some(cli) = cli_override {
        cli.to_path_buf()
    } else if let Ok(Some(user_config)) = config::UserConfig::load() {
        user_config
            .workspace
            .mirror
            .unwrap_or_else(config::default_mirror)
    } else {
        config::default_mirror()
    };

    PathBuf::from(expand_env_vars(&raw.to_string_lossy()))
}

/// Download a file from URL to a temporary location
pub fn download_config_from_url(url: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    messages::status(&format!("Downloading configuration from {}...", url));

    let response = reqwest::blocking::get(url)?;

    if !response.status().is_success() {
        return Err(format!(
            "HTTP error {}: {}",
            response.status(),
            response.status().canonical_reason().unwrap_or("Unknown")
        )
        .into());
    }

    let content = response.text()?;

    // Create a named temporary file that won't be deleted until the process ends
    let temp_file = tempfile::NamedTempFile::new()?;
    let temp_file_path = temp_file.path().to_path_buf();

    fs::write(&temp_file_path, content)?;

    // Keep the tempfile alive by forgetting it (it will be cleaned up when process exits)
    std::mem::forget(temp_file);

    Ok(temp_file_path)
}

/// Insert a YAML list entry at the end of a top-level section in a YAML document.
///
/// Preserves the original formatting and comments. The `section_key` should be a
/// top-level key (e.g., "gits"). The `entry` should be the pre-formatted YAML text
/// to insert (including any leading newline if desired).
///
/// Returns `Ok(modified_content)` or `Err(message)` if the section is not found.
pub fn insert_yaml_section_entry(
    content: &str,
    section_key: &str,
    entry: &str,
) -> Result<String, String> {
    let key_pattern = format!("{}:", section_key);
    let Some(section_pos) = content.find(&key_pattern) else {
        return Err(format!(
            "Could not find '{}:' section in YAML content",
            section_key
        ));
    };

    let line_end = content[section_pos..]
        .find('\n')
        .map(|pos| section_pos + pos)
        .unwrap_or(content.len());
    let section_line = &content[section_pos..line_end];

    // Handle empty array syntax (e.g., "gits: []")
    if section_line.contains("[]") {
        let replacement = format!("{}:{}", section_key, entry);
        return Ok(format!(
            "{}{}{}",
            &content[..section_pos],
            replacement,
            &content[line_end..]
        ));
    }

    // Find the end of the section by scanning line by line.
    // Only a real YAML key at column 0 (non-whitespace, non-comment) ends the section.
    let key_line_len = content[section_pos..]
        .find('\n')
        .map(|p| p + 1)
        .unwrap_or(content.len() - section_pos);

    let mut insert_pos = section_pos + key_line_len;
    let mut scan_pos = section_pos + key_line_len;

    while scan_pos < content.len() {
        let line_end = content[scan_pos..]
            .find('\n')
            .map(|p| scan_pos + p + 1)
            .unwrap_or(content.len());

        let line = &content[scan_pos..line_end];
        let first_byte = line.bytes().next();

        match first_byte {
            None | Some(b'\n') | Some(b'\r') => {
                // Empty line — skip
            }
            Some(b' ') | Some(b'\t') => {
                // Indented line → belongs to the current section; advance insert_pos
                insert_pos = line_end;
            }
            Some(b'#') => {
                // Comment line → skip; belongs to the next section
            }
            _ => {
                // Non-indented, non-comment line = start of the next YAML key
                break;
            }
        }
        scan_pos = line_end;
    }

    Ok(format!(
        "{}{}{}",
        &content[..insert_pos],
        entry,
        &content[insert_pos..]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    // Test helper function to create a temporary workspace
    fn create_test_workspace() -> (TempDir, PathBuf) {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let workspace_path = temp_dir.path().to_path_buf();
        (temp_dir, workspace_path)
    }

    fn create_test_workspace_marker(workspace_path: &Path) {
        let config_path = workspace_path.join(SDK_CONFIG_FILE);
        fs::write(&config_path, "gits: []\n").unwrap();
        create_workspace_marker(CreateWorkspaceMarkerParams {
            workspace_path,
            config_name: SDK_CONFIG_FILE,
            original_config_path: &config_path,
            mirror_path: Path::new("/tmp/test-mirror"),
            original_identifier: Some("test"),
            target_version: None,
            skip_mirror: false,
            source_path: None,
            manifest_path: None,
            match_pattern: None,
            include_group: None,
            exclude_group: None,
        })
        .unwrap();
    }

    #[test]
    fn test_discover_dependency_files_none_present() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        assert!(discover_dependency_files(&workspace_path, OS_DEPS_FILE).is_empty());
    }

    #[test]
    fn test_discover_dependency_files_bare_only() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        fs::write(workspace_path.join(OS_DEPS_FILE), "linux: {}\n").unwrap();

        let found = discover_dependency_files(&workspace_path, OS_DEPS_FILE);
        assert_eq!(found, vec![workspace_path.join(OS_DEPS_FILE)]);
    }

    #[test]
    fn test_discover_dependency_files_bare_and_ancestor() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        fs::write(workspace_path.join(OS_DEPS_FILE), "linux: {}\n").unwrap();
        let overlays_dir = workspace_path.join(OVERLAYS_DIR);
        fs::create_dir_all(&overlays_dir).unwrap();
        fs::write(
            overlays_dir.join("example-os-dependencies.yml"),
            "linux: {}\n",
        )
        .unwrap();
        // Unrelated file that happens to end with a similar suffix should
        // not be picked up.
        fs::write(overlays_dir.join("not-related.yml"), "linux: {}\n").unwrap();

        let found = discover_dependency_files(&workspace_path, OS_DEPS_FILE);
        assert_eq!(
            found,
            vec![
                workspace_path.join(OS_DEPS_FILE),
                overlays_dir.join("example-os-dependencies.yml"),
            ]
        );
    }

    #[test]
    fn test_discover_dependency_files_ancestor_only_no_bare() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let overlays_dir = workspace_path.join(OVERLAYS_DIR);
        fs::create_dir_all(&overlays_dir).unwrap();
        fs::write(
            overlays_dir.join("platform-sdk-python-dependencies.yml"),
            "profiles: {}\ndefault: docs\n",
        )
        .unwrap();

        let found = discover_dependency_files(&workspace_path, PYTHON_DEPS_FILE);
        assert_eq!(
            found,
            vec![overlays_dir.join("platform-sdk-python-dependencies.yml")]
        );
    }

    #[test]
    fn test_load_config_with_extends_reads_ancestor_from_overlays_dir() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        fs::write(
            workspace_path.join(SDK_CONFIG_FILE),
            "extends: base-sdk\ngits: []\n",
        )
        .unwrap();
        let overlays_dir = workspace_path.join(OVERLAYS_DIR);
        fs::create_dir_all(&overlays_dir).unwrap();
        fs::write(
            overlays_dir.join("base-sdk-sdk.yml"),
            "gits:\n  - name: base-repo\n    url: https://example.com/base.git\n    commit: main\n",
        )
        .unwrap();

        let config_path = workspace_path.join(SDK_CONFIG_FILE);
        let merged = load_config_with_extends(&config_path).expect("should resolve extends chain");
        assert_eq!(merged.gits.len(), 1);
        assert_eq!(merged.gits[0].name, "base-repo");
    }

    #[test]
    fn test_load_config_with_extends_missing_ancestor_mentions_overlays_dir() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        fs::write(
            workspace_path.join(SDK_CONFIG_FILE),
            "extends: base-sdk\ngits: []\n",
        )
        .unwrap();

        let config_path = workspace_path.join(SDK_CONFIG_FILE);
        let err = load_config_with_extends(&config_path).unwrap_err();
        assert!(err.to_string().contains(OVERLAYS_DIR));
    }

    #[test]
    fn test_workspace_marker_serialization() {
        let marker = WorkspaceMarker {
            workspace_version: "1".to_string(),
            created_at: "1234567890".to_string(),
            config_file: "sdk.yml".to_string(),
            target: "my-config.yml".to_string(),
            target_version: "v1.0.0".to_string(),
            config_sha256: "abcd1234567890".to_string(),
            mirror_path: "/tmp/mirror".to_string(),
            cim_version: "0.6.2".to_string(),
            cim_sha256: "909481f5438ec71ea6c44712bd62513ec71b02c3a149e8577b997743da5a539c"
                .to_string(),
            cim_commit: "6b4768b7".to_string(),
            no_mirror: Some(true),
            config_source_dir: Some("/path/to/source".to_string()),
            manifest_path: Some("cim/sdk.yml".to_string()),
            match_pattern: None,
            include_groups: None,
            exclude_groups: None,
            python_version_file_managed: Some(true),
            direnv_file_managed: Some(true),
        };

        let serialized = noyalib::to_string(&marker).expect("Failed to serialize marker");
        let deserialized: WorkspaceMarker =
            noyalib::from_str(&serialized).expect("Failed to deserialize marker");

        assert_eq!(marker.workspace_version, deserialized.workspace_version);
        assert_eq!(marker.created_at, deserialized.created_at);
        assert_eq!(marker.config_file, deserialized.config_file);
        assert_eq!(marker.target, deserialized.target);
        assert_eq!(marker.target_version, deserialized.target_version);
        assert_eq!(marker.config_sha256, deserialized.config_sha256);
        assert_eq!(marker.mirror_path, deserialized.mirror_path);
        assert_eq!(marker.cim_version, deserialized.cim_version);
        assert_eq!(marker.cim_sha256, deserialized.cim_sha256);
        assert_eq!(marker.cim_commit, deserialized.cim_commit);
        assert_eq!(marker.no_mirror, deserialized.no_mirror);
        assert_eq!(marker.config_source_dir, deserialized.config_source_dir);
        assert_eq!(marker.manifest_path, deserialized.manifest_path);
        assert_eq!(
            marker.python_version_file_managed,
            deserialized.python_version_file_managed
        );
        assert_eq!(marker.direnv_file_managed, deserialized.direnv_file_managed);
    }

    #[test]
    fn test_sync_python_version_file_removes_only_managed_file() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        create_test_workspace_marker(&workspace_path);

        sync_python_version_file(&workspace_path, Some("3.13")).unwrap();
        assert_eq!(
            fs::read_to_string(workspace_path.join(".python-version")).unwrap(),
            "3.13\n"
        );

        sync_python_version_file(&workspace_path, None).unwrap();
        assert!(!workspace_path.join(".python-version").exists());
    }

    #[test]
    fn test_sync_python_version_file_preserves_user_managed_file() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        create_test_workspace_marker(&workspace_path);
        let version_file = workspace_path.join(".python-version");
        fs::write(&version_file, "3.12\n").unwrap();

        sync_python_version_file(&workspace_path, None).unwrap();
        assert_eq!(fs::read_to_string(&version_file).unwrap(), "3.12\n");

        let err = sync_python_version_file(&workspace_path, Some("3.13")).unwrap_err();
        assert!(err.to_string().contains("user-managed"));
    }

    #[test]
    fn test_sync_python_version_file_does_not_claim_matching_user_file() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        create_test_workspace_marker(&workspace_path);
        let version_file = workspace_path.join(".python-version");
        fs::write(&version_file, "3.13\n").unwrap();

        sync_python_version_file(&workspace_path, Some("3.13")).unwrap();
        sync_python_version_file(&workspace_path, None).unwrap();

        assert_eq!(fs::read_to_string(version_file).unwrap(), "3.13\n");
        assert_eq!(
            noyalib::from_str::<WorkspaceMarker>(
                &fs::read_to_string(workspace_path.join(WORKSPACE_MARKER_FILE)).unwrap()
            )
            .unwrap()
            .python_version_file_managed,
            None
        );
    }

    #[test]
    fn test_sync_python_version_file_updates_managed_pin() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        create_test_workspace_marker(&workspace_path);
        let version_file = workspace_path.join(".python-version");

        sync_python_version_file(&workspace_path, Some("3.13")).unwrap();
        sync_python_version_file(&workspace_path, Some("3.14.2")).unwrap();

        assert_eq!(fs::read_to_string(version_file).unwrap(), "3.14.2\n");
    }

    #[test]
    fn test_create_workspace_marker() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        fs::create_dir_all(&workspace_path).expect("Failed to create workspace dir");

        // Create a test config file with known content
        let original_config_path = workspace_path.join("test-config.yml");
        let test_config_content = "test: config\ndata: value";
        fs::write(&original_config_path, test_config_content).expect("Failed to write test config");

        let config_name = SDK_CONFIG_FILE;
        let mirror_path = Path::new("/tmp/test-mirror");

        let result = create_workspace_marker(CreateWorkspaceMarkerParams {
            workspace_path: &workspace_path,
            config_name,
            original_config_path: &original_config_path,
            mirror_path,
            original_identifier: None,
            target_version: None,
            skip_mirror: false,
            source_path: Some("https://example.com/project.git"),
            manifest_path: Some(Path::new("cim/sdk.yml")),
            match_pattern: None,
            include_group: None,
            exclude_group: None,
        });
        assert!(result.is_ok());

        let marker_path = workspace_path.join(WORKSPACE_MARKER_FILE);
        assert!(marker_path.exists());

        let marker_content = fs::read_to_string(&marker_path).expect("Failed to read marker");
        let marker: WorkspaceMarker =
            noyalib::from_str(&marker_content).expect("Failed to parse marker");

        assert_eq!(marker.workspace_version, "1");
        assert_eq!(marker.config_file, config_name);
        assert_eq!(marker.target, "test-config.yml");
        assert!(!marker.config_sha256.is_empty());
        assert_eq!(marker.mirror_path, "/tmp/test-mirror");
        assert_eq!(marker.manifest_path.as_deref(), Some("cim/sdk.yml"));
    }

    #[test]
    fn test_resolve_local_manifest_source_from_marker() {
        let (_workspace_temp, workspace_path) = create_test_workspace();
        let (_source_temp, source_path) = create_test_workspace();
        fs::create_dir_all(source_path.join("cim")).unwrap();
        fs::write(source_path.join("cim/sdk.yml"), "gits: []\n").unwrap();
        let workspace_config = workspace_path.join(SDK_CONFIG_FILE);
        fs::write(&workspace_config, "gits: []\n").unwrap();
        let source = source_path.to_string_lossy().to_string();

        create_workspace_marker(CreateWorkspaceMarkerParams {
            workspace_path: &workspace_path,
            config_name: SDK_CONFIG_FILE,
            original_config_path: &workspace_config,
            mirror_path: Path::new("/tmp/test-mirror"),
            original_identifier: Some("project"),
            target_version: None,
            skip_mirror: false,
            source_path: Some(&source),
            manifest_path: Some(Path::new("cim/sdk.yml")),
            match_pattern: None,
            include_group: None,
            exclude_group: None,
        })
        .unwrap();

        let (config_source_dir, _temp_dir) =
            resolve_config_source_dir_from_marker(&workspace_path, &workspace_config);
        assert_eq!(config_source_dir, source_path.join("cim"));
    }

    #[test]
    fn test_find_workspace_root_not_found() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        fs::create_dir_all(&workspace_path).expect("Failed to create workspace dir");
        // Don't create marker file

        let original_dir = env::current_dir().expect("Failed to get current dir");
        env::set_current_dir(&workspace_path).expect("Failed to change dir");

        let found_workspace = find_workspace_root();
        assert_eq!(found_workspace, None);

        // Restore original directory
        env::set_current_dir(original_dir).expect("Failed to restore dir");
    }

    #[test]
    fn test_is_url() {
        // Test valid URLs
        assert!(is_url("http://example.com/config.yml"));
        assert!(is_url("https://example.com/config.yml"));
        assert!(is_url(
            "https://raw.githubusercontent.com/user/repo/main/sdk.yml"
        ));

        // Test local paths
        assert!(!is_url("sdk.yml"));
        assert!(!is_url("./sdk.yml"));
        assert!(!is_url("/absolute/path/sdk.yml"));
        assert!(!is_url("../relative/path/sdk.yml"));
        assert!(!is_url("file://local/path"));
    }

    #[test]
    fn test_expand_env_vars() {
        // Test basic environment variable expansion
        std::env::set_var("TEST_VAR", "/test/path");

        // Test $VAR syntax
        assert_eq!(expand_env_vars("$TEST_VAR/subdir"), "/test/path/subdir");

        // Test ${VAR} syntax
        assert_eq!(expand_env_vars("${TEST_VAR}/subdir"), "/test/path/subdir");

        // Test paths without variables
        assert_eq!(expand_env_vars("/absolute/path"), "/absolute/path");
        assert_eq!(expand_env_vars("relative/path"), "relative/path");

        // Test multiple variables
        std::env::set_var("TEST_VAR2", "second");
        assert_eq!(expand_env_vars("$TEST_VAR/$TEST_VAR2"), "/test/path/second");

        // Test nonexistent variable (should leave unchanged)
        assert_eq!(
            expand_env_vars("$NONEXISTENT_VAR/path"),
            "$NONEXISTENT_VAR/path"
        );

        // Test Windows-style %VAR% syntax
        assert_eq!(expand_env_vars("%TEST_VAR%/subdir"), "/test/path/subdir");
        assert_eq!(
            expand_env_vars("%TEST_VAR%/%TEST_VAR2%"),
            "/test/path/second"
        );

        // Test nonexistent Windows variable (should leave unchanged)
        assert_eq!(
            expand_env_vars("%NONEXISTENT_VAR%/path"),
            "%NONEXISTENT_VAR%/path"
        );

        // Test HOME expansion if available
        if let Ok(home_path) = std::env::var("HOME") {
            assert_eq!(
                expand_env_vars("$HOME/workspace"),
                format!("{}/workspace", home_path)
            );

            // Test tilde expansion
            assert_eq!(
                expand_env_vars("~/workspace"),
                format!("{}/workspace", home_path)
            );

            assert_eq!(
                expand_env_vars("~/.config/cim/CLAUDE.md"),
                format!("{}/.config/cim/CLAUDE.md", home_path)
            );

            // Test bare tilde
            assert_eq!(expand_env_vars("~"), home_path);
        }

        // Cleanup
        std::env::remove_var("TEST_VAR");
        std::env::remove_var("TEST_VAR2");
    }

    #[test]
    fn test_resolve_mirror_cli_override_is_expanded() {
        // A --mirror override containing an environment variable is expanded.
        std::env::set_var("TEST_MIRROR_VAR", "/tmp/test-mirror");

        let resolved = resolve_mirror(Some(Path::new("$TEST_MIRROR_VAR/repos")));
        assert_eq!(resolved, PathBuf::from("/tmp/test-mirror/repos"));

        // Cleanup
        std::env::remove_var("TEST_MIRROR_VAR");
    }

    #[test]
    fn test_expand_manifest_vars_known_var() {
        let mut vars = std::collections::HashMap::new();
        vars.insert("PLATFORM".to_string(), "linux/amd64".to_string());
        vars.insert("BASE_URL".to_string(), "https://example.com".to_string());

        // Basic substitution
        assert_eq!(
            expand_manifest_vars("DOCKER_DEFAULT_PLATFORM=${{ PLATFORM }}", &vars),
            "DOCKER_DEFAULT_PLATFORM=linux/amd64"
        );

        // Substitution inside a URL
        assert_eq!(
            expand_manifest_vars("${{ BASE_URL }}/tool.tar.gz", &vars),
            "https://example.com/tool.tar.gz"
        );

        // Multiple vars in one string
        assert_eq!(
            expand_manifest_vars("${{ BASE_URL }}/${{ PLATFORM }}/file", &vars),
            "https://example.com/linux/amd64/file"
        );
    }

    #[test]
    fn test_expand_manifest_vars_unknown_var_unchanged() {
        let vars = std::collections::HashMap::new();

        // Unknown vars are left as-is
        assert_eq!(
            expand_manifest_vars("path/${{ UNKNOWN }}/file", &vars),
            "path/${{ UNKNOWN }}/file"
        );
    }

    #[test]
    fn test_has_unresolved_env_var_refs_no_dollar() {
        assert!(!has_unresolved_env_var_refs("https://example.com/sdk"));
        assert!(!has_unresolved_env_var_refs(""));
        assert!(!has_unresolved_env_var_refs("plain-value"));
    }

    #[test]
    fn test_has_unresolved_env_var_refs_manifest_pattern_only() {
        // ${{ VAR }} patterns are intentional Make references — not unresolved.
        assert!(!has_unresolved_env_var_refs("${{ WORKSPACE }}/bin"));
        assert!(!has_unresolved_env_var_refs("${{ A }}/${{ B }}"));
        assert!(!has_unresolved_env_var_refs(
            "prefix/${{ WORKSPACE }}/suffix"
        ));
    }

    #[test]
    fn test_expand_env_vars_dollar_escape() {
        // `$$` is Make's escape for a literal `$`: `$$VAR` and `$${VAR}`
        // must reach the Makefile untouched, not as `$<value>`.
        let mut overrides = std::collections::HashMap::new();
        overrides.insert("HOME", "/home/alice");
        let expand = |s: &str| expand_env_vars_with_overrides(s, &overrides);

        assert_eq!(expand("$$HOME/bin"), "$$HOME/bin");
        assert_eq!(expand("$${HOME}/bin"), "$${HOME}/bin");
        assert_eq!(expand("-j$$(nproc)"), "-j$$(nproc)");
        assert_eq!(expand("$(shell echo $$HOME)"), "$(shell echo $$HOME)");
        // An odd run: `$$` escape followed by a live `$HOME`.
        assert_eq!(expand("$$$HOME/bin"), "$$/home/alice/bin");
        assert_eq!(expand("$$${HOME}/bin"), "$$/home/alice/bin");
        // An escaped reference does not stop later ones from expanding.
        assert_eq!(expand("$${HOME}:${HOME}"), "$${HOME}:/home/alice");
        assert_eq!(expand("$$HOME:$HOME"), "$$HOME:/home/alice");
    }

    #[test]
    fn test_resolve_variables_dollar_escape() {
        std::env::set_var("CIM_TEST_DOLLAR_ESCAPE", "/expanded");
        let mut raw = std::collections::HashMap::new();
        raw.insert("A".to_string(), "$$CIM_TEST_DOLLAR_ESCAPE/bin".to_string());
        raw.insert(
            "B".to_string(),
            "$${CIM_TEST_DOLLAR_ESCAPE}/bin".to_string(),
        );
        raw.insert("C".to_string(), "$CIM_TEST_DOLLAR_ESCAPE/bin".to_string());
        let vars = resolve_variables(&raw);
        assert_eq!(vars["A"], "$$CIM_TEST_DOLLAR_ESCAPE/bin");
        assert_eq!(vars["B"], "$${CIM_TEST_DOLLAR_ESCAPE}/bin");
        assert_eq!(vars["C"], "/expanded/bin");
        for v in vars.values() {
            assert!(
                !has_unresolved_env_var_refs(v),
                "unexpected warning for {}",
                v
            );
        }
    }

    #[test]
    fn test_find_unresolved_env_var_name_dollar_escape() {
        assert_eq!(find_unresolved_env_var_name("$$UNSET_VAR/path"), None);
        assert_eq!(find_unresolved_env_var_name("$${UNSET_VAR}/path"), None);
        assert_eq!(
            find_unresolved_env_var_name("$$$UNSET_VAR/path"),
            Some("UNSET_VAR".to_string())
        );
    }

    #[test]
    fn test_has_unresolved_env_var_refs_make_escape() {
        assert!(!has_unresolved_env_var_refs("-j$$(nproc)"));
    }

    #[test]
    fn test_has_unresolved_env_var_refs_bare_dollar() {
        // A bare $VAR or ${VAR} that was not expanded is a real warning case.
        assert!(has_unresolved_env_var_refs("$UNSET_HOST_VAR/path"));
        assert!(has_unresolved_env_var_refs("${UNSET_VAR}/path"));
    }

    #[test]
    fn test_has_unresolved_env_var_refs_mixed() {
        // A mix: the ${{ }} part is fine, but the bare $UNSET is a real warning.
        assert!(has_unresolved_env_var_refs("${{ WORKSPACE }}/$UNSET"));
    }

    #[test]
    fn test_has_unresolved_env_var_refs_make_refs_ok() {
        // $(NAME) and Make function calls are valid Make references that
        // Make resolves at build time; they must not warn.
        assert!(!has_unresolved_env_var_refs("$(CUSTOMER)"));
        assert!(!has_unresolved_env_var_refs(
            "${{ WORKSPACE }}/release/$(CUSTOMER)"
        ));
        assert!(!has_unresolved_env_var_refs("$(WORKSPACE)/a/$(B)/c"));
        assert!(!has_unresolved_env_var_refs(
            "$(patsubst %.c,%.o,$(wildcard ${{ WORKSPACE }}/*.c))"
        ));
        assert!(!has_unresolved_env_var_refs("$(shell echo $$HOME)"));
        // `$$` is Make's escape for a literal `$`.
        assert!(!has_unresolved_env_var_refs("cost-$$5"));
    }

    #[test]
    fn test_has_unresolved_env_var_refs_real_problems() {
        // Unset host env vars inside a Make function are still flagged.
        assert!(has_unresolved_env_var_refs("$(dir $UNSET)"));
        // Unbalanced Make reference.
        assert!(has_unresolved_env_var_refs("$(CUSTOMER"));
        // Unterminated or empty manifest-variable reference.
        assert!(has_unresolved_env_var_refs("${{ WORKSPACE /bin"));
        assert!(has_unresolved_env_var_refs("${{ }}/bin"));
        // Stray `$`.
        assert!(has_unresolved_env_var_refs("trailing$"));
        assert!(has_unresolved_env_var_refs("$(CUSTOMER)/$UNSET"));
    }

    #[test]
    fn test_resolve_variables_keeps_make_refs() {
        let mut raw = std::collections::HashMap::new();
        raw.insert(
            "RELEASE_DIR".to_string(),
            "${{ WORKSPACE }}/release/$(CUSTOMER)".to_string(),
        );

        let resolved = resolve_variables(&raw);
        assert_eq!(
            resolved.get("RELEASE_DIR").map(String::as_str),
            Some("${{ WORKSPACE }}/release/$(CUSTOMER)")
        );
    }

    #[test]
    fn test_find_unresolved_env_var_name_no_dollar() {
        assert_eq!(
            find_unresolved_env_var_name("https://example.com/sdk"),
            None
        );
        assert_eq!(find_unresolved_env_var_name(""), None);
        assert_eq!(find_unresolved_env_var_name("plain-value"), None);
    }

    #[test]
    fn test_find_unresolved_env_var_name_manifest_pattern_only() {
        assert_eq!(find_unresolved_env_var_name("${{ WORKSPACE }}/bin"), None);
        assert_eq!(find_unresolved_env_var_name("${{ A }}/${{ B }}"), None);
    }

    #[test]
    fn test_find_unresolved_env_var_name_dollar_var() {
        assert_eq!(
            find_unresolved_env_var_name("$UNSET_HOST_VAR/path"),
            Some("UNSET_HOST_VAR".to_string())
        );
    }

    #[test]
    fn test_find_unresolved_env_var_name_braced_var() {
        assert_eq!(
            find_unresolved_env_var_name("${UNSET_VAR}/path"),
            Some("UNSET_VAR".to_string())
        );
    }

    #[test]
    fn test_find_unresolved_env_var_name_mixed() {
        assert_eq!(
            find_unresolved_env_var_name("${{ WORKSPACE }}/$UNSET"),
            Some("UNSET".to_string())
        );
    }

    #[test]
    fn test_resolve_variables_manifest_ref_passes_through() {
        // ${{ WORKSPACE }} must survive resolve_variables unchanged so that
        // Makefile generation can convert it to $(WORKSPACE) later.
        let mut raw = std::collections::HashMap::new();
        raw.insert(
            "TOOLCHAIN_PATH".to_string(),
            "${{ WORKSPACE }}/toolchains/bin".to_string(),
        );
        raw.insert("PLAIN".to_string(), "no-dollar-here".to_string());

        let resolved = resolve_variables(&raw);

        assert_eq!(
            resolved.get("TOOLCHAIN_PATH").map(String::as_str),
            Some("${{ WORKSPACE }}/toolchains/bin"),
            "Manifest variable reference should pass through resolve_variables unchanged"
        );
        assert_eq!(
            resolved.get("PLAIN").map(String::as_str),
            Some("no-dollar-here")
        );
    }

    #[test]
    fn test_resolve_variables_literal() {
        let mut raw = std::collections::HashMap::new();
        raw.insert(
            "SDK_BASE_URL".to_string(),
            "https://example.com/sdk".to_string(),
        );

        let resolved = resolve_variables(&raw);
        assert_eq!(
            resolved.get("SDK_BASE_URL").map(String::as_str),
            Some("https://example.com/sdk")
        );
    }

    #[test]
    fn test_resolve_variables_from_host_env() {
        std::env::set_var("TEST_HOST_PLATFORM", "linux/arm64");

        let mut raw = std::collections::HashMap::new();
        raw.insert(
            "DOCKER_DEFAULT_PLATFORM".to_string(),
            "$TEST_HOST_PLATFORM".to_string(),
        );

        let resolved = resolve_variables(&raw);
        assert_eq!(
            resolved.get("DOCKER_DEFAULT_PLATFORM").map(String::as_str),
            Some("linux/arm64")
        );

        std::env::remove_var("TEST_HOST_PLATFORM");
    }

    #[test]
    fn test_workspace_naming_with_target() {
        // Test that workspace path uses dsdk-{target-name} pattern
        use std::env;

        let test_targets = vec![
            ("adi-sdk", "dsdk-adi-sdk"),
            ("optee-qemu-v8", "dsdk-optee-qemu-v8"),
            ("dummy1", "dsdk-dummy1"),
            ("my-custom-target", "dsdk-my-custom-target"),
        ];

        for (target, expected_workspace_name) in test_targets {
            let home = env::var("HOME")
                .or_else(|_| env::var("USERPROFILE"))
                .unwrap_or_else(|_| ".".to_string());

            let expected_path = PathBuf::from(&home).join(expected_workspace_name);
            let workspace_name = format!("dsdk-{}", target);
            let actual_path = PathBuf::from(&home).join(workspace_name);

            assert_eq!(actual_path, expected_path);
            assert!(expected_path
                .to_string_lossy()
                .contains(expected_workspace_name));
        }
    }

    #[test]
    fn test_workspace_naming_priority() {
        // Test that priority order is: CLI flag > config.toml > default (dsdk-{target})
        // This test verifies the logic conceptually since we can't easily test the full init flow

        let target = "test-target";
        let cli_workspace = Some(PathBuf::from("/custom/cli/path"));
        let config_workspace = Some(PathBuf::from("/custom/config/path"));

        // Priority 1: CLI flag should take precedence
        let result = cli_workspace.clone().unwrap_or_else(|| {
            config_workspace.clone().unwrap_or_else(|| {
                PathBuf::from(env::var("HOME").unwrap_or_else(|_| ".".to_string()))
                    .join(format!("dsdk-{}", target))
            })
        });
        assert_eq!(result, PathBuf::from("/custom/cli/path"));

        // Priority 2: Config.toml when no CLI flag
        let result = config_workspace.clone().unwrap_or_else(|| {
            PathBuf::from(env::var("HOME").unwrap_or_else(|_| ".".to_string()))
                .join(format!("dsdk-{}", target))
        });
        assert_eq!(result, PathBuf::from("/custom/config/path"));

        // Priority 3: Default dsdk-{target} when neither CLI nor config specified
        let result = PathBuf::from(env::var("HOME").unwrap_or_else(|_| ".".to_string()))
            .join(format!("dsdk-{}", target));
        let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
        assert_eq!(result, PathBuf::from(home).join("dsdk-test-target"));
    }

    #[test]
    fn test_insert_yaml_section_entry_appends_to_existing() {
        let content = "name: test\ngits:\n  - name: repo1\n    url: http://a\n    commit: abc\nother_key: val\n";
        let entry = "\n  - name: repo2\n    url: http://b\n    commit: def";
        let result = insert_yaml_section_entry(content, "gits", entry).unwrap();
        assert!(result.contains("repo1"));
        assert!(result.contains("repo2"));
        assert!(result.contains("other_key: val"));
        // repo2 should appear after repo1 and before other_key
        let pos_repo2 = result.find("repo2").unwrap();
        let pos_other = result.find("other_key").unwrap();
        assert!(pos_repo2 < pos_other);
    }

    #[test]
    fn test_insert_yaml_section_entry_empty_array() {
        let content = "name: test\ngits: []\nother_key: val\n";
        let entry = "\n  - name: repo1\n    url: http://a\n    commit: abc";
        let result = insert_yaml_section_entry(content, "gits", entry).unwrap();
        assert!(result.contains("gits:"));
        assert!(!result.contains("[]"));
        assert!(result.contains("repo1"));
        assert!(result.contains("other_key: val"));
    }

    #[test]
    fn test_insert_yaml_section_entry_missing_section() {
        let content = "name: test\nother: val\n";
        let entry = "\n  - name: repo1";
        let result = insert_yaml_section_entry(content, "gits", entry);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Could not find"));
    }

    #[test]
    fn test_insert_yaml_section_entry_at_end_of_file() {
        let content = "name: test\ngits:\n  - name: repo1\n    url: http://a\n    commit: abc\n";
        let entry = "\n  - name: repo2\n    url: http://b\n    commit: def";
        let result = insert_yaml_section_entry(content, "gits", entry).unwrap();
        assert!(result.contains("repo2"));
        // Should end with the entry (no trailing section to preserve)
        assert!(result.ends_with("def"));
    }

    #[test]
    fn test_git_name_to_dir_var_simple() {
        assert_eq!(git_name_to_dir_var("u-boot"), "U_BOOT_DIR");
        assert_eq!(git_name_to_dir_var("linux-stable"), "LINUX_STABLE_DIR");
        assert_eq!(git_name_to_dir_var("optee_os"), "OPTEE_OS_DIR");
    }

    #[test]
    fn test_git_name_to_dir_var_with_path() {
        assert_eq!(git_name_to_dir_var("zephyrproject/zephyr"), "ZEPHYR_DIR");
        assert_eq!(git_name_to_dir_var("foo/bar/baz"), "BAZ_DIR");
    }

    #[test]
    fn test_git_name_to_dir_var_with_dots() {
        assert_eq!(git_name_to_dir_var("my.project"), "MY_PROJECT_DIR");
        assert_eq!(git_name_to_dir_var("v2.0-release"), "V2_0_RELEASE_DIR");
    }

    #[test]
    fn test_git_name_to_venv_var() {
        assert_eq!(git_name_to_venv_var("u-boot"), "U_BOOT_VENV");
        assert_eq!(git_name_to_venv_var("linux-stable"), "LINUX_STABLE_VENV");
        assert_eq!(git_name_to_venv_var("optee_os"), "OPTEE_OS_VENV");
        assert_eq!(git_name_to_venv_var("zephyrproject/zephyr"), "ZEPHYR_VENV");
        assert_eq!(git_name_to_venv_var("v2.0-release"), "V2_0_RELEASE_VENV");
    }

    #[test]
    fn test_git_venv_path() {
        let ws = Path::new("/ws");
        assert_eq!(
            git_venv_path(ws, "u-boot"),
            Path::new("/ws/.cim/u-boot/.venv")
        );
        assert_eq!(
            git_venv_path(ws, "zephyrproject/zephyr"),
            Path::new("/ws/.cim/zephyrproject/zephyr/.venv")
        );
    }

    #[test]
    fn test_generate_git_dir_vars_basic() {
        let gits = vec![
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
        ];

        let result = generate_git_dir_vars(&gits, None).unwrap();
        assert_eq!(result.get("U_BOOT_DIR").unwrap(), "${{ WORKSPACE }}/u-boot");
        assert_eq!(
            result.get("LINUX_STABLE_DIR").unwrap(),
            "${{ WORKSPACE }}/linux-stable"
        );
    }

    #[test]
    fn test_generate_git_dir_vars_conflict() {
        let gits = vec![
            config::GitConfig {
                name: "foo/zephyr".to_string(),
                url: "https://example.com/foo/zephyr.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            },
            config::GitConfig {
                name: "bar/zephyr".to_string(),
                url: "https://example.com/bar/zephyr.git".to_string(),
                commit: "main".to_string(),
                ..Default::default()
            },
        ];

        let result = generate_git_dir_vars(&gits, None);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("foo/zephyr"));
        assert!(err.contains("bar/zephyr"));
        assert!(err.contains("ZEPHYR_DIR"));
    }

    #[test]
    fn test_generate_git_venv_vars_only_for_python_deps() {
        let gits = vec![
            config::GitConfig {
                name: "zephyrproject/zephyr".to_string(),
                url: "https://example.com/zephyr.git".to_string(),
                commit: "main".to_string(),
                python_deps: Some(vec!["zephyrproject/zephyr/requirements.txt".to_string()]),
                ..Default::default()
            },
            config::GitConfig {
                name: "u-boot".to_string(),
                url: "https://example.com/u-boot.git".to_string(),
                commit: "master".to_string(),
                ..Default::default()
            },
        ];

        let result = generate_git_venv_vars(&gits, None).unwrap();
        // Only the git with python-deps gets a venv variable.
        assert_eq!(result.len(), 1);
        assert_eq!(
            result.get("ZEPHYR_VENV").unwrap(),
            "${{ WORKSPACE }}/.cim/zephyrproject/zephyr/.venv"
        );
        assert!(!result.contains_key("U_BOOT_VENV"));
    }

    #[test]
    fn test_generate_git_venv_vars_user_override() {
        let gits = vec![config::GitConfig {
            name: "zephyr".to_string(),
            url: "https://example.com/zephyr.git".to_string(),
            commit: "main".to_string(),
            python_deps: Some(vec!["zephyr/requirements.txt".to_string()]),
            ..Default::default()
        }];

        let mut user_vars = std::collections::HashMap::new();
        user_vars.insert("ZEPHYR_VENV".to_string(), "/custom/venv".to_string());

        // User-defined variable wins: no auto-generated entry.
        let result = generate_git_venv_vars(&gits, Some(&user_vars)).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn test_generate_git_dir_vars_user_override() {
        let gits = vec![config::GitConfig {
            name: "u-boot".to_string(),
            url: "https://example.com/u-boot.git".to_string(),
            commit: "master".to_string(),
            ..Default::default()
        }];

        let mut user_vars = std::collections::HashMap::new();
        user_vars.insert(
            "U_BOOT_DIR".to_string(),
            "${{ WORKSPACE }}/custom/u-boot".to_string(),
        );

        let result = generate_git_dir_vars(&gits, Some(&user_vars)).unwrap();
        assert!(!result.contains_key("U_BOOT_DIR"));
    }

    #[test]
    fn test_is_url_http() {
        assert!(is_url("http://example.com/manifests"));
    }

    #[test]
    fn test_is_url_https() {
        assert!(is_url("https://github.com/org/repo.git"));
    }

    #[test]
    fn test_is_url_ssh() {
        assert!(is_url("git@github.com:org/repo.git"));
    }

    #[test]
    fn test_is_git_source_urls() {
        assert!(is_git_source("https://github.com/org/repo.git"));
        assert!(is_git_source("http://example.com/manifests"));
        assert!(is_git_source("git@github.com:org/repo.git"));
        assert!(is_git_source("ssh://git@example.com/org/repo.git"));
        assert!(is_git_source("file:///srv/git/manifest.git"));
    }

    #[test]
    fn test_is_git_source_scp_like_table() {
        let cases: &[(&str, bool)] = &[
            // scp-like SSH addresses
            ("git@github.com:org/repo.git", true),
            ("joakim@localhost:/tmp/x/bare.git", true),
            ("user@host:path/repo.git", true),
            ("host:org/repo", true),
            ("myalias:org/repo.git", true),
            ("host:~/repo.git", true),
            ("[host:22]:repo.git", true),
            // Local paths, even with a ':' in them
            ("/tmp/a:b", false),
            ("./a:b", false),
            ("../x/y:z", false),
            ("dir/sub:thing", false),
            // Windows drive letters are never a host
            ("C:\\manifests", false),
            ("C:/manifests", false),
            ("c:manifests", false),
            // Degenerate forms
            (":foo", false),
            ("host:", false),
            ("manifests", false),
            ("a\\b:c", false),
        ];
        for (input, expected) in cases {
            assert_eq!(
                is_git_source(input),
                *expected,
                "is_git_source({:?}) should be {}",
                input,
                expected
            );
        }
    }

    #[test]
    fn test_is_git_source_local_paths() {
        assert!(!is_git_source("/nonexistent/path/manifest.git"));
        assert!(!is_git_source("manifests"));
        assert!(!is_git_source("./relative/path"));

        let tmp = tempfile::tempdir().unwrap();

        // Plain directory (manifest working tree without git)
        let plain = tmp.path().join("plain");
        fs::create_dir_all(plain.join("targets")).unwrap();
        assert!(!is_git_source(&plain.to_string_lossy()));

        // Bare repository layout
        let bare = tmp.path().join("bare.git");
        fs::create_dir_all(bare.join("objects")).unwrap();
        fs::create_dir_all(bare.join("refs")).unwrap();
        fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(is_git_source(&bare.to_string_lossy()));

        // Something with HEAD/objects but also a targets/ tree is treated
        // as a local manifest directory.
        fs::create_dir_all(bare.join("targets")).unwrap();
        assert!(!is_git_source(&bare.to_string_lossy()));

        // A non-bare working tree (.git/ subdirectory) is a local directory.
        let wt = tmp.path().join("wt");
        fs::create_dir_all(wt.join(".git").join("objects")).unwrap();
        fs::write(wt.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::create_dir_all(wt.join("targets")).unwrap();
        assert!(!is_git_source(&wt.to_string_lossy()));
    }

    #[test]
    fn test_is_url_local_path() {
        assert!(!is_url("/home/user/manifests"));
        assert!(!is_url("./relative/path"));
        assert!(!is_url("manifests"));
    }

    #[test]
    fn test_get_all_sources_from_config_default_only() {
        let uc = config::UserConfig {
            sources: config::SourcesConfig {
                default_source: Some("/my/source".to_string()),
                alternate_sources: None,
            },
            ..Default::default()
        };
        let sources = get_all_sources_from_config(Some(&uc));
        assert_eq!(sources, vec!["/my/source"]);
    }

    fn alt(url: &str) -> config::AlternateSourceConfig {
        config::AlternateSourceConfig {
            url: url.to_string(),
        }
    }

    #[test]
    fn test_get_all_sources_from_config_with_alternates() {
        let uc = config::UserConfig {
            sources: config::SourcesConfig {
                default_source: Some("/default".to_string()),
                alternate_sources: Some(vec![alt("/alt1"), alt("/alt2")]),
            },
            ..Default::default()
        };
        let sources = get_all_sources_from_config(Some(&uc));
        assert_eq!(sources, vec!["/default", "/alt1", "/alt2"]);
    }

    #[test]
    fn test_get_all_sources_from_config_dedup() {
        let uc = config::UserConfig {
            sources: config::SourcesConfig {
                default_source: Some("/default".to_string()),
                alternate_sources: Some(vec![
                    alt("/default"), // duplicate of default
                    alt("/alt1"),
                ]),
            },
            ..Default::default()
        };
        let sources = get_all_sources_from_config(Some(&uc));
        assert_eq!(sources, vec!["/default", "/alt1"]);
    }

    #[test]
    fn test_get_all_sources_from_config_filters_empty() {
        let uc = config::UserConfig {
            sources: config::SourcesConfig {
                default_source: Some("/default".to_string()),
                alternate_sources: Some(vec![alt(""), alt("   "), alt("/valid")]),
            },
            ..Default::default()
        };
        let sources = get_all_sources_from_config(Some(&uc));
        assert_eq!(sources, vec!["/default", "/valid"]);
    }

    #[test]
    fn test_get_all_sources_from_config_no_config() {
        let sources = get_all_sources_from_config(None);
        // Should return the hardcoded fallback path
        assert_eq!(sources.len(), 1);
    }

    #[test]
    fn test_venv_is_deeply_functional_missing_dir() {
        assert!(!venv_is_deeply_functional(Path::new("/nonexistent/.venv")));
    }

    #[test]
    fn test_venv_is_deeply_functional_missing_interpreter() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let venv_dir = workspace_path.join(".venv");
        fs::create_dir_all(venv_dir.join("bin")).unwrap();
        // Directory exists but the interpreter file itself is absent.
        assert!(!venv_is_deeply_functional(&venv_dir));
    }

    #[test]
    fn test_pyvenv_cfg_stale_home_no_file() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let venv_dir = workspace_path.join(".venv");
        fs::create_dir_all(&venv_dir).unwrap();
        assert_eq!(pyvenv_cfg_stale_home(&venv_dir), None);
    }

    #[test]
    fn test_pyvenv_cfg_stale_home_missing_target() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let venv_dir = workspace_path.join(".venv");
        fs::create_dir_all(&venv_dir).unwrap();
        fs::write(
            venv_dir.join("pyvenv.cfg"),
            "home = /nonexistent/python/install\nversion = 3.11.0\n",
        )
        .unwrap();
        assert_eq!(
            pyvenv_cfg_stale_home(&venv_dir),
            Some(PathBuf::from("/nonexistent/python/install"))
        );
    }

    #[test]
    fn test_pyvenv_cfg_stale_home_existing_target() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let venv_dir = workspace_path.join(".venv");
        fs::create_dir_all(&venv_dir).unwrap();
        fs::write(
            venv_dir.join("pyvenv.cfg"),
            format!("home = {}\nversion = 3.11.0\n", workspace_path.display()),
        )
        .unwrap();
        assert_eq!(pyvenv_cfg_stale_home(&venv_dir), None);
    }
}
