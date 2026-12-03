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

use crate::cli::InstallCommand;
use crate::init_cmd::{filter_git_configs_by_group, parse_group_list};
use dsdk_cli::config::SdkConfigCore;
use dsdk_cli::workspace::{
    get_current_workspace, load_config_with_user_overrides, require_workspace_config,
    resolve_mirror, WorkspaceMarker, OS_DEPS_FILE, PYTHON_DEPS_FILE, WORKSPACE_MARKER_FILE,
};
use dsdk_cli::{config, host, messages, toolchain_manager};
use std::io;
use std::path::{Path, PathBuf};

/// Install system dependencies based on the type specified
pub(crate) fn handle_install_command(install_command: &InstallCommand) {
    let (workspace_path, config_path) = match require_workspace_config() {
        Ok(paths) => paths,
        Err(e) => {
            messages::error(&e);
            std::process::exit(1);
        }
    };

    // Load SDK config with user config overrides applied
    let sdk_config = match load_config_with_user_overrides(&config_path, false) {
        Ok(config) => config,
        Err(e) => {
            messages::error(&format!(
                "Failed to load config file {}: {}",
                config_path.display(),
                e
            ));
            std::process::exit(1);
        }
    };

    if let Err(e) =
        dsdk_cli::workspace::sync_python_version_file(&workspace_path, sdk_config.python_version())
    {
        messages::error(&e.to_string());
        std::process::exit(1);
    }

    match install_command {
        InstallCommand::OsDeps { yes, no_sudo } => {
            handle_install_os_deps(&workspace_path, *yes, *no_sudo)
        }
        InstallCommand::Pip {
            force,
            symlink,
            profile,
            list_profiles,
            include_group,
            exclude_group,
            cert_validation,
            repair,
        } => handle_install_pip(
            &workspace_path,
            &sdk_config,
            PipInstallArgs {
                force: *force,
                symlink: *symlink,
                profile: profile.as_deref(),
                list_profiles: *list_profiles,
                include_group: include_group.as_deref(),
                exclude_group: exclude_group.as_deref(),
                cert_validation: cert_validation.as_deref(),
                repair: *repair,
            },
        ),
        InstallCommand::Toolchains {
            force,
            symlink,
            verbose,
            cert_validation,
        } => handle_install_toolchains(
            &workspace_path,
            &sdk_config,
            *force,
            *symlink,
            *verbose,
            cert_validation.as_deref(),
        ),
        InstallCommand::Tools {
            name,
            list,
            all,
            force,
        } => handle_install_tools(
            &workspace_path,
            &sdk_config,
            name.as_deref(),
            *list,
            *all,
            *force,
        ),
    }
}

/// Process every os-dependencies.yml-family file in the workspace: the
/// primary target's own file, plus one per extends: ancestor.
fn handle_install_os_deps(workspace_path: &Path, yes: bool, no_sudo: bool) {
    if !install_os_deps_from_workspace(workspace_path, yes, no_sudo) {
        messages::error("os-dependencies.yml not found in workspace.");
        messages::error("This file is copied automatically during 'cim init'.");
    }
}

/// CLI options for `cim install pip`, grouped to keep `handle_install_pip`
/// and its helpers from needing a long list of positional parameters.
struct PipInstallArgs<'a> {
    force: bool,
    symlink: bool,
    profile: Option<&'a str>,
    list_profiles: bool,
    include_group: Option<&'a str>,
    exclude_group: Option<&'a str>,
    cert_validation: Option<&'a str>,
    repair: bool,
}

fn handle_install_pip(workspace_path: &Path, sdk_config: &config::SdkConfig, args: PipInstallArgs) {
    if args.repair {
        run_pip_repair(workspace_path, sdk_config, args.cert_validation);
        return;
    }

    let python_deps_files =
        dsdk_cli::workspace::discover_dependency_files(workspace_path, PYTHON_DEPS_FILE);

    if args.list_profiles {
        show_pip_profiles(&python_deps_files);
        return;
    }

    let (include_groups, exclude_groups) =
        resolve_pip_group_selection(workspace_path, args.include_group, args.exclude_group);
    let filtered_gits = filter_git_configs_by_group(
        &sdk_config.gits,
        &include_groups,
        &exclude_groups,
        sdk_config.build_folder.as_deref(),
    );

    // Announce non-default flags once up front instead of letting every
    // venv (git-level and workspace-level) repeat the same detail.
    announce_pip_flags(args.force, args.symlink);

    // Per-repo Python deps declared in sdk.yml gits: entries are installed
    // into isolated venvs at .cim/<git>/.venv, independent of the shared
    // workspace venv populated from python-dependencies.yml profiles.
    let git_python_deps_count = install_python_deps_for_gits(
        workspace_path,
        &filtered_gits,
        args.force,
        args.cert_validation,
        sdk_config.python_version(),
    );

    // Shared workspace venv from every python-dependencies.yml-family
    // file (docs, lint, and other workspace-wide cim tooling).
    finish_pip_workspace_install(
        workspace_path,
        sdk_config,
        &args,
        &filtered_gits,
        git_python_deps_count,
    );
}

fn run_pip_repair(
    workspace_path: &Path,
    sdk_config: &config::SdkConfig,
    cert_validation: Option<&str>,
) {
    let mirror_path = resolve_mirror(None);
    if let Err(e) = handle_pip_repair(
        workspace_path,
        &mirror_path,
        sdk_config.direnv(),
        sdk_config.python_version(),
        cert_validation,
    ) {
        messages::error(&format!(
            "Failed to repair shared virtual environment: {}",
            e
        ));
        std::process::exit(1);
    }
}

fn show_pip_profiles(python_deps_files: &[PathBuf]) {
    if python_deps_files.is_empty() {
        messages::error("python-dependencies.yml not found in workspace.");
        return;
    }
    for path in python_deps_files {
        messages::status(&format!("--- {} ---", path.display()));
        list_available_profiles(path);
    }
}

/// Resolve the include/exclude group selection for `cim install pip`: CLI
/// flags take precedence over the group selection stored in the workspace
/// marker by `cim init`/`cim update`, so per-repo Python deps aren't
/// installed for repos that were excluded and never cloned.
fn resolve_pip_group_selection(
    workspace_path: &Path,
    include_group: Option<&str>,
    exclude_group: Option<&str>,
) -> (Vec<String>, Vec<String>) {
    let (effective_include, effective_exclude): (Option<String>, Option<String>) =
        if include_group.is_some() || exclude_group.is_some() {
            (
                include_group.map(String::from),
                exclude_group.map(String::from),
            )
        } else {
            read_workspace_marker_groups(workspace_path)
        };
    (
        effective_include
            .as_deref()
            .map(parse_group_list)
            .unwrap_or_default(),
        effective_exclude
            .as_deref()
            .map(parse_group_list)
            .unwrap_or_default(),
    )
}

fn read_workspace_marker_groups(workspace_path: &Path) -> (Option<String>, Option<String>) {
    let marker_path = workspace_path.join(WORKSPACE_MARKER_FILE);
    if !marker_path.exists() {
        return (None, None);
    }
    match std::fs::read_to_string(&marker_path) {
        Ok(content) => {
            let marker = noyalib::from_str::<WorkspaceMarker>(&content).ok();
            (
                marker.as_ref().and_then(|m| m.include_groups.clone()),
                marker.as_ref().and_then(|m| m.exclude_groups.clone()),
            )
        }
        Err(_) => (None, None),
    }
}

fn announce_pip_flags(force: bool, symlink: bool) {
    match (force, symlink) {
        (true, true) => messages::status("Reinstalling venvs (--force --symlink)"),
        (true, false) => messages::status("Reinstalling venvs (--force)"),
        (false, true) => messages::status("Using shared mirror venv (--symlink)"),
        (false, false) => {}
    }
}

/// Install each git's own isolated venv from its `python_deps` requirements.
/// Returns how many gits declared `python_deps` at all, for the later
/// success-message wording.
fn install_python_deps_for_gits(
    workspace_path: &Path,
    filtered_gits: &[config::GitConfig],
    force: bool,
    cert_validation: Option<&str>,
    python_version: Option<&str>,
) -> usize {
    let git_python_deps_count = filtered_gits
        .iter()
        .filter(|g| g.python_deps.is_some())
        .count();
    for git in filtered_gits {
        if let Some(reqs) = &git.python_deps {
            if let Err(e) = install_git_python_deps(
                workspace_path,
                &git.name,
                reqs,
                force,
                python_version,
                cert_validation,
            ) {
                messages::error(&format!(
                    "Failed to install Python deps for '{}': {}",
                    git.name, e
                ));
                std::process::exit(1);
            }
        }
    }
    git_python_deps_count
}

fn finish_pip_workspace_install(
    workspace_path: &Path,
    sdk_config: &config::SdkConfig,
    args: &PipInstallArgs,
    filtered_gits: &[config::GitConfig],
    git_python_deps_count: usize,
) {
    match install_pip_from_workspace(
        workspace_path,
        &PipInstallOptions {
            force: args.force,
            symlink: args.symlink,
            profile_override: args.profile,
            mirror_path: &resolve_mirror(None),
            direnv_cfg: sdk_config.direnv(),
            python_version: sdk_config.python_version(),
            cert_validation: args.cert_validation,
        },
    ) {
        Ok(true) => {
            messages::success(&format!(
                "Python dependencies installed: {} git venv(s), workspace venv OK",
                git_python_deps_count
            ));
        }
        Ok(false) if !filtered_gits.iter().any(|g| g.python_deps.is_some()) => {
            // Nothing to do from either source: report the missing profiles file.
            messages::error("python-dependencies.yml not found in workspace.");
            messages::error("This file is copied automatically during 'cim init'.");
        }
        Ok(false) => {
            messages::success(&format!(
                "Python dependencies installed: {} git venv(s) (no workspace-wide python-dependencies.yml found)",
                git_python_deps_count
            ));
        }
        Err(e) => {
            messages::error(&format!("Failed to install Python packages: {}", e));
            std::process::exit(1);
        }
    }
}

fn handle_install_toolchains(
    workspace_path: &Path,
    sdk_config: &config::SdkConfig,
    force: bool,
    symlink: bool,
    verbose: bool,
    cert_validation: Option<&str>,
) {
    // Set verbose mode for messages module
    dsdk_cli::messages::set_verbose(verbose);

    // Resolve mirror from user config / built-in default.
    // Create toolchain manager and install toolchains
    let toolchain_manager = toolchain_manager::ToolchainManager::new(
        workspace_path.to_path_buf(),
        resolve_mirror(None),
    );

    if let Err(e) = toolchain_manager.install_toolchains(
        sdk_config.toolchains.as_ref(),
        force,
        symlink,
        cert_validation,
    ) {
        messages::error(&format!("Error installing toolchains: {}", e));
        std::process::exit(1);
    }
}

fn handle_install_tools(
    workspace_path: &Path,
    sdk_config: &config::SdkConfig,
    name: Option<&str>,
    list: bool,
    all: bool,
    force: bool,
) {
    // Use sdk_config that already has user overrides applied
    let Some(install_configs) = sdk_config.install.as_ref().filter(|cfgs| !cfgs.is_empty()) else {
        messages::error("No install section found in sdk.yml");
        messages::info("The install section defines components that can be installed.");
        return;
    };

    if list {
        let host_info = host::detect_host_info();
        let applicable: Vec<config::InstallConfig> =
            host::applicable_entries(install_configs, &host_info, "install step", |i| &i.name)
                .into_iter()
                .cloned()
                .collect();
        show_install_targets(&applicable);
        return;
    }

    let Some(target_name) = resolve_install_target_name(name, all) else {
        messages::error("Either provide a component name or use --all or --list");
        return;
    };

    if force && !all {
        remove_install_sentinel(workspace_path, install_configs, name);
    }

    run_install_make_target(workspace_path, &target_name);
}

fn show_install_targets(install_configs: &[config::InstallConfig]) {
    messages::status("Available install targets:");
    for install_cfg in install_configs {
        let sentinel_info = if let Some(sentinel) = install_cfg.sentinel_path() {
            format!(" (sentinel: {})", sentinel)
        } else {
            String::new()
        };
        let deps_info = if let Some(ref deps) = install_cfg.depends_on {
            if !deps.is_empty() {
                format!(" [depends on: {}]", deps.join(", "))
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        messages::status(&format!(
            "  install-{}{}{}",
            install_cfg.name, sentinel_info, deps_info
        ));
    }
    messages::status("");
    messages::status("Use --all to install all components.");
    messages::status("");
    messages::status("Run with: cim install tools <name>");
}

/// Determine which `make install-<target>` target to run, if any.
fn resolve_install_target_name(name: Option<&str>, all: bool) -> Option<String> {
    if all {
        Some("install-all".to_string())
    } else {
        name.map(|n| format!("install-{}", n))
    }
}

/// Remove a component's sentinel file so `--force` triggers a real reinstall.
fn remove_install_sentinel(
    workspace_path: &Path,
    install_configs: &[config::InstallConfig],
    name: Option<&str>,
) {
    let Some(component_name) = name else {
        return;
    };
    let Some(install_cfg) = install_configs
        .iter()
        .find(|cfg| cfg.name == component_name)
    else {
        return;
    };
    let Some(sentinel) = install_cfg.sentinel_path() else {
        return;
    };
    let sentinel_path = workspace_path.join(sentinel);
    if !sentinel_path.exists() {
        return;
    }
    if let Err(e) = std::fs::remove_file(&sentinel_path) {
        messages::info(&format!(
            "Warning: Failed to remove sentinel file {}: {}",
            sentinel_path.display(),
            e
        ));
    } else {
        messages::info(&format!(
            "Removed sentinel file: {}",
            sentinel_path.display()
        ));
    }
}

fn run_install_make_target(workspace_path: &Path, target_name: &str) {
    let makefile_path = workspace_path.join("Makefile");
    if !makefile_path.exists() {
        messages::error("Makefile not found in workspace.");
        messages::info("Run 'cim makefile' first to generate the Makefile.");
        return;
    }

    messages::status(&format!("Running: make {}", target_name));
    let make_status = std::process::Command::new("make")
        .arg(target_name)
        .current_dir(workspace_path)
        .status();

    match make_status {
        Ok(status) => {
            if !status.success() {
                std::process::exit(status.code().unwrap_or(1));
            }
        }
        Err(e) => {
            messages::error(&format!("Failed to run make: {}", e));
            messages::info("Make sure 'make' is installed on your system.");
            std::process::exit(1);
        }
    }
}

/// Manager for Python virtual environment operations with symlink support
pub(crate) struct VenvManager {
    workspace_path: PathBuf,
    mirror_path: PathBuf,
    /// Workspace-side venv directory name. Defaults to ".venv" but can be
    /// overridden via `with_venv_dir_name()` to honor a manifest's
    /// `direnv.venv_path` (see `config::DirenvConfig`).
    venv_dir_name: String,
    /// Optional exact Python pin used for creation and venv reuse validation.
    python_version: Option<String>,
}

impl VenvManager {
    /// Create a new VenvManager instance
    pub fn new(workspace_path: PathBuf, mirror_path: PathBuf) -> Self {
        VenvManager {
            workspace_path,
            mirror_path,
            venv_dir_name: ".venv".to_string(),
            python_version: None,
        }
    }

    /// Override the workspace-side venv directory name.
    pub fn with_venv_dir_name(mut self, venv_dir_name: impl Into<String>) -> Self {
        self.venv_dir_name = venv_dir_name.into();
        self
    }

    /// Select the Python interpreter request for this environment.
    pub fn with_python_version(mut self, python_version: Option<&str>) -> Self {
        self.python_version = python_version.map(str::to_string);
        self
    }

    fn workspace_venv_dir(&self) -> PathBuf {
        self.workspace_path.join(&self.venv_dir_name)
    }

    fn mirror_venv_dir(&self) -> PathBuf {
        mirror_venv_dir_for_request(&self.mirror_path, self.python_version.as_deref())
    }

    /// Create virtual environment with symlink support
    pub fn create_venv(
        &self,
        force: bool,
        symlink: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // What's actually on disk decides where the venv lives, not whatever
        // --symlink happens to be on this particular invocation: a workspace
        // set up with `--symlink` should keep working with plain
        // `cim install pip` afterward instead of erroring out. Only --force
        // lets the caller override that and pick a side explicitly (see
        // create_venv_direct/create_venv_with_symlink below).
        if !force {
            if let Ok(metadata) = std::fs::symlink_metadata(self.workspace_venv_dir()) {
                if metadata.file_type().is_symlink() {
                    return self.create_venv_with_symlink(false);
                }
            }
        }

        if symlink {
            self.create_venv_with_symlink(force)
        } else {
            self.create_venv_direct(force)
        }
    }

    /// Create virtual environment directly in workspace
    fn create_venv_direct(&self, force: bool) -> Result<(), Box<dyn std::error::Error>> {
        let venv_path = self.workspace_venv_dir();

        // Check whether an existing venv dir is actually a symlink (e.g. left over from an
        // earlier `--symlink` install pointing into the shared mirror). `Path::exists()`
        // follows symlinks, so it alone can't tell a real local venv apart from a stale
        // symlink into someone else's cache — check the link itself first.
        if let Ok(metadata) = std::fs::symlink_metadata(&venv_path) {
            if metadata.file_type().is_symlink() {
                if force {
                    messages::verbose(&format!(
                        "Virtual environment symlink exists at {}, removing due to --force",
                        venv_path.display()
                    ));
                    if let Err(e) = std::fs::remove_file(&venv_path) {
                        return Err(format!("Failed to remove existing symlink: {}", e).into());
                    }
                } else {
                    let target = std::fs::read_link(&venv_path)
                        .map(|t| t.display().to_string())
                        .unwrap_or_else(|_| "<unknown>".to_string());
                    return Err(format!(
                        "{} is a symlink to {} (likely from an earlier `--symlink` install), not a real virtual environment. \
                         Use --force to replace it with a local venv, or --symlink to keep using the shared one.",
                        venv_path.display(),
                        target
                    )
                    .into());
                }

                return run_python_venv_creation(
                    &venv_path,
                    self.python_version.as_deref(),
                    Some(&self.workspace_path),
                );
            }
        }

        // Check if venv already exists. A directory that exists but lacks a
        // working interpreter (e.g. an interrupted creation, or a dangling
        // symlinked interpreter after a system Python upgrade/removal) is
        // treated the same as --force: it's useless as-is, so replace it
        // instead of silently reporting success and leaving it broken.
        if venv_path.exists() {
            let functional = if force {
                false
            } else {
                venv_exists(&venv_path)
                    && existing_venv_matches_request(&venv_path, self.python_version.as_deref())?
            };
            if force || !functional {
                if force {
                    messages::verbose("Virtual environment exists, removing due to --force");
                } else {
                    messages::info(&format!(
                        "Virtual environment at {} exists but its interpreter is missing/broken, recreating",
                        venv_path.display()
                    ));
                }
                if let Err(e) = std::fs::remove_dir_all(&venv_path) {
                    return Err(
                        format!("Failed to remove existing virtual environment: {}", e).into(),
                    );
                }
            } else {
                messages::verbose(&format!(
                    "Virtual environment already exists at {}, skipping (use --force to reinstall)",
                    venv_path.display()
                ));
                return Ok(());
            }
        }

        run_python_venv_creation(
            &venv_path,
            self.python_version.as_deref(),
            Some(&self.workspace_path),
        )
    }

    /// Create virtual environment in mirror and symlink to workspace
    fn create_venv_with_symlink(&self, force: bool) -> Result<(), Box<dyn std::error::Error>> {
        let workspace_venv_path = self.workspace_venv_dir();
        let mirror_venv_path = self.mirror_venv_dir();

        // Check if workspace symlink already exists. A symlink whose resolved
        // target is missing/broken (e.g. the mirror venv was wiped out from under
        // it) is treated the same as --force: reusing it would only propagate the
        // breakage, so recreate instead of silently reporting success.
        if let Ok(metadata) = std::fs::symlink_metadata(&workspace_venv_path) {
            if metadata.file_type().is_symlink() {
                let targets_expected = self.python_version.is_none()
                    || symlink_targets(&workspace_venv_path, &mirror_venv_path)?;
                let functional = if force {
                    false
                } else if !targets_expected {
                    return Err(format!(
                        "{} points at a different shared environment than this manifest requires ({}). Use --force to switch it explicitly.",
                        workspace_venv_path.display(),
                        mirror_venv_path.display()
                    )
                    .into());
                } else {
                    venv_exists(&workspace_venv_path)
                        && existing_venv_matches_request(
                            &workspace_venv_path,
                            self.python_version.as_deref(),
                        )?
                };
                if force || !functional {
                    if force {
                        messages::verbose(&format!(
                            "Symlink {} exists, removing due to --force",
                            workspace_venv_path.display()
                        ));
                    } else {
                        messages::status(&format!(
                            "Symlink {} points at a missing/broken virtual environment, recreating",
                            workspace_venv_path.display()
                        ));
                    }
                    if let Err(e) = std::fs::remove_file(&workspace_venv_path) {
                        return Err(format!("Failed to remove existing symlink: {}", e).into());
                    }
                } else {
                    messages::verbose(&format!(
                        "Virtual environment symlink already exists at {}, skipping (use --force to reinstall)",
                        workspace_venv_path.display()
                    ));
                    return Ok(());
                }
            } else if force {
                messages::verbose(&format!(
                    "Destination {} exists and is not a symlink, removing due to --force",
                    workspace_venv_path.display()
                ));
                if workspace_venv_path.is_dir() {
                    if let Err(e) = std::fs::remove_dir_all(&workspace_venv_path) {
                        return Err(format!("Failed to remove existing directory: {}", e).into());
                    }
                } else if let Err(e) = std::fs::remove_file(&workspace_venv_path) {
                    return Err(format!("Failed to remove existing file: {}", e).into());
                }
            } else {
                return Err(format!(
                    "Destination path {} exists but is not a symlink. Use --force to remove it or install without --symlink",
                    workspace_venv_path.display()
                ).into());
            }
        }

        // Guard the section that (re)creates the mirror venv directory
        // itself with the shared lock: this is the only operation that can
        // corrupt the venv for every other workspace pointed at the same
        // mirror. Routine reuse of an already-functional venv (the common
        // case) never takes the lock.
        {
            // The lock file is a sibling of the selected mirror venv, so its
            // parent must exist before acquiring the lock. This also creates
            // the `.venvs` directory for the first pinned environment.
            if let Some(parent) = mirror_venv_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let _lock = crate::venv_lock::MirrorLock::acquire(&mirror_venv_path)?;

            // Check if mirror venv already exists and is functional; a broken mirror
            // venv (missing/dangling interpreter) is recreated regardless of --force.
            if mirror_venv_path.exists() {
                let functional = if force {
                    false
                } else {
                    venv_exists(&mirror_venv_path)
                        && existing_venv_matches_request(
                            &mirror_venv_path,
                            self.python_version.as_deref(),
                        )?
                };
                if force || !functional {
                    if force {
                        messages::verbose(&format!(
                            "Mirror virtual environment {} exists, removing due to --force",
                            mirror_venv_path.display()
                        ));
                    } else {
                        messages::info(&format!(
                            "Mirror virtual environment at {} is missing its interpreter (broken/incomplete), recreating. \
                             If this keeps happening, try `cim install pip --repair` instead of --force.",
                            mirror_venv_path.display()
                        ));
                    }
                    if let Err(e) = std::fs::remove_dir_all(&mirror_venv_path) {
                        return Err(format!(
                            "Failed to remove existing mirror virtual environment: {}",
                            e
                        )
                        .into());
                    }
                } else {
                    messages::verbose(&format!(
                        "Using existing mirror virtual environment at {}",
                        mirror_venv_path.display()
                    ));
                }
            }

            // Create mirror venv if it doesn't exist (the mirror directory
            // itself was already ensured to exist above, for the lock file).
            if !mirror_venv_path.exists() {
                run_python_venv_creation(
                    &mirror_venv_path,
                    self.python_version.as_deref(),
                    Some(&self.workspace_path),
                )?;
            }
        }

        // Create symlink from workspace to mirror
        self.create_symlink(&workspace_venv_path, &mirror_venv_path)?;

        messages::verbose("Virtual environment symlink created successfully");
        Ok(())
    }

    /// Create symlink from workspace to mirror (cross-platform)
    #[cfg(unix)]
    fn create_symlink(
        &self,
        workspace_path: &Path,
        mirror_path: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::symlink;

        // Ensure workspace parent directory exists
        if let Some(parent) = workspace_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        if let Err(e) = symlink(mirror_path, workspace_path) {
            return Err(format!("Failed to create symlink: {}", e).into());
        }

        messages::verbose(&format!(
            "Created symlink: {} -> {}",
            workspace_path.display(),
            mirror_path.display()
        ));
        Ok(())
    }

    #[cfg(windows)]
    fn create_symlink(
        &self,
        workspace_path: &Path,
        mirror_path: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::windows::fs::symlink_dir;

        // Ensure workspace parent directory exists
        if let Some(parent) = workspace_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        if let Err(e) = symlink_dir(mirror_path, workspace_path) {
            return Err(format!("Failed to create directory junction: {}", e).into());
        }

        messages::verbose(&format!(
            "Created directory junction: {} -> {}",
            workspace_path.display(),
            mirror_path.display()
        ));
        Ok(())
    }
}

fn mirror_venv_dir_for_request(mirror_path: &Path, python_version: Option<&str>) -> PathBuf {
    match python_version {
        Some(version) => mirror_path
            .join(".venvs")
            .join(format!("python-{}", version.replace('.', "-"))),
        None => mirror_path.join(".venv"),
    }
}

/// Get the platform-specific path to a venv's bin/Scripts directory.
///
/// `venv_dir` is the venv directory itself (e.g. `<workspace>/.venv`,
/// `<workspace>/.cim/<git>/.venv`), not a base directory to append `.venv` to.
pub(crate) fn get_venv_bin_dir(venv_dir: &Path) -> PathBuf {
    venv_dir.join({
        #[cfg(windows)]
        {
            "Scripts"
        }

        #[cfg(not(windows))]
        {
            "bin"
        }
    })
}

/// Get the platform-specific Python executable path inside a venv (see
/// [`get_venv_bin_dir`] for what `venv_dir` means).
pub(crate) fn get_venv_python_path(venv_dir: &Path) -> PathBuf {
    get_venv_bin_dir(venv_dir).join({
        #[cfg(windows)]
        {
            "python.exe"
        }

        #[cfg(not(windows))]
        {
            "python3"
        }
    })
}

/// Check if `venv_dir` holds a functional virtual environment.
pub(crate) fn venv_exists(venv_dir: &Path) -> bool {
    dsdk_cli::workspace::venv_dir_is_functional(venv_dir)
}

/// Resolve the workspace's default venv directory, honoring a manifest's
/// `direnv.venv_path` if set (defaults to `.venv`). Only applies to the
/// single workspace-wide venv used for docs/`python-dependencies.yml`
/// profiles -- per-git venvs (`workspace::git_venv_path`) always use a
/// literal `.venv` regardless of this setting.
pub(crate) fn resolve_venv_dir(
    workspace_path: &Path,
    direnv_cfg: Option<&config::DirenvConfig>,
) -> PathBuf {
    let venv_dir_name = direnv_cfg
        .map(|c| c.venv_path_or_default())
        .unwrap_or(".venv");
    workspace_path.join(venv_dir_name)
}

/// Get the platform-specific Python interpreter command.
fn python_command() -> &'static str {
    if cfg!(windows) {
        "python"
    } else {
        "python3"
    }
}

fn symlink_targets(link: &Path, expected_target: &Path) -> io::Result<bool> {
    let actual = std::fs::read_link(link)?;
    let actual = if actual.is_absolute() {
        actual
    } else {
        link.parent().unwrap_or_else(|| Path::new(".")).join(actual)
    };
    Ok(actual == expected_target)
}

fn process_output_details(output: &std::process::Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
        (true, true) => "command produced no output".to_string(),
        (true, false) => stderr.trim().to_string(),
        (false, true) => stdout.trim().to_string(),
        (false, false) => format!("{}\n{}", stdout.trim(), stderr.trim()),
    }
}

fn read_python_version(python: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let output = std::process::Command::new(python)
        .args([
            "-c",
            "import sys; tags={'alpha':'a','beta':'b','candidate':'rc'}; v=f'{sys.version_info.major}.{sys.version_info.minor}.{sys.version_info.micro}'; print(v if sys.version_info.releaselevel == 'final' else v + tags[sys.version_info.releaselevel] + str(sys.version_info.serial))",
        ])
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "Failed to query Python interpreter {}: {}",
            python.display(),
            process_output_details(&output)
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn python_version_matches(
    actual: &str,
    requested: &str,
) -> Result<bool, Box<dyn std::error::Error>> {
    let Ok(actual) = config::parse_python_version_pin(actual) else {
        return Ok(false);
    };
    let requested = config::parse_python_version_pin(requested)?;
    Ok(actual.0 == requested.0
        && actual.1 == requested.1
        && requested.2.is_none_or(|patch| actual.2 == Some(patch)))
}

/// Return `true` when a pinned venv is healthy and matches the request.
/// `false` means it is broken and can be recreated. A healthy version mismatch
/// is an error because replacing it requires an explicit `--force`.
fn existing_venv_matches_request(
    venv_dir: &Path,
    requested: Option<&str>,
) -> Result<bool, Box<dyn std::error::Error>> {
    let Some(requested) = requested else {
        return Ok(true);
    };

    let python = get_venv_python_path(venv_dir);
    let actual = match read_python_version(&python) {
        Ok(version) => version,
        Err(_) => return Ok(false),
    };
    if python_version_matches(&actual, requested)? {
        Ok(true)
    } else {
        Err(format!(
            "Virtual environment at {} uses Python {}, but this manifest requires Python {}. \
             Re-run with --force to replace it explicitly.",
            venv_dir.display(),
            actual,
            requested
        )
        .into())
    }
}

/// Resolve the absolute path of the system Python interpreter that the stdlib
/// venv path would use, so the uv backend can be pinned to the same one.
///
/// Returns `None` if the interpreter cannot be located, in which case uv falls
/// back to its own interpreter discovery.
fn resolve_system_python() -> Option<PathBuf> {
    let output = std::process::Command::new(python_command())
        .args(["-c", "import sys; print(sys.executable)"])
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

fn resolve_installed_python(
    request: &str,
    search_path: Option<&Path>,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let (major, minor, patch) = config::parse_python_version_pin(request)?;
    #[cfg(not(windows))]
    let _ = patch;
    let mut candidates: Vec<(String, Vec<String>)> = Vec::new();

    #[cfg(windows)]
    {
        let launcher_request = match patch {
            Some(patch) => format!("-V:{}.{}.{}", major, minor, patch),
            None => format!("-V:{}.{}", major, minor),
        };
        candidates.push(("py".to_string(), vec![launcher_request]));
        candidates.push(("python".to_string(), Vec::new()));
    }
    #[cfg(not(windows))]
    {
        candidates.push((format!("python{}.{}", major, minor), Vec::new()));
        candidates.push((python_command().to_string(), Vec::new()));
        candidates.push(("python".to_string(), Vec::new()));
    }

    for (program, prefix_args) in candidates {
        let mut command = std::process::Command::new(&program);
        command
            .args(&prefix_args)
            .args(["-c", "import sys; print(sys.executable)"]);
        if let Some(search_path) = search_path {
            command.current_dir(search_path);
        }
        let output = command.output();
        let Ok(output) = output else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let path_text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let path = PathBuf::from(path_text);
        let Ok(actual) = read_python_version(&path) else {
            continue;
        };
        if python_version_matches(&actual, request)? {
            return Ok(path);
        }
    }

    Err(format!(
        "Python {} is required by sdk.yml but no matching installed interpreter was found. \
         Install it with uv, pyenv, your OS package manager, or another Python version manager.",
        request
    )
    .into())
}

fn resolve_python_for_repair(
    request: &str,
    workspace_path: Option<&Path>,
) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
    if !uv_available() {
        return Ok(Some(resolve_installed_python(request, workspace_path)?));
    }

    let mut last_error = String::new();
    for selection in ["--system", "--managed-python"] {
        let output = std::process::Command::new("uv")
            .args(["python", "find", "--no-project", selection, request])
            .output()?;
        if !output.status.success() {
            last_error = String::from_utf8_lossy(&output.stderr).trim().to_string();
            continue;
        }
        let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if path.is_empty() {
            continue;
        }
        let path = PathBuf::from(path);
        let actual = read_python_version(&path)?;
        if python_version_matches(&actual, request)? {
            return Ok(Some(path));
        }
    }

    Err(format!(
        "Could not resolve requested Python {} for repair: {}",
        request,
        if last_error.is_empty() {
            "no matching system or managed interpreter found"
        } else {
            &last_error
        }
    )
    .into())
}

/// Check whether the `uv` binary is available on PATH.
///
/// When present, uv is used as a faster, drop-in backend for creating virtual
/// environments and installing packages. uv produces a standard PEP 405 venv,
/// so the resulting environment is interchangeable with one created by
/// `python3 -m venv`. When absent, cim falls back to the stdlib venv + pip path.
fn uv_available() -> bool {
    std::process::Command::new("uv")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// Which tool cim uses to create venvs and install packages into them.
///
/// This is the single place that decides uv-vs-pip: both venv creation and
/// package installation go through it, so the two can no longer drift out of
/// sync the way two independent `uv_available()` checks could.
enum PythonBackend {
    Uv { python: Option<String> },
    Pip { python: Option<PathBuf> },
}

impl PythonBackend {
    /// Detect the backend and resolve an installed interpreter when required.
    /// Unpinned work falls back to the historical host `python3` path.
    fn resolve(
        request: Option<&str>,
        search_path: Option<&Path>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        if uv_available() {
            let python = if let Some(request) = request {
                Some(request.to_string())
            } else {
                resolve_system_python().map(|path| path.to_string_lossy().into_owned())
            };
            Ok(PythonBackend::Uv { python })
        } else if let Some(request) = request {
            Ok(PythonBackend::Pip {
                python: Some(resolve_installed_python(request, search_path)?),
            })
        } else {
            Ok(PythonBackend::Pip { python: None })
        }
    }

    /// Create a venv at `venv_path` (the venv directory itself, not a base
    /// directory -- see [`get_venv_bin_dir`]).
    fn create_venv(&self, venv_path: &Path) -> Result<(), Box<dyn std::error::Error>> {
        match self {
            // `uv venv` creates a standard venv. By default uv does not
            // install pip into it (it expects callers to use `uv pip
            // install`), but the generated Makefiles activate the venv and
            // invoke plain `pip install`, so pip must be physically present.
            // `--seed` installs pip/setuptools/wheel, matching the ensurepip
            // step the stdlib fallback below performs.
            //
            // Pinned work delegates the exact request to uv, including uv's
            // normal interpreter acquisition policy. Unpinned work keeps the
            // historical host-python behavior so adding uv does not change
            // which interpreter existing manifests use.
            PythonBackend::Uv { python } => {
                let mut command = std::process::Command::new("uv");
                command.arg("venv").arg("--seed");
                if let Some(python) = python {
                    command.arg("--python").arg(python);
                }
                let output = command.arg(venv_path).output()?;

                if !output.status.success() {
                    return Err(format!(
                        "Failed to create virtual environment with uv:\n{}",
                        process_output_details(&output)
                    )
                    .into());
                }
                Ok(())
            }
            PythonBackend::Pip { python } => {
                let selected = python
                    .as_ref()
                    .map(|path| path.as_os_str().to_owned())
                    .unwrap_or_else(|| python_command().into());
                let output = std::process::Command::new(&selected)
                    .args(["-m", "venv"])
                    .arg(venv_path)
                    .output()?;

                if !output.status.success() {
                    return Err(format!(
                        "Failed to create virtual environment:\n{}",
                        process_output_details(&output)
                    )
                    .into());
                }

                // Bootstrap pip inside the venv.
                let venv_python = get_venv_python_path(venv_path);
                let ensurepip_output = std::process::Command::new(&venv_python)
                    .args(["-m", "ensurepip"])
                    .output()?;

                if !ensurepip_output.status.success() {
                    return Err(format!(
                        "Failed ensure pip in virtual environment:\n{}",
                        process_output_details(&ensurepip_output)
                    )
                    .into());
                }
                let upgrade_pip_output = std::process::Command::new(&venv_python)
                    .args(["-m", "pip", "install", "pip", "--upgrade"])
                    .output()?;

                if !upgrade_pip_output.status.success() {
                    return Err(format!(
                        "Failed to upgrade pip in virtual environment:\n{}",
                        process_output_details(&upgrade_pip_output)
                    )
                    .into());
                }
                Ok(())
            }
        }
    }

    /// Standard PyPI hostnames. The stdlib-pip fallback always trusts these;
    /// `uv` is additionally given the same allowance in "relaxed"/"auto" mode.
    const PYPI_HOSTS: [&'static str; 3] = ["pypi.org", "pypi.python.org", "files.pythonhosted.org"];

    /// Install `install_args` (package specifiers and/or `-r <file>` pairs)
    /// into `venv_python`'s venv. `mode` mirrors
    /// `config::get_cert_validation_mode`'s output: "strict" (default)
    /// changes nothing; "relaxed"/"auto" additionally allow `uv` to skip TLS
    /// verification for the standard PyPI hostnames via
    /// `--allow-insecure-host`, matching the trust boundary the stdlib-pip
    /// fallback already applies unconditionally via `--trusted-host`.
    fn pip_install(
        &self,
        venv_python: &Path,
        install_args: &[String],
        cwd: &Path,
        mode: &str,
    ) -> Result<std::process::ExitStatus, Box<dyn std::error::Error>> {
        // Don't pass `--python <path>` to `uv pip install`: uv resolves it by
        // the interpreter's real (symlink-followed) identity, so two venvs
        // seeded from the same underlying system python (e.g. one in the
        // mirror, one local) can make uv confuse them. Setting `VIRTUAL_ENV`
        // to this venv's root -- the same signal `source .venv/bin/activate`
        // sends -- is the unambiguous way to pin uv (and pip) at this exact
        // venv instead.
        //
        // That alone isn't sufficient, though: uv also caches "is this
        // package already satisfied" keyed by the underlying interpreter's
        // identity rather than by the specific venv directory. Two venvs
        // seeded from the same system python (very common with cim's
        // mirror+local venvs) can make uv report a package as already
        // installed ("Checked N packages", no actual change) when it's only
        // present in the *other* venv, silently leaving this one without it
        // despite a reported success. `--refresh` forces uv to re-verify
        // against the real target instead of trusting that stale cache.
        // Confirmed necessary and sufficient by reproducing the bug end to
        // end: without --refresh a package installed into a --symlink mirror
        // venv was reported as already satisfied (and never actually
        // installed) after `--force` recreated a local venv from the same
        // system python; with --refresh it installed correctly.
        let venv_dir = venv_python
            .parent() // bin/ or Scripts/
            .and_then(Path::parent); // the venv root itself
        match self {
            PythonBackend::Uv { .. } => {
                pip_install_uv(venv_python, install_args, cwd, mode, venv_dir)
            }
            PythonBackend::Pip { .. } => pip_install_pip(venv_python, install_args, cwd, venv_dir),
        }
    }
}

fn pip_install_uv(
    venv_python: &Path,
    install_args: &[String],
    cwd: &Path,
    mode: &str,
    venv_dir: Option<&Path>,
) -> Result<std::process::ExitStatus, Box<dyn std::error::Error>> {
    let mut command = std::process::Command::new("uv");
    command.args(["pip", "install", "--system-certs", "--refresh"]);
    match venv_dir {
        Some(venv_dir) => {
            command.env("VIRTUAL_ENV", venv_dir);
        }
        // Should never happen (venv_python always has bin/../ as parent),
        // but fall back to --python rather than letting uv guess with no
        // target at all.
        None => {
            command.arg("--python").arg(venv_python);
        }
    }
    if mode == "relaxed" || mode == "auto" {
        for host in PythonBackend::PYPI_HOSTS {
            command.arg("--allow-insecure-host").arg(host);
        }
    }
    messages::verbose(&format!(
        "Running: VIRTUAL_ENV={} uv pip install --system-certs --refresh {}",
        venv_dir
            .map(|d| d.display().to_string())
            .unwrap_or_default(),
        install_args.join(" ")
    ));
    command
        .args(install_args)
        .current_dir(cwd)
        .status()
        .map_err(|e| -> Box<dyn std::error::Error> {
            format!(
                "Could not finish setting up Python packages: failed to execute uv: {}",
                e
            )
            .into()
        })
}

fn pip_install_pip(
    venv_python: &Path,
    install_args: &[String],
    cwd: &Path,
    venv_dir: Option<&Path>,
) -> Result<std::process::ExitStatus, Box<dyn std::error::Error>> {
    messages::verbose(&format!(
        "Running: {} -m pip install {}",
        venv_python.display(),
        install_args.join(" ")
    ));
    let mut command = std::process::Command::new(venv_python);
    if let Some(venv_dir) = venv_dir {
        command.env("VIRTUAL_ENV", venv_dir);
    }
    command
        .args(["-m", "pip", "install"])
        .arg("--trusted-host")
        .arg(PythonBackend::PYPI_HOSTS[0])
        .arg("--trusted-host")
        .arg(PythonBackend::PYPI_HOSTS[1])
        .arg("--trusted-host")
        .arg(PythonBackend::PYPI_HOSTS[2])
        .args(install_args)
        .current_dir(cwd)
        .status()
        .map_err(|e| -> Box<dyn std::error::Error> {
            format!(
                "Could not finish setting up Python packages: failed to execute pip: {}",
                e
            )
            .into()
        })
}

/// Create a Python venv at the given directory (the venv directory itself,
/// not a base directory -- see [`get_venv_bin_dir`]).
fn run_python_venv_creation(
    venv_path: &Path,
    python_version: Option<&str>,
    search_path: Option<&Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    messages::status(&format!(
        "Creating Python virtual environment at {}...",
        venv_path.display()
    ));

    PythonBackend::resolve(python_version, search_path)?.create_venv(venv_path)?;

    messages::verbose("Virtual environment created successfully");
    Ok(())
}

/// Attempt to repair `venv_dir` without deleting anything installed in its
/// `site-packages` -- used by `cim install pip --repair` (see
/// `handle_pip_repair`) before that command ever resorts to a full
/// wipe-and-recreate.
///
/// The common breakage this fixes: a venv's own interpreter (`bin/python3`
/// etc.) is a symlink into whatever python installation created it, so
/// upgrading or removing that installation leaves a dangling symlink even
/// though `pyvenv.cfg` and `site-packages` are still perfectly intact.
/// Repointing the interpreter at the requested Python (or the system Python
/// for unpinned work) and re-running `ensurepip` brings the venv back to life
/// without touching any already-installed third-party package.
///
/// Returns `Ok(true)` if the venv is functional after the attempt (whether
/// or not repair was actually needed), `Ok(false)` if it's still broken and
/// a full recreate is required.
pub(crate) fn repair_venv_in_place(venv_dir: &Path) -> Result<bool, Box<dyn std::error::Error>> {
    repair_venv_in_place_with_python(venv_dir, None, None)
}

fn repair_venv_in_place_with_python(
    venv_dir: &Path,
    python_version: Option<&str>,
    workspace_path: Option<&Path>,
) -> Result<bool, Box<dyn std::error::Error>> {
    if dsdk_cli::workspace::venv_is_deeply_functional(venv_dir) {
        return existing_venv_matches_request(venv_dir, python_version);
    }

    if let Some(stale_home) = dsdk_cli::workspace::pyvenv_cfg_stale_home(venv_dir) {
        messages::verbose(&format!(
            "In-place repair: pyvenv.cfg home '{}' no longer exists, repointing interpreter",
            stale_home.display()
        ));
    }

    let selected_python = match python_version {
        Some(request) => resolve_python_for_repair(request, workspace_path)?,
        None => resolve_system_python(),
    };
    let Some(system_python) = selected_python else {
        return Ok(false);
    };

    let python_exe = get_venv_python_path(venv_dir);
    if python_exe.symlink_metadata().is_ok() {
        std::fs::remove_file(&python_exe)?;
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&system_python, &python_exe)?;
    #[cfg(windows)]
    std::fs::copy(&system_python, &python_exe)?;

    if let Some(parent) = system_python.parent() {
        rewrite_pyvenv_cfg_home(venv_dir, parent);
    }

    // Re-bootstrap pip. This reinstalls pip itself but never touches
    // anything else already present in site-packages.
    let ensurepip_output = std::process::Command::new(&python_exe)
        .args(["-m", "ensurepip", "--upgrade"])
        .output()?;
    if !ensurepip_output.status.success() {
        messages::verbose(&format!(
            "In-place repair: ensurepip reported an issue:\n{}",
            String::from_utf8_lossy(&ensurepip_output.stderr)
        ));
    }

    if dsdk_cli::workspace::venv_is_deeply_functional(venv_dir) {
        existing_venv_matches_request(venv_dir, python_version)
    } else {
        Ok(false)
    }
}

/// Rewrite `pyvenv.cfg`'s `home = ` line to `new_home`, if present. Best
/// effort only: failing to update it doesn't break anything cim itself
/// reads, it would just leave the file slightly inconsistent with the
/// freshly relinked interpreter for external tooling that inspects it.
fn rewrite_pyvenv_cfg_home(venv_dir: &Path, new_home: &Path) {
    let cfg_path = venv_dir.join("pyvenv.cfg");
    let Ok(contents) = std::fs::read_to_string(&cfg_path) else {
        return;
    };
    let rewritten = contents
        .lines()
        .map(|line| match line.split_once('=') {
            Some((key, _)) if key.trim() == "home" => format!("home = {}", new_home.display()),
            _ => line.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n");
    if let Err(e) = std::fs::write(&cfg_path, rewritten + "\n") {
        messages::verbose(&format!(
            "In-place repair: failed to update pyvenv.cfg: {}",
            e
        ));
    }
}

/// Create a Python virtual environment at the given venv directory.
pub(crate) fn create_virtual_environment(
    venv_path: &Path,
    python_version: Option<&str>,
    search_path: Option<&Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    if venv_exists(venv_path) {
        if existing_venv_matches_request(venv_path, python_version)? {
            messages::info(&format!(
                "Virtual environment already exists at {}",
                venv_path.display()
            ));
            return Ok(());
        }
        std::fs::remove_dir_all(venv_path)?;
    }

    run_python_venv_creation(venv_path, python_version, search_path)
}

/// Detect if we're running in a container environment
pub(crate) fn is_container_environment() -> bool {
    // Check for common container indicators
    std::path::Path::new("/.dockerenv").exists()
        || std::env::var("container").is_ok()
        || std::fs::read_to_string("/proc/1/cgroup")
            .map(|content| content.contains("docker") || content.contains("containerd"))
            .unwrap_or(false)
}

/// Check if sphinx-build is available in system PATH
pub(crate) fn is_sphinx_available() -> bool {
    std::process::Command::new("sphinx-build")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// Ensure documentation dependencies are available in virtual environment
pub(crate) fn ensure_docs_dependencies(
    workspace_path: &Path,
    direnv_cfg: Option<&config::DirenvConfig>,
    python_version: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    // In container environments, check if sphinx is globally available
    if is_container_environment() && python_version.is_none() {
        if is_sphinx_available() {
            messages::status("Container environment detected. Using system sphinx-build.");
            return Ok(());
        } else {
            return Err("Sphinx not found in container. Install with: apt-get install python3-sphinx or pip3 install sphinx".into());
        }
    }

    let venv_dir = resolve_venv_dir(workspace_path, direnv_cfg);

    // Check if virtual environment exists and has sphinx-build
    if venv_exists(&venv_dir) {
        let version_matches = existing_venv_matches_request(&venv_dir, python_version)?;
        let sphinx_build_name = if cfg!(windows) {
            "sphinx-build.exe"
        } else {
            "sphinx-build"
        };
        let sphinx_build_path = get_venv_bin_dir(&venv_dir).join(sphinx_build_name);
        if version_matches && sphinx_build_path.exists() {
            // Virtual environment exists and has sphinx, we're good
            return Ok(());
        }
    }

    messages::status("Documentation dependencies not found. Setting up virtual environment...");

    // Create virtual environment if it doesn't exist
    create_virtual_environment(&venv_dir, python_version, Some(workspace_path))?;

    // Install required packages
    let python_deps_path = workspace_path.join(PYTHON_DEPS_FILE);

    // Load Python dependencies configuration and determine which profile to use
    let (packages, profile_source) = match config::load_python_dependencies(&python_deps_path) {
        Ok(python_deps) => {
            // For documentation, prefer 'docs' profile, then default profile
            let profile_name = if python_deps.profiles.contains_key("docs") {
                "docs"
            } else {
                &python_deps.default
            };

            if let Some(profile) = python_deps.profiles.get(profile_name) {
                let source = format!("profile '{}' from python-dependencies.yml", profile_name);
                (profile.packages.clone(), source)
            } else {
                messages::info(&format!(
                    "Profile '{}' not found in python-dependencies.yml",
                    profile_name
                ));
                messages::info("Falling back to hardcoded documentation packages");
                // Fallback to hardcoded packages
                let packages = vec![
                    "sphinx".to_string(),
                    "sphinx-rtd-theme".to_string(),
                    "myst-parser".to_string(),
                    "sphinx-autobuild".to_string(),
                ];
                (packages, "hardcoded defaults".to_string())
            }
        }
        Err(e) => {
            messages::info(&format!("Could not load python-dependencies.yml: {}", e));
            messages::info("Falling back to hardcoded documentation packages");
            // Fallback to hardcoded packages
            let packages = vec![
                "sphinx".to_string(),
                "sphinx-rtd-theme".to_string(),
                "myst-parser".to_string(),
                "sphinx-autobuild".to_string(),
            ];
            (packages, "hardcoded defaults".to_string())
        }
    };

    messages::status(&format!(
        "Installing documentation dependencies from {}",
        profile_source
    ));
    install_pip_packages(&packages, None, direnv_cfg, None)?;
    Ok(())
}

/// Resolve a workspace path from an optional override, falling back to the
/// current workspace, and verify a virtual environment exists in it. Returns
/// the resolved workspace path alongside its venv's python interpreter.
fn resolve_venv_python(
    workspace_path_override: Option<&Path>,
    direnv_cfg: Option<&config::DirenvConfig>,
) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
    let workspace_path = match workspace_path_override {
        Some(path) => path.to_path_buf(),
        None => match get_current_workspace() {
            Ok(path) => path,
            Err(_) => {
                return Err(
                    "Could not finish setting up Python packages: workspace not found".into(),
                );
            }
        },
    };

    let venv_dir = resolve_venv_dir(&workspace_path, direnv_cfg);
    if !venv_exists(&venv_dir) {
        return Err(
            "Could not finish setting up Python packages: virtual environment not found".into(),
        );
    }

    let venv_python = get_venv_python_path(&venv_dir);
    Ok((workspace_path, venv_python))
}

/// Run a pip install into the given venv with the supplied trailing arguments
/// (package specifiers and/or `-r <file>` pairs). See
/// [`PythonBackend::pip_install`] for how the uv-vs-pip backend and
/// `cert_validation` are applied.
///
/// `cwd` is set as the subprocess's working directory. This matters because
/// requirements files may contain local relative-path package specs and both
/// `uv` and `pip` resolve such paths relative to the invoking process's cwd,
/// not relative to the requirements file's own location. Without pinning `cwd`
/// explicitly, resolution would depend on whatever directory the user happened
/// to invoke `cim` from.
fn run_pip_install(
    venv_python: &Path,
    install_args: &[String],
    cwd: &Path,
    cert_validation: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (mode, show_warning) = config::get_cert_validation_mode(cert_validation);
    if show_warning {
        messages::info(&format!(
            "cert_validation = \"{}\" (from ~/.config/cim/config.toml) relaxes TLS verification for Python package installs.",
            mode
        ));
    }

    let status = PythonBackend::resolve(None, Some(cwd))?.pip_install(
        venv_python,
        install_args,
        cwd,
        &mode,
    )?;

    if !status.success() {
        return Err(format!(
            "Could not finish setting up Python packages: installation failed with exit code: {}",
            status
        )
        .into());
    }

    Ok(())
}

/// Helper function to install pip packages
pub(crate) fn install_pip_packages(
    packages: &[String],
    workspace_path_override: Option<&Path>,
    direnv_cfg: Option<&config::DirenvConfig>,
    cert_validation: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    if packages.is_empty() {
        messages::info("No Python packages to install");
        return Ok(());
    }

    let (workspace_path, venv_python) = resolve_venv_python(workspace_path_override, direnv_cfg)?;
    messages::verbose(&format!(
        "Using virtual environment python: {}",
        venv_python.display()
    ));

    run_pip_install(&venv_python, packages, &workspace_path, cert_validation)?;

    messages::verbose("Successfully installed Python packages in virtual environment");
    Ok(())
}

/// Build the trailing `-r <abs-path>` arguments for a list of requirements
/// files, resolving each path relative to the workspace root. Returns an error
/// if any file is missing.
fn build_requirements_args(
    requirements: &[String],
    workspace_path: &Path,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut install_args: Vec<String> = Vec::with_capacity(requirements.len() * 2);
    for req in requirements {
        let req_path = workspace_path.join(req);
        if !req_path.exists() {
            return Err(format!(
                "Could not finish setting up Python packages: requirements file not found: {}",
                req_path.display()
            )
            .into());
        }
        install_args.push("-r".to_string());
        install_args.push(req_path.to_string_lossy().into_owned());
    }
    Ok(install_args)
}

/// Install packages listed in one or more `requirements.txt` files into the
/// workspace virtual environment. Paths are resolved relative to the workspace
/// root. Missing files are reported as errors.
pub(crate) fn install_pip_requirements(
    requirements: &[String],
    workspace_path: &Path,
    direnv_cfg: Option<&config::DirenvConfig>,
    cert_validation: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    if requirements.is_empty() {
        return Ok(());
    }

    let (_, venv_python) = resolve_venv_python(Some(workspace_path), direnv_cfg)?;
    let install_args = build_requirements_args(requirements, workspace_path)?;

    messages::verbose(&format!(
        "Using virtual environment python: {}",
        venv_python.display()
    ));

    run_pip_install(&venv_python, &install_args, workspace_path, cert_validation)?;

    messages::verbose("Successfully installed Python requirements in virtual environment");
    Ok(())
}

/// Create (or reuse) an isolated virtual environment for a single git and
/// install its `requirements.txt` files into it.
///
/// The venv lives at `<workspace>/.cim/<git-name>/.venv` (see
/// [`dsdk_cli::workspace::git_venv_path`]). Requirement paths are resolved
/// relative to the git's own checkout directory (`<workspace>/<git-name>`), so
/// `python-deps: scripts/requirements.txt` refers to the file inside that
/// repository. With `force`, an existing venv is recreated.
pub(crate) fn install_git_python_deps(
    workspace_path: &Path,
    git_name: &str,
    requirements: &[String],
    force: bool,
    python_version: Option<&str>,
    cert_validation: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    if requirements.is_empty() {
        return Ok(());
    }

    // Validate requirements files up front before any venv side effects.
    // Paths are relative to the git's checkout directory.
    let git_checkout = workspace_path.join(git_name);
    let install_args = build_requirements_args(requirements, &git_checkout)?;

    let venv_path = dsdk_cli::workspace::git_venv_path(workspace_path, git_name);
    let venv_base = venv_path
        .parent()
        .expect("git_venv_path always has a parent")
        .to_path_buf();

    if venv_path.exists() {
        if force {
            messages::verbose(&format!(
                "Virtual environment for '{}' exists, removing due to --force",
                git_name
            ));
            std::fs::remove_dir_all(&venv_path)?;
        } else {
            if venv_exists(&venv_path) && existing_venv_matches_request(&venv_path, python_version)?
            {
                messages::verbose(&format!(
                    "Virtual environment for '{}' already exists at {}, reusing (use --force to reinstall)",
                    git_name,
                    venv_path.display()
                ));
            } else {
                messages::info(&format!(
                    "Virtual environment for '{}' exists but is missing/broken, recreating",
                    git_name
                ));
                std::fs::remove_dir_all(&venv_path)?;
            }
        }
    }

    std::fs::create_dir_all(&venv_base)?;

    if !venv_exists(&venv_path) {
        run_python_venv_creation(&venv_path, python_version, Some(workspace_path))?;
    }

    let venv_python = get_venv_python_path(&venv_path);
    messages::verbose(&format!(
        "Installing Python requirements for '{}' into {}",
        git_name,
        venv_path.display()
    ));
    run_pip_install(&venv_python, &install_args, workspace_path, cert_validation)?;

    messages::verbose(&format!(
        "Successfully installed Python requirements for '{}'",
        git_name
    ));
    Ok(())
}

/// List available Python dependency profiles
pub(crate) fn list_available_profiles(python_deps_path: &Path) {
    match config::load_python_dependencies(python_deps_path) {
        Ok(python_deps) => {
            messages::status("Available Python dependency profiles in this workspace:\n");

            // Sort profiles for consistent output
            let mut profile_names: Vec<_> = python_deps.profiles.keys().collect();
            profile_names.sort();

            for profile_name in profile_names {
                if let Some(profile) = python_deps.profiles.get(profile_name) {
                    let is_default = profile_name == &python_deps.default;
                    let default_marker = if is_default { " (default)" } else { "" };

                    messages::status(&format!("  {}{}", profile_name, default_marker));

                    if profile.packages.is_empty() {
                        messages::status("    No packages");
                    } else {
                        messages::status(&format!("    Packages: {}", profile.packages.join(", ")));
                    }
                    messages::status("");
                }
            }

            messages::status("Usage:");
            messages::status(&format!(
                "  cim install pip                   # Use default profile ({})",
                python_deps.default
            ));
            messages::status("  cim install pip -p <PROFILE>      # Use specific profile");
            messages::status(
                "  cim install pip -p dev,docs       # Use multiple profiles (comma-separated)",
            );
        }
        Err(e) => {
            messages::error(&format!("Error loading python-dependencies.yml: {}", e));
        }
    }
}

/// Shared options for installing Python packages into a workspace's (or
/// the mirror's) virtual environment, grouped to keep
/// `install_pip_from_workspace`/`install_python_packages_from_file` from
/// each needing a long list of positional parameters.
pub(crate) struct PipInstallOptions<'a> {
    pub(crate) force: bool,
    pub(crate) symlink: bool,
    pub(crate) profile_override: Option<&'a str>,
    pub(crate) mirror_path: &'a Path,
    pub(crate) direnv_cfg: Option<&'a config::DirenvConfig>,
    pub(crate) python_version: Option<&'a str>,
    pub(crate) cert_validation: Option<&'a str>,
}

/// Install Python packages from python-dependencies.yml file
pub(crate) fn install_python_packages_from_file(
    python_deps_path: &Path,
    workspace_path: &Path,
    opts: &PipInstallOptions,
) -> Result<(), Box<dyn std::error::Error>> {
    let python_deps = match config::load_python_dependencies(python_deps_path) {
        Ok(deps) => deps,
        Err(e) => {
            return Err(format!("Could not load {}: {}", python_deps_path.display(), e).into());
        }
    };

    let profile_names = resolve_profile_names(&python_deps, opts.profile_override);
    validate_profiles(&python_deps, &profile_names)?;

    create_workspace_venv(
        workspace_path,
        opts.mirror_path,
        opts.direnv_cfg,
        opts.python_version,
        opts.force,
        opts.symlink,
    )?;
    announce_profiles_in_use(&profile_names);

    let (packages, requirements) = collect_profile_packages(&python_deps, &profile_names);

    install_collected_python_deps(
        &packages,
        &requirements,
        &profile_names,
        workspace_path,
        opts.direnv_cfg,
        opts.cert_validation,
    )
}

/// Determine which profiles to use: command-line override or the config's
/// own default. Supports comma-separated overrides like "dev,docs".
fn resolve_profile_names<'a>(
    python_deps: &'a config::PythonDependencies,
    profile_override: Option<&'a str>,
) -> Vec<&'a str> {
    if let Some(override_str) = profile_override {
        override_str.split(',').map(|s| s.trim()).collect()
    } else {
        vec![python_deps.default.as_str()]
    }
}

/// Validate profiles before doing any side effects.
fn validate_profiles(
    python_deps: &config::PythonDependencies,
    profile_names: &[&str],
) -> Result<(), Box<dyn std::error::Error>> {
    let invalid_profiles: Vec<&str> = profile_names
        .iter()
        .filter(|name| !python_deps.profiles.contains_key(**name))
        .copied()
        .collect();

    if invalid_profiles.is_empty() {
        return Ok(());
    }

    Err(format!(
        "Profile(s) not found in python-dependencies.yml: {}. Available profiles: {}",
        invalid_profiles.join(", "),
        python_deps
            .profiles
            .keys()
            .map(|k| k.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    )
    .into())
}

/// Create (or reuse) the workspace's virtual environment, honoring a
/// custom `direnv.venv_path` if the manifest sets one.
fn create_workspace_venv(
    workspace_path: &Path,
    mirror_path: &Path,
    direnv_cfg: Option<&config::DirenvConfig>,
    python_version: Option<&str>,
    force: bool,
    symlink: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut venv_manager =
        VenvManager::new(workspace_path.to_path_buf(), mirror_path.to_path_buf());
    if let Some(cfg) = direnv_cfg {
        venv_manager = venv_manager.with_venv_dir_name(cfg.venv_path_or_default().to_string());
    }
    venv_manager = venv_manager.with_python_version(python_version);

    venv_manager
        .create_venv(force, symlink)
        .map_err(|e| format!("Error creating virtual environment: {}", e).into())
}

fn announce_profiles_in_use(profile_names: &[&str]) {
    if profile_names.len() == 1 {
        messages::verbose(&format!("Using Python profile: {}", profile_names[0]));
    } else {
        messages::verbose(&format!(
            "Using Python profiles: {}",
            profile_names.join(", ")
        ));
    }
}

/// Collect the unique packages and requirements files across all given
/// profiles, logging what each profile contributes.
fn collect_profile_packages(
    python_deps: &config::PythonDependencies,
    profile_names: &[&str],
) -> (Vec<String>, Vec<String>) {
    use std::collections::HashSet;
    let mut all_packages = HashSet::new();
    let mut requirements: Vec<String> = Vec::new();

    for profile_name in profile_names {
        if let Some(profile) = python_deps.profiles.get(*profile_name) {
            for package in &profile.packages {
                all_packages.insert(package.clone());
            }
            if let Some(reqs) = &profile.requirements {
                for req in reqs {
                    if !requirements.contains(req) {
                        requirements.push(req.clone());
                    }
                }
            }
            messages::verbose(&format!(
                "Profile '{}' adds {} package(s) and {} requirements file(s)",
                profile_name,
                profile.packages.len(),
                profile.requirements.as_ref().map_or(0, |r| r.len()),
            ));
        }
    }

    let mut packages: Vec<String> = all_packages.into_iter().collect();
    packages.sort();
    (packages, requirements)
}

/// Install the packages/requirements collected from the active profile(s),
/// reporting when there's nothing to do instead of running pip at all.
fn install_collected_python_deps(
    packages: &[String],
    requirements: &[String],
    profile_names: &[&str],
    workspace_path: &Path,
    direnv_cfg: Option<&config::DirenvConfig>,
    cert_validation: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    if packages.is_empty() && requirements.is_empty() {
        if profile_names.len() == 1 {
            messages::info(&format!(
                "Profile '{}' has no packages to install",
                profile_names[0]
            ));
        } else {
            messages::info(&format!(
                "Profiles '{}' have no packages to install",
                profile_names.join(", ")
            ));
        }
        return Ok(());
    }

    if !packages.is_empty() {
        messages::status(&format!(
            "Installing {} unique package(s) from {} profile(s)",
            packages.len(),
            profile_names.len()
        ));
        install_pip_packages(packages, Some(workspace_path), direnv_cfg, cert_validation)?;
    }

    if !requirements.is_empty() {
        messages::status(&format!(
            "Installing {} requirements file(s) from {} profile(s)",
            requirements.len(),
            profile_names.len()
        ));
        install_pip_requirements(requirements, workspace_path, direnv_cfg, cert_validation)?;
    }

    Ok(())
}

/// Returns the flag that makes the given package manager command
/// non-interactive (skip its own confirmation prompt), if known.
fn non_interactive_flag(command: &str) -> Option<&'static str> {
    match command.split_whitespace().next()? {
        "apt-get" | "apt" | "dnf" | "yum" | "zypper" => Some("-y"),
        "pacman" => Some("--noconfirm"),
        _ => None,
    }
}

/// Install prerequisites based on OS dependencies configuration
/// Install OS dependencies from every `os-dependencies.yml`-family file
/// found in the workspace: the primary target's own file, plus one for
/// every `extends:` ancestor that contributed one (`<target>-os-dependencies.yml`,
/// copied in verbatim by `cim init`; see `workspace::discover_dependency_files`).
///
/// These files are not merged/overlay-able -- each is installed from in
/// full, independently. Running the underlying package manager command more
/// than once (e.g. `brew install`/`apt install` for both the primary and an
/// inherited file) is expected and harmless.
///
/// Returns `true` if at least one file was found and processed.
pub(crate) fn install_os_deps_from_workspace(
    workspace_path: &Path,
    skip_prompt: bool,
    no_sudo: bool,
) -> bool {
    let files = dsdk_cli::workspace::discover_dependency_files(workspace_path, OS_DEPS_FILE);
    if files.is_empty() {
        return false;
    }

    for path in &files {
        messages::status(&format!(
            "Installing OS dependencies from {}",
            path.display()
        ));
        match config::load_os_dependencies(path) {
            Ok(os_deps) => install_prerequisites(&os_deps, skip_prompt, no_sudo),
            Err(e) => messages::error(&format!("Failed to load {}: {}", path.display(), e)),
        }
    }
    true
}

/// Install Python packages from every `python-dependencies.yml`-family file
/// found in the workspace, mirroring `install_os_deps_from_workspace`
/// above: the primary target's own file plus one per `extends:` ancestor
/// that contributed one. Each file's own `default:` profile is used unless
/// `profile_override` is given, in which case it's applied to every file
/// (falling back to that file's own profiles only if present in it).
///
/// Returns `true` if at least one file was found and processed.
pub(crate) fn install_pip_from_workspace(
    workspace_path: &Path,
    opts: &PipInstallOptions,
) -> Result<bool, Box<dyn std::error::Error>> {
    let files = dsdk_cli::workspace::discover_dependency_files(workspace_path, PYTHON_DEPS_FILE);
    if files.is_empty() {
        return Ok(false);
    }

    for path in &files {
        messages::verbose(&format!(
            "Installing Python packages from {}",
            path.display()
        ));
        install_python_packages_from_file(path, workspace_path, opts)?;
    }
    Ok(true)
}

/// Handle `cim install pip --repair`.
///
/// Tries a non-destructive in-place fix first (see [`repair_venv_in_place`])
/// and only escalates to a full wipe-and-recreate -- which reinstalls only
/// this workspace's own profile(s), not whatever any other workspace
/// sharing the mirror previously installed -- as a last resort. The
/// destructive path is delegated to `install_pip_from_workspace(...,
/// force = true, symlink = true, ...)`, which already guards mirror venv
/// (re)creation with [`crate::venv_lock::MirrorLock`] (see
/// `VenvManager::create_venv_with_symlink`).
fn handle_pip_repair(
    workspace_path: &Path,
    mirror_path: &Path,
    direnv_cfg: Option<&config::DirenvConfig>,
    python_version: Option<&str>,
    cert_validation: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mirror_venv_path = mirror_venv_dir_for_request(mirror_path, python_version);

    if !mirror_venv_path.exists() {
        return Err(format!(
            "No shared virtual environment found at {} -- nothing to repair. Run `cim install pip --symlink` first.",
            mirror_venv_path.display()
        )
        .into());
    }

    if dsdk_cli::workspace::venv_is_deeply_functional(&mirror_venv_path) {
        existing_venv_matches_request(&mirror_venv_path, python_version)?;
        messages::success(&format!(
            "Shared virtual environment at {} is already healthy.",
            mirror_venv_path.display()
        ));
        return Ok(());
    }

    if try_in_place_pip_repair(&mirror_venv_path, python_version, workspace_path) {
        return Ok(());
    }

    rebuild_mirror_venv_from_scratch(
        workspace_path,
        mirror_path,
        &mirror_venv_path,
        direnv_cfg,
        python_version,
        cert_validation,
    )
}

/// Attempt `repair_venv_in_place`; reports the outcome and returns whether
/// the venv is now healthy (so the caller can skip the destructive rebuild).
fn try_in_place_pip_repair(
    mirror_venv_path: &Path,
    python_version: Option<&str>,
    workspace_path: &Path,
) -> bool {
    let result = match python_version {
        Some(_) => {
            repair_venv_in_place_with_python(mirror_venv_path, python_version, Some(workspace_path))
        }
        None => repair_venv_in_place(mirror_venv_path),
    };
    match result {
        Ok(true) => {
            messages::success(&format!(
                "Repaired shared virtual environment at {} in place; no packages were touched.",
                mirror_venv_path.display()
            ));
            true
        }
        Ok(false) => {
            messages::info(
                "In-place repair could not fix the interpreter; rebuilding the virtual environment from scratch...",
            );
            false
        }
        Err(e) => {
            messages::info(&format!(
                "In-place repair attempt failed ({}); rebuilding the virtual environment from scratch...",
                e
            ));
            false
        }
    }
}

/// Last-resort destructive path for `cim install pip --repair`: reinstall
/// this workspace's own Python packages into a fresh mirror venv.
fn rebuild_mirror_venv_from_scratch(
    workspace_path: &Path,
    mirror_path: &Path,
    mirror_venv_path: &Path,
    direnv_cfg: Option<&config::DirenvConfig>,
    python_version: Option<&str>,
    cert_validation: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    messages::info(
        "Rebuilding the shared virtual environment from scratch. Only this workspace's Python \
         packages will be reinstalled -- other workspaces using this mirror must re-run their \
         own `cim install pip` afterward to restore their packages.",
    );

    let reinstalled_from_workspace = install_pip_from_workspace(
        workspace_path,
        &PipInstallOptions {
            force: true,   // this is the destructive last-resort path
            symlink: true, // repair only concerns the shared mirror venv
            profile_override: None,
            mirror_path,
            direnv_cfg,
            python_version,
            cert_validation,
        },
    )?;

    if !reinstalled_from_workspace {
        // No python-dependencies.yml in this workspace to reinstall from --
        // still make sure the mirror venv shell itself exists for whoever
        // installs into it next.
        let _lock = crate::venv_lock::MirrorLock::acquire(mirror_venv_path)?;
        if !dsdk_cli::workspace::venv_is_deeply_functional(mirror_venv_path) {
            if mirror_venv_path.exists() {
                std::fs::remove_dir_all(mirror_venv_path)?;
            }
            if let Some(parent) = mirror_venv_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            run_python_venv_creation(mirror_venv_path, python_version, Some(workspace_path))?;
        }
    }

    messages::success(&format!(
        "Shared virtual environment at {} rebuilt from scratch.",
        mirror_venv_path.display()
    ));
    Ok(())
}

pub(crate) fn install_prerequisites(
    os_deps: &config::OsDependencies,
    skip_prompt: bool,
    no_sudo: bool,
) {
    let (os_key, distro_name, detected_version) = detect_os_and_distro();

    let Some(os_config) = resolve_os_config(os_deps, &os_key) else {
        report_missing_os_config(os_deps, &os_key);
        return;
    };

    let Some((distro_config, found_legacy_format)) =
        resolve_distro_config(os_config, &distro_name, &detected_version)
    else {
        report_missing_distro_config(os_config, &os_key, &distro_name, &detected_version);
        return;
    };

    if found_legacy_format {
        messages::info(&format!(
            "Old os-dependencies.yml format detected for '{}'. Consider migrating to '{}-{}' format.",
            distro_name, distro_name, detected_version
        ));
    }

    // Linux package managers (apt-get, dnf, yum, etc.) typically need sudo;
    // macOS brew should NOT use sudo.
    let needs_sudo = !no_sudo && os_key.starts_with("linux");

    let mut packages = distro_config.package_manager.resolved_packages();
    packages.sort();
    announce_install_plan(
        &os_key,
        &distro_name,
        &detected_version,
        distro_config,
        &packages,
        needs_sudo,
    );

    if !confirm_os_deps_install(skip_prompt) {
        return;
    }

    // Determine the package manager's non-interactive flag, if any, so
    // `--yes` also suppresses the package manager's own prompt.
    let non_interactive_flag = if skip_prompt {
        non_interactive_flag(&distro_config.package_manager.command)
    } else {
        None
    };

    let Some((program, all_args)) =
        build_install_command(distro_config, needs_sudo, non_interactive_flag, &packages)
    else {
        messages::error("No installation command found");
        return;
    };

    messages::status(&format!("\nRunning: {} {}", program, all_args.join(" ")));
    run_os_deps_install_command(&program, &all_args, needs_sudo);
}

/// Look up the OS's config entry, falling back from an arch-specific key
/// (e.g. "linux-aarch64") to the generic "linux" one.
fn resolve_os_config<'a>(
    os_deps: &'a config::OsDependencies,
    os_key: &str,
) -> Option<&'a config::OsConfig> {
    os_deps.os_configs.get(os_key).or_else(|| {
        if os_key.starts_with("linux-") {
            os_deps.os_configs.get("linux")
        } else {
            None
        }
    })
}

fn report_missing_os_config(os_deps: &config::OsDependencies, os_key: &str) {
    messages::error(&format!("No configuration found for OS: {}", os_key));
    let available_os: Vec<String> = os_deps.os_configs.keys().cloned().collect();
    messages::status(&format!(
        "Available OS configurations: {}",
        available_os.join(", ")
    ));
}

/// Look up the distro's config entry. Priority: 1) exact match with version
/// (distro-version), 2) bare distro name (legacy). Returns whether the
/// legacy (bare-name) format was the one that matched.
// TODO: Remove backward compatibility for the bare-name format after migration period.
fn resolve_distro_config<'a>(
    os_config: &'a config::OsConfig,
    distro_name: &str,
    detected_version: &str,
) -> Option<(&'a config::DistroConfig, bool)> {
    let distro_key_with_version = format!("{}-{}", distro_name, detected_version);
    if let Some(config) = os_config.distros.get(&distro_key_with_version) {
        return Some((config, false));
    }
    os_config
        .distros
        .get(distro_name)
        .map(|config| (config, true))
}

fn report_missing_distro_config(
    os_config: &config::OsConfig,
    os_key: &str,
    distro_name: &str,
    detected_version: &str,
) {
    messages::error(&format!(
        "No configuration found for distribution: {} (version {})",
        distro_name, detected_version
    ));

    let mut available_distros: Vec<String> = os_config.distros.keys().cloned().collect();
    available_distros.sort();
    messages::status(&format!(
        "Available distributions for {}: {}",
        os_key,
        available_distros.join(", ")
    ));

    messages::info(&format!(
        "Hint: Add '{}-{}' to your os-dependencies.yml to support this OS version.",
        distro_name, detected_version
    ));
}

fn announce_install_plan(
    os_key: &str,
    distro_name: &str,
    detected_version: &str,
    distro_config: &config::DistroConfig,
    packages: &[String],
    needs_sudo: bool,
) {
    messages::status(&format!(
        "Installing packages for {}, {} {} using {}",
        os_key, distro_name, detected_version, distro_config.package_manager.command
    ));

    messages::status("\nPackages to be installed:");
    for package in packages {
        messages::status(&format!("  - {}", package));
    }

    if needs_sudo {
        messages::status(&format!(
            "\n{} This command requires sudo privileges to install system packages.",
            messages::INFO
        ));
        messages::status("  You may be prompted for your password.");
    }
}

/// Prompt for confirmation unless `skip_prompt` (`--yes`) was given. Returns
/// whether the installation should proceed.
fn confirm_os_deps_install(skip_prompt: bool) -> bool {
    if skip_prompt {
        messages::status("\nProceeding with installation (--yes flag specified)...");
        return true;
    }

    messages::status("\nDo you want to proceed with the installation of the above packages on");
    print!("your HOST OS? [y/N]: ");
    use std::io::Write;
    io::stdout().flush().unwrap();

    let mut input = String::new();
    match io::stdin().read_line(&mut input) {
        Ok(_) => {
            let input = input.trim().to_lowercase();
            if input != "y" && input != "yes" {
                messages::status("Installation cancelled.");
                return false;
            }
            true
        }
        Err(e) => {
            messages::error(&format!("Failed to read input: {}", e));
            false
        }
    }
}

/// Build the package manager invocation, prefixing it with `sudo` if needed
/// and appending the non-interactive flag (if any) and the package list.
/// Returns `None` if the configured command is empty.
fn build_install_command(
    distro_config: &config::DistroConfig,
    needs_sudo: bool,
    non_interactive_flag: Option<&'static str>,
    packages: &[String],
) -> Option<(String, Vec<String>)> {
    let mut cmd_parts: Vec<String> = Vec::new();

    let (program, initial_args): (&str, Vec<String>) = if needs_sudo {
        cmd_parts.push("sudo".to_string());
        cmd_parts.extend(
            distro_config
                .package_manager
                .command
                .split_whitespace()
                .map(String::from),
        );
        ("sudo", cmd_parts[1..].to_vec())
    } else {
        cmd_parts.extend(
            distro_config
                .package_manager
                .command
                .split_whitespace()
                .map(String::from),
        );
        (cmd_parts[0].as_str(), cmd_parts[1..].to_vec())
    };

    let mut all_args = initial_args;
    if let Some(flag) = non_interactive_flag {
        all_args.push(flag.to_string());
    }
    all_args.extend(packages.iter().cloned());

    if cmd_parts.is_empty() {
        return None;
    }

    Some((program.to_string(), all_args))
}

fn run_os_deps_install_command(program: &str, all_args: &[String], needs_sudo: bool) {
    match std::process::Command::new(program).args(all_args).status() {
        Ok(status) if status.success() => {
            messages::success("Successfully installed OS dependencies");
        }
        Ok(status) => {
            messages::error(&format!("Installation failed with exit code: {}", status));
            if needs_sudo && status.code() == Some(1) {
                messages::info(
                    "Hint: If you see 'permission denied' errors, ensure you have sudo privileges.",
                );
                messages::info("      You can skip sudo with --no-sudo if running as root or with special apt configuration.");
            }
        }
        Err(e) => {
            messages::error(&format!("Failed to execute installation command: {}", e));
            if needs_sudo {
                messages::info(
                    "Hint: Make sure 'sudo' is installed and you have permission to use it.",
                );
            }
        }
    }
}

/// Detect the current operating system, distribution, and version
/// Returns (os_key, distro, version) where:
/// - os_key: OS name with architecture (e.g., "linux-aarch64", "macos")
/// - distro: Distribution name (e.g., "ubuntu", "fedora", "macos")
/// - version: Version string (e.g., "24.04", "42", "any")
pub(crate) fn detect_os_and_distro() -> (String, String, String) {
    #[cfg(target_os = "linux")]
    {
        let mut distro = String::from("unknown");
        let mut version = String::from("unknown");

        // Try to read /etc/os-release to detect Linux distribution and version
        if let Ok(contents) = std::fs::read_to_string("/etc/os-release") {
            for line in contents.lines() {
                if line.starts_with("ID=") {
                    distro = line
                        .strip_prefix("ID=")
                        .unwrap_or("unknown")
                        .trim_matches('"')
                        .to_string();
                } else if line.starts_with("VERSION_ID=") {
                    version = line
                        .strip_prefix("VERSION_ID=")
                        .unwrap_or("unknown")
                        .trim_matches('"')
                        .to_string();
                }
            }
        }

        // Build architecture-aware OS key (e.g., "linux-aarch64", "linux-x86_64")
        let os_key = format!("linux-{}", std::env::consts::ARCH);
        (os_key, distro, version)
    }

    #[cfg(target_os = "macos")]
    {
        ("macos".to_string(), "macos".to_string(), "any".to_string())
    }

    #[cfg(target_os = "windows")]
    {
        (
            "windows".to_string(),
            "windows".to_string(),
            "any".to_string(),
        )
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        (
            "unknown".to_string(),
            "unknown".to_string(),
            "unknown".to_string(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_non_interactive_flag() {
        assert_eq!(non_interactive_flag("apt-get install"), Some("-y"));
        assert_eq!(non_interactive_flag("apt install"), Some("-y"));
        assert_eq!(non_interactive_flag("dnf install"), Some("-y"));
        assert_eq!(non_interactive_flag("yum install"), Some("-y"));
        assert_eq!(non_interactive_flag("zypper install"), Some("-y"));
        assert_eq!(non_interactive_flag("pacman -S"), Some("--noconfirm"));
        assert_eq!(non_interactive_flag("brew install"), None);
        assert_eq!(non_interactive_flag(""), None);
    }

    #[test]
    fn test_python_version_matches_minor_and_patch_requests() {
        assert!(python_version_matches("3.13.7", "3.13").unwrap());
        assert!(python_version_matches("3.13.7", "3.13.7").unwrap());
        assert!(!python_version_matches("3.13.8", "3.13.7").unwrap());
        assert!(!python_version_matches("3.14.0", "3.13").unwrap());
        assert!(!python_version_matches("3.13.7rc1", "3.13.7").unwrap());
        assert!(!python_version_matches("3.13.7a2", "3.13").unwrap());
    }

    #[test]
    fn test_mirror_venv_path_is_version_isolated() {
        let mirror = PathBuf::from("/tmp/cim-mirror");

        assert_eq!(
            mirror_venv_dir_for_request(&mirror, None),
            mirror.join(".venv")
        );
        assert_eq!(
            mirror_venv_dir_for_request(&mirror, Some("3.13")),
            mirror.join(".venvs").join("python-3-13")
        );
        assert_eq!(
            mirror_venv_dir_for_request(&mirror, Some("3.13.7")),
            mirror.join(".venvs").join("python-3-13-7")
        );
        assert_ne!(
            mirror_venv_dir_for_request(&mirror, Some("3.13")),
            mirror_venv_dir_for_request(&mirror, Some("3.14"))
        );
    }

    // Test helper function to create a temporary workspace
    fn create_test_workspace() -> (TempDir, PathBuf) {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let workspace_path = temp_dir.path().to_path_buf();
        (temp_dir, workspace_path)
    }

    #[cfg(unix)]
    fn write_fake_venv_python(venv_dir: &Path, version: &str) {
        use std::os::unix::fs::PermissionsExt;

        let python = get_venv_python_path(venv_dir);
        fs::create_dir_all(python.parent().unwrap()).unwrap();
        fs::write(&python, format!("#!/bin/sh\necho '{version}'\n")).unwrap();
        fs::set_permissions(python, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_existing_venv_accepts_matching_minor_and_rejects_different_patch() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let venv_dir = workspace_path.join(".venv");
        write_fake_venv_python(&venv_dir, "3.13.7");

        assert!(existing_venv_matches_request(&venv_dir, Some("3.13")).unwrap());
        assert!(existing_venv_matches_request(&venv_dir, Some("3.13.7")).unwrap());
        let err = existing_venv_matches_request(&venv_dir, Some("3.13.8")).unwrap_err();
        assert!(err.to_string().contains("uses Python 3.13.7"));
        assert!(err.to_string().contains("--force"));
    }

    #[cfg(unix)]
    #[test]
    fn test_broken_pinned_venv_is_repairable_but_mismatch_is_not() {
        use std::os::unix::fs::PermissionsExt;

        let (_temp_dir, workspace_path) = create_test_workspace();
        let venv_dir = workspace_path.join(".venv");
        let python = get_venv_python_path(&venv_dir);
        fs::create_dir_all(python.parent().unwrap()).unwrap();
        fs::write(&python, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&python, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(!existing_venv_matches_request(&venv_dir, Some("3.13")).unwrap());

        write_fake_venv_python(&venv_dir, "3.14.1");
        let err = existing_venv_matches_request(&venv_dir, Some("3.13")).unwrap_err();
        assert!(err.to_string().contains("requires Python 3.13"));
    }

    #[test]
    fn test_installed_python_resolution_never_falls_back_from_pin() {
        let err = resolve_installed_python("99.99", None).unwrap_err();

        assert!(err.to_string().contains("Python 99.99 is required"));
        assert!(err
            .to_string()
            .contains("no matching installed interpreter was found"));
    }

    #[test]
    fn test_pinned_venv_creation_uses_requested_host_version() {
        let host_python = PathBuf::from(python_command());
        let host_version = read_python_version(&host_python).unwrap();
        let parsed = config::parse_python_version_pin(&host_version).unwrap();
        let request = format!("{}.{}", parsed.0, parsed.1);
        let (_temp_dir, workspace_path) = create_test_workspace();
        let venv_dir = workspace_path.join(".venv");

        run_python_venv_creation(&venv_dir, Some(&request), None).unwrap();

        let venv_version = read_python_version(&get_venv_python_path(&venv_dir)).unwrap();
        assert!(python_version_matches(&venv_version, &request).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn test_stdlib_backend_reports_python_stdout_on_creation_failure() {
        use std::os::unix::fs::PermissionsExt;

        let (_temp_dir, workspace_path) = create_test_workspace();
        let fake_python = workspace_path.join("python");
        fs::write(
            &fake_python,
            "#!/bin/sh\necho 'ensurepip is not available for this interpreter'\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&fake_python, fs::Permissions::from_mode(0o755)).unwrap();
        let backend = PythonBackend::Pip {
            python: Some(fake_python),
        };

        let err = backend
            .create_venv(&workspace_path.join(".venv"))
            .unwrap_err();

        assert!(err.to_string().contains("ensurepip is not available"));
    }

    #[cfg(unix)]
    #[test]
    fn test_direct_venv_mismatch_is_preserved_without_force() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let (_mirror_temp_dir, mirror_path) = create_test_workspace();
        let venv_dir = workspace_path.join(".venv");
        write_fake_venv_python(&venv_dir, "3.14.1");
        let python_before = fs::read(get_venv_python_path(&venv_dir)).unwrap();

        let manager =
            VenvManager::new(workspace_path, mirror_path).with_python_version(Some("3.13"));
        let err = manager.create_venv_direct(false).unwrap_err();

        assert!(err.to_string().contains("requires Python 3.13"));
        assert_eq!(
            fs::read(get_venv_python_path(&venv_dir)).unwrap(),
            python_before
        );
    }

    #[test]
    fn test_venv_exists_true() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let venv_dir = workspace_path.join(".venv");
        let bin_dir = get_venv_bin_dir(&venv_dir);
        fs::create_dir_all(&bin_dir).expect("Failed to create venv structure");

        // Create python3 executable (empty file is fine for test)
        let python_exe = get_venv_python_path(&venv_dir);
        fs::write(&python_exe, "").expect("Failed to create python file");

        assert!(venv_exists(&venv_dir));
    }

    #[test]
    fn test_venv_exists_false() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let venv_dir = workspace_path.join(".venv");
        assert!(!venv_exists(&venv_dir));

        // Create .venv dir but no python3 executable
        fs::create_dir_all(&venv_dir).expect("Failed to create venv dir");
        assert!(!venv_exists(&venv_dir));
    }

    #[test]
    fn test_create_venv_direct_stale_symlink_without_force_errors() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let (_mirror_temp_dir, mirror_path) = create_test_workspace();

        // Simulate a `.venv` left over from an earlier `--symlink` install: a real venv
        // dir in the mirror, symlinked into the workspace.
        let mirror_venv_path = mirror_path.join(".venv");
        fs::create_dir_all(&mirror_venv_path).expect("Failed to create mirror venv dir");
        let workspace_venv_path = workspace_path.join(".venv");
        std::os::unix::fs::symlink(&mirror_venv_path, &workspace_venv_path)
            .expect("Failed to create symlink fixture");

        let manager = VenvManager::new(workspace_path.clone(), mirror_path.clone());
        let result = manager.create_venv_direct(false);

        assert!(result.is_err());
        let err_message = result.unwrap_err().to_string();
        assert!(
            err_message.contains("symlink"),
            "expected error to mention the symlink, got: {}",
            err_message
        );

        // The stale symlink must be left untouched, not silently trusted.
        let metadata =
            fs::symlink_metadata(&workspace_venv_path).expect("workspace .venv should exist");
        assert!(metadata.file_type().is_symlink());
    }

    #[test]
    fn test_create_venv_direct_stale_symlink_with_force_replaces() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let (_mirror_temp_dir, mirror_path) = create_test_workspace();

        let mirror_venv_path = mirror_path.join(".venv");
        fs::create_dir_all(&mirror_venv_path).expect("Failed to create mirror venv dir");
        let workspace_venv_path = workspace_path.join(".venv");
        std::os::unix::fs::symlink(&mirror_venv_path, &workspace_venv_path)
            .expect("Failed to create symlink fixture");

        let manager = VenvManager::new(workspace_path.clone(), mirror_path.clone());
        let result = manager.create_venv_direct(true);

        assert!(result.is_ok(), "expected success, got: {:?}", result);

        // The symlink must be gone, replaced by a real local venv.
        let metadata =
            fs::symlink_metadata(&workspace_venv_path).expect("workspace .venv should exist");
        assert!(!metadata.file_type().is_symlink());
        assert!(venv_exists(&workspace_venv_path));
    }

    #[test]
    fn test_create_venv_reuses_existing_functional_symlink_without_symlink_flag() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let (_mirror_temp_dir, mirror_path) = create_test_workspace();

        // A workspace previously set up with `--symlink`: .venv is a real,
        // functional venv living in the mirror, symlinked into the workspace.
        let mirror_venv_path = mirror_path.join(".venv");
        let bin_dir = get_venv_bin_dir(&mirror_venv_path);
        fs::create_dir_all(&bin_dir).expect("Failed to create mirror venv structure");
        fs::write(get_venv_python_path(&mirror_venv_path), "")
            .expect("Failed to create python file");
        let workspace_venv_path = workspace_path.join(".venv");
        std::os::unix::fs::symlink(&mirror_venv_path, &workspace_venv_path)
            .expect("Failed to create symlink fixture");

        // Plain `cim install pip` (force=false, symlink=false) must reuse the
        // existing symlink rather than erroring just because --symlink
        // wasn't passed on this particular invocation -- what's already on
        // disk decides, not the flag.
        let manager = VenvManager::new(workspace_path.clone(), mirror_path.clone());
        let result = manager.create_venv(false, false);

        assert!(result.is_ok(), "expected success, got: {:?}", result);
        let metadata =
            fs::symlink_metadata(&workspace_venv_path).expect("workspace .venv should exist");
        assert!(
            metadata.file_type().is_symlink(),
            "existing symlink should be left in place, not converted"
        );
    }

    #[test]
    fn test_create_venv_force_without_symlink_converts_existing_symlink_to_local() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let (_mirror_temp_dir, mirror_path) = create_test_workspace();

        let mirror_venv_path = mirror_path.join(".venv");
        fs::create_dir_all(&mirror_venv_path).expect("Failed to create mirror venv dir");
        let workspace_venv_path = workspace_path.join(".venv");
        std::os::unix::fs::symlink(&mirror_venv_path, &workspace_venv_path)
            .expect("Failed to create symlink fixture");

        // --force without --symlink is the explicit "switch to local" signal.
        let manager = VenvManager::new(workspace_path.clone(), mirror_path.clone());
        let result = manager.create_venv(true, false);

        assert!(result.is_ok(), "expected success, got: {:?}", result);
        let metadata =
            fs::symlink_metadata(&workspace_venv_path).expect("workspace .venv should exist");
        assert!(
            !metadata.file_type().is_symlink(),
            "--force without --symlink should replace the symlink with a local venv"
        );
    }

    #[test]
    fn test_is_container_environment_false() {
        // This test assumes we're not running in a container
        // In CI, this might need adjustment
        if !Path::new("/.dockerenv").exists()
            && std::env::var("container").is_err()
            && !fs::read_to_string("/proc/1/cgroup")
                .map(|content| content.contains("docker") || content.contains("containerd"))
                .unwrap_or(false)
        {
            assert!(!is_container_environment());
        }
    }

    #[test]
    fn test_detect_os_and_distro() {
        let (os_key, distro, version) = detect_os_and_distro();

        // Should return valid strings, not empty
        assert!(!os_key.is_empty());
        assert!(!distro.is_empty());
        assert!(!version.is_empty());

        // OS key should be one of the expected types (may include architecture)
        assert!(
            os_key.starts_with("linux-")
                || matches!(os_key.as_str(), "macos" | "windows" | "unknown")
        );

        // On Linux, architecture should be included
        #[cfg(target_os = "linux")]
        {
            assert!(os_key.starts_with("linux-"));
            assert!(os_key.contains(std::env::consts::ARCH));
        }

        // On macOS, should be just "macos"
        #[cfg(target_os = "macos")]
        {
            assert_eq!(os_key, "macos");
            assert_eq!(version, "any");
        }
    }

    #[test]
    fn test_venv_path_helpers() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let venv_dir = workspace_path.join(".venv");

        // Test venv detection with non-existent venv
        assert!(!venv_exists(&venv_dir));

        // Test venv detection with partial venv structure
        fs::create_dir_all(&venv_dir).expect("Failed to create .venv");
        assert!(!venv_exists(&venv_dir)); // Still false, no python3

        // Test venv detection with complete structure
        let bin_dir = get_venv_bin_dir(&venv_dir);
        fs::create_dir_all(&bin_dir).expect("Failed to create bin dir");
        let python_exe = get_venv_python_path(&venv_dir);
        fs::write(&python_exe, "").expect("Failed to create python");
        assert!(venv_exists(&venv_dir)); // Now true
    }

    #[test]
    fn test_venv_python_has_virtual_env_set() {
        let (_temp_dir, workspace_path) = create_test_workspace();

        run_python_venv_creation(&workspace_path, None, None)
            .expect("Failed to create virtual environment");

        // Under venv, prefix refers to the venv prefix. The base_prefix
        // does not change, and always points to the base Python installation
        // https://docs.python.org/3/library/sys.html#sys.base_prefix
        let venv_python = get_venv_python_path(&workspace_path);
        let output = std::process::Command::new(&venv_python)
            .args(["-c", "import sys; assert sys.prefix != sys.base_prefix"])
            .output()
            .expect("Failed to assert Python prefix");

        assert!(output.status.success());
    }

    #[test]
    fn test_repair_venv_in_place_fixes_dangling_interpreter() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let venv_dir = workspace_path.join(".venv");
        run_python_venv_creation(&venv_dir, None, None)
            .expect("Failed to create virtual environment");

        // Simulate the common breakage: the venv's interpreter symlink
        // points at a python installation that no longer exists (e.g. after
        // a system Python upgrade/removal), while everything else about the
        // venv (site-packages, pyvenv.cfg) is untouched.
        let python_exe = get_venv_python_path(&venv_dir);
        fs::remove_file(&python_exe).expect("Failed to remove interpreter");
        std::os::unix::fs::symlink("/nonexistent/python3", &python_exe)
            .expect("Failed to create dangling symlink fixture");
        assert!(!venv_exists(&venv_dir), "fixture should look broken");

        let repaired = repair_venv_in_place(&venv_dir).expect("repair should not error");
        assert!(repaired, "expected in-place repair to succeed");
        assert!(dsdk_cli::workspace::venv_is_deeply_functional(&venv_dir));
    }

    #[test]
    fn test_repair_venv_in_place_already_healthy_is_a_noop() {
        let (_temp_dir, workspace_path) = create_test_workspace();
        let venv_dir = workspace_path.join(".venv");
        run_python_venv_creation(&venv_dir, None, None)
            .expect("Failed to create virtual environment");

        let repaired = repair_venv_in_place(&venv_dir).expect("repair should not error");
        assert!(repaired);
    }
}
