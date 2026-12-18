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

use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
#[cfg(target_os = "windows")]
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::messages;
use crate::overlay::OverlayConfig;
use crate::workspace;

/// Custom deserializer for commit field that handles both strings and numbers
/// This allows YAML values like `2025.05` to be converted to strings
fn deserialize_commit<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum CommitValue {
        String(String),
        Float(f64),
        Int(i64),
    }

    let value = CommitValue::deserialize(deserializer)?;
    Ok(match value {
        CommitValue::String(s) => s,
        CommitValue::Float(f) => f.to_string(),
        CommitValue::Int(i) => i.to_string(),
    })
}

/// Quote unquoted, all-digit `commit:` scalar values before YAML parsing.
///
/// `noyalib` (like YAML generally) resolves an unquoted plain scalar made up
/// only of digits by parsing it as a decimal integer, which silently drops
/// leading zeros (`commit: 0111250` becomes the integer `111250`, and
/// `deserialize_commit` above can only stringify whatever integer it is
/// handed -- the original text is already gone by then). Commit hashes are
/// never numeric values, so defensively quote any bare all-digit `commit:`
/// value here, forcing it to stay a literal string regardless of leading
/// zeros. Already-quoted values are left untouched.
fn quote_numeric_commit_values(yaml: &str) -> String {
    let re = Regex::new(r#"(?m)^(\s*commit\s*:\s*)([+-]?[0-9]+)(\s*(?:#.*)?)$"#)
        .expect("static regex is valid");
    re.replace_all(yaml, "$1\"$2\"$3").into_owned()
}

/// Custom deserializer for the `install:` `sentinel:` field. It accepts a
/// YAML boolean (`true`/`false`) or, for backward compatibility with older
/// sdk.yml files, an arbitrary string path -- any such string is treated as
/// enabling the sentinel (its actual content is ignored; the sentinel file
/// name is always derived from the install step's `name`), except for the
/// literal string `"false"` (case-insensitive), which disables it just like
/// the boolean `false`.
pub(crate) fn deserialize_sentinel_flag<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum SentinelValue {
        Bool(bool),
        Text(String),
    }

    Ok(
        Option::<SentinelValue>::deserialize(deserializer)?.map(|value| match value {
            SentinelValue::Bool(b) => b,
            SentinelValue::Text(s) => !s.eq_ignore_ascii_case("false"),
        }),
    )
}

/// Custom deserializer for fields that can be either a sequence of strings or a single multiline string
/// This allows YAML to use either list format or block scalar format with |
pub(crate) fn deserialize_string_or_vec<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrVec {
        String(String),
        Vec(Vec<String>),
    }

    let value = Option::<StringOrVec>::deserialize(deserializer)?;
    Ok(match value {
        Some(StringOrVec::String(s)) => {
            // Split the string on newlines and filter out empty lines
            let lines: Vec<String> = s
                .lines()
                .map(|line| line.to_string())
                .filter(|line| !line.trim().is_empty())
                .collect();
            if lines.is_empty() {
                None
            } else {
                Some(lines)
            }
        }
        Some(StringOrVec::Vec(v)) => {
            if v.is_empty() {
                None
            } else {
                Some(v)
            }
        }
        None => None,
    })
}

/// SDK target configuration that supports both legacy array format and new object format
/// Legacy: `build: [command1, command2]`
/// New: `build: {commands: [command1, command2], depends_on: [repo1, repo2]}`
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(untagged)]
pub enum SdkTarget {
    /// Legacy format: just an array of commands
    Commands(Vec<String>),
    /// New format: object with commands and optional depends_on
    CommandsWithDeps {
        commands: Vec<String>,
        #[serde(default)]
        depends_on: Option<Vec<String>>,
    },
}

impl SdkTarget {
    /// Get the commands from either format
    pub fn commands(&self) -> &[String] {
        match self {
            SdkTarget::Commands(cmds) => cmds,
            SdkTarget::CommandsWithDeps { commands, .. } => commands,
        }
    }

    /// Get the dependencies if present
    pub fn depends_on(&self) -> Option<&[String]> {
        match self {
            SdkTarget::Commands(_) => None,
            SdkTarget::CommandsWithDeps { depends_on, .. } => {
                depends_on.as_ref().map(|v| v.as_slice())
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SdkTargetValue {
    String(String),
    Vec(Vec<String>),
    Object {
        commands: StringOrVecCommands,
        #[serde(default)]
        depends_on: Option<Vec<String>>,
    },
    // Matches `{ depends_on: [...] }` with no `commands` key.
    // Must come after Object so that a mapping with both keys still matches Object first.
    DependsOnly {
        depends_on: Vec<String>,
    },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StringOrVecCommands {
    String(String),
    Vec(Vec<String>),
}

/// Custom deserializer for SDK targets that handles legacy array, multiline strings, and new object format
fn deserialize_sdk_target<'de, D>(deserializer: D) -> Result<Option<SdkTarget>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<SdkTargetValue>::deserialize(deserializer)?;
    Ok(sdk_target_from_value(value))
}

fn sdk_target_from_value(value: Option<SdkTargetValue>) -> Option<SdkTarget> {
    match value {
        Some(SdkTargetValue::String(s)) => {
            let lines: Vec<String> = s
                .lines()
                .map(|line| line.to_string())
                .filter(|line| !line.trim().is_empty())
                .collect();
            if lines.is_empty() {
                None
            } else {
                Some(SdkTarget::Commands(lines))
            }
        }
        Some(SdkTargetValue::Vec(v)) => {
            if v.is_empty() {
                None
            } else {
                Some(SdkTarget::Commands(v))
            }
        }
        Some(SdkTargetValue::Object {
            commands,
            depends_on,
        }) => {
            let cmd_vec = match commands {
                StringOrVecCommands::String(s) => {
                    let lines: Vec<String> = s
                        .lines()
                        .map(|line| line.to_string())
                        .filter(|line| !line.trim().is_empty())
                        .collect();
                    lines
                }
                StringOrVecCommands::Vec(v) => v,
            };
            let has_deps = depends_on.as_ref().is_some_and(|d| !d.is_empty());
            if cmd_vec.is_empty() && !has_deps {
                None
            } else {
                Some(SdkTarget::CommandsWithDeps {
                    commands: cmd_vec,
                    depends_on,
                })
            }
        }
        Some(SdkTargetValue::DependsOnly { depends_on }) => {
            if depends_on.is_empty() {
                None
            } else {
                Some(SdkTarget::CommandsWithDeps {
                    commands: vec![],
                    depends_on: Some(depends_on),
                })
            }
        }
        None => None,
    }
}

/// Custom deserializer that treats a missing or null `gits:` key as an empty
/// list, matching the old serde_yaml behavior noyalib no longer provides for
/// free.
fn deserialize_gits<'de, D>(deserializer: D) -> Result<Vec<GitConfig>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<Vec<GitConfig>>::deserialize(deserializer)?.unwrap_or_default())
}

/// Structured form of `makefile_include` when both explicit include directives
/// and an auto-discovery exclusion list are needed.
///
/// Corresponds to the YAML form:
/// ```yaml
/// makefile_include:
///   files:
///     - include extra.mk
///   exclude:
///     - qemu
///     - trusted-services
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MakefileIncludeConfig {
    /// Explicit `-include` directives to emit verbatim in the generated Makefile.
    #[serde(default)]
    pub files: Vec<String>,
    /// Repository names whose auto-discovered `build/<name>.mk` fragments should
    /// be suppressed.  An empty list means no suppression.
    #[serde(default)]
    pub exclude: Vec<String>,
}

/// Represents the `makefile_include:` key in `sdk.yml`.
///
/// Supports two YAML shapes for backward compatibility:
///
/// **Legacy** — a plain sequence of include directives:
/// ```yaml
/// makefile_include:
///   - include extra.mk
/// ```
///
/// **Structured** — an object with optional `files` and `exclude` lists:
/// ```yaml
/// makefile_include:
///   files:
///     - include extra.mk
///   exclude:
///     - qemu
///     - trusted-services
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum MakefileInclude {
    /// Legacy form: a bare list of include directives.
    Legacy(Vec<String>),
    /// Structured form: explicit file includes and/or an exclusion list.
    Structured(MakefileIncludeConfig),
}

impl MakefileInclude {
    /// Returns the explicit include directive strings (e.g. `"include extra.mk"`).
    pub fn files(&self) -> &[String] {
        match self {
            MakefileInclude::Legacy(v) => v,
            MakefileInclude::Structured(c) => &c.files,
        }
    }

    /// Returns the repository names whose auto-discovered `.mk` fragments should
    /// be suppressed.  An empty slice means no suppression.
    pub fn exclude(&self) -> &[String] {
        match self {
            MakefileInclude::Legacy(_) => &[],
            MakefileInclude::Structured(c) => &c.exclude,
        }
    }
}

/// Configuration for direnv integration in the workspace.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct DirenvConfig {
    pub used: bool,
    /// Python venv path relative to workspace root (default: ".venv")
    #[serde(default)]
    pub venv_path: Option<String>,
}

impl DirenvConfig {
    pub fn venv_path_or_default(&self) -> &str {
        self.venv_path.as_deref().unwrap_or(".venv")
    }
}

/// Trait for SDK configurations that provide core repository and mirror information
/// Default phases used when `phases:` is absent from sdk.yml.
pub fn default_phases() -> Vec<String> {
    vec![
        "envsetup".to_string(),
        "build".to_string(),
        "clean".to_string(),
        "test".to_string(),
        "flash".to_string(),
        "help".to_string(),
    ]
}

/// Built-in default mirror location used when neither `--mirror` nor the
/// `mirror` key in `~/.config/cim/config.toml` is set.
pub fn default_mirror() -> PathBuf {
    PathBuf::from("$HOME/tmp/mirror")
}

/// Phases `cim bootstrap` runs when `[bootstrap] phases` is absent from
/// config.toml entirely. An explicit `phases = []` disables phase
/// execution instead of falling back to this.
pub fn default_bootstrap_phases() -> Vec<String> {
    vec![
        "envsetup".to_string(),
        "build".to_string(),
        "test".to_string(),
    ]
}

/// Parallel job count `cim bootstrap` passes to `make -j<N>` when
/// `[bootstrap] jobs` is absent from config.toml entirely: the number of
/// logical CPUs on the machine running the command, queried at runtime
/// (never hardcoded at compile time). Falls back to 1 if the OS query
/// fails.
pub fn default_bootstrap_jobs() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

/// The default folder for per-git `<name>.mk` fragments.
pub const DEFAULT_BUILD_FOLDER: &str = "build";

/// The fragment folders of a `build_folder:` value, as written in the
/// manifest: the configured ones, or the default `build`. The order is
/// lowest priority first, so a later folder's `<name>.mk` wins over an
/// earlier one's, as with gits marked `fragments: true` (see
/// [`fragment_folders`] for the search order).
pub fn build_folders(build_folder: &Option<Vec<String>>) -> Vec<String> {
    match build_folder {
        Some(folders) if !folders.is_empty() => folders.clone(),
        _ => vec![DEFAULT_BUILD_FOLDER.to_string()],
    }
}

/// Names of the gits marked `fragments: true`, in search order: the last
/// marked git first. A derived target's own gits come after its base's in the
/// merged list, so a derived target's fragments win over the base's.
pub fn fragment_gits(gits: &[GitConfig]) -> Vec<String> {
    gits.iter()
        .rev()
        .filter(|g| g.fragments == Some(true))
        .map(|g| g.name.clone())
        .collect()
}

/// The folders to search for per-git `<name>.mk` fragments, in search order:
/// the one that wins first.
///
/// When any git is marked `fragments: true`, the checkouts of those gits are
/// the folders (see [`fragment_gits`]) and `build_folder:` is not used.
/// Otherwise `build_folder:` is used, the last-listed folder first (see
/// [`build_folders`]). Either way the later entry in the manifest wins.
pub fn fragment_folders(gits: &[GitConfig], build_folder: &Option<Vec<String>>) -> Vec<String> {
    let marked = fragment_gits(gits);
    if marked.is_empty() {
        let mut folders = build_folders(build_folder);
        folders.reverse();
        folders
    } else {
        marked
    }
}

/// Names of the gits whose checkouts hold the per-git `<name>.mk`
/// fragments: the gits marked `fragments: true`, or else the first
/// workspace-relative component of each `build_folder` entry (default
/// `build`). Folders outside the workspace have none. In search order (see
/// [`fragment_folders`]).
pub fn build_fragment_gits(gits: &[GitConfig], build_folder: &Option<Vec<String>>) -> Vec<String> {
    let marked = fragment_gits(gits);
    if !marked.is_empty() {
        return marked;
    }
    let mut vars = std::collections::HashMap::new();
    vars.insert("WORKSPACE".to_string(), ".".to_string());
    let mut names: Vec<String> = Vec::new();
    for folder in build_folders(build_folder).into_iter().rev() {
        let expanded = crate::workspace::expand_manifest_vars(&folder, &vars);
        let path = std::path::Path::new(&expanded);
        if path.is_absolute() {
            continue;
        }
        let first = path.components().find_map(|c| match c {
            std::path::Component::Normal(n) => n.to_str().map(String::from),
            _ => None,
        });
        if let Some(name) = first {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

pub trait SdkConfigCore {
    fn gits(&self) -> &Vec<GitConfig>;
    fn install(&self) -> &Option<Vec<InstallConfig>>;
    fn makefile_include(&self) -> Option<&MakefileInclude>;
    /// Workspace-relative directories in which per-git `<name>.mk` fragments
    /// are auto-discovered, in search order.  When `None` the default
    /// location `build/` is used (see [`build_folders`]).
    fn build_folder(&self) -> &Option<Vec<String>>;
    /// Ordered list of phase names.  Controls which `sdk-<phase>` targets are
    /// generated and which `<repo>-<phase>` overlay targets are discovered.
    ///
    /// The six standard phases (`envsetup`, `build`, `clean`, `test`, `flash`,
    /// `help`) are always included.  The `phases:` key in `sdk.yml` is used to
    /// add *extra* custom phases (e.g. `deploy`, `lint`) on top of the
    /// standard set.
    fn phases(&self) -> Vec<String>;
    /// Look up the top-level SDK target for a given phase name.
    /// Returns `None` when the phase is not defined in `sdk.yml`.
    fn phase_target(&self, phase: &str) -> Option<&SdkTarget>;
    fn envsetup(&self) -> &Option<SdkTarget>;
    fn test(&self) -> &Option<SdkTarget>;
    fn clean(&self) -> &Option<SdkTarget>;
    fn build(&self) -> &Option<SdkTarget>;
    fn flash(&self) -> &Option<SdkTarget>;
    fn help(&self) -> &Option<SdkTarget>;
    fn variables(&self) -> &Option<HashMap<String, String>>;
    fn direnv(&self) -> Option<&DirenvConfig>;
}

#[derive(Debug, Default, Deserialize, Serialize, Clone)]
pub struct GitConfig {
    pub name: String,
    pub url: String,
    #[serde(deserialize_with = "deserialize_commit")]
    pub commit: String,
    /// Build ordering dependencies for Makefile generation.
    /// Accepts the legacy field name `depends_on` for backward compatibility.
    #[serde(default, alias = "depends_on")]
    pub build_depends_on: Option<Vec<String>>,
    /// Clone ordering dependencies. Repositories listed here will be cloned
    /// before this one, which is needed when repos are nested inside each other.
    #[serde(default)]
    pub git_depends_on: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub build: Option<Vec<String>>,
    /// Custom documentation directory within the git repository
    /// If specified, this directory will be searched for index.rst in addition to default locations
    #[serde(default)]
    pub documentation_dir: Option<String>,
    /// Workspace-relative paths to `requirements.txt` files providing this
    /// repository's Python dependencies. When set, `cim install pip` creates an
    /// isolated virtual environment for this git at `.cim/<name>/.venv` and
    /// installs these requirements into it. Accepts a single path or a list.
    #[serde(
        rename = "python-deps",
        default,
        deserialize_with = "deserialize_string_or_vec"
    )]
    pub python_deps: Option<Vec<String>>,
    /// Optional group name(s) this repository belongs to. Used by
    /// `cim init`/`cim update` `--include-group`/`--exclude-group` filtering.
    /// Accepts a single string or a list. A repository with no `group:` set
    /// implicitly belongs to the "default" group.
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub group: Option<Vec<String>>,
    /// `true` marks this git as a build git: its checkout holds the per-git
    /// `<name>.mk` fragments for `cim makefile` to auto-discover. With
    /// `extends:`, each level marks its own build git and all of them are
    /// searched, the most derived level's first. Replaces `build_folder:`
    /// when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fragments: Option<bool>,
}

/// Configuration for installing a component/tool in the workspace.
/// These are typically used for extracting downloaded archives and setting up
/// tools that don't require git repository management.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct InstallConfig {
    /// Name of the installation target (e.g., "ninja", "zephyr-sdk")
    pub name: String,
    /// Optional dependencies on other install targets
    #[serde(default)]
    pub depends_on: Option<Vec<String>>,
    /// Enables a sentinel file for idempotency: if set (truthy), installation
    /// only runs if `.cim/<name>-installed` doesn't exist and creates it upon
    /// successful completion. Accepts a YAML boolean, but for backward
    /// compatibility with older sdk.yml files an arbitrary string is also
    /// accepted and treated as `true` (its content is ignored -- the
    /// sentinel path is always derived from `name`), except the literal
    /// string `"false"`, which behaves like the boolean `false`.
    #[serde(default, deserialize_with = "deserialize_sentinel_flag")]
    pub sentinel: Option<bool>,
    /// Installation commands to execute
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub commands: Option<Vec<String>>,
    /// Optional git name(s) this install step depends on. If any named git is
    /// missing from the final effective `gits` list (after group/pattern
    /// filtering and overlay resolution), this install step -- and any
    /// install step whose `depends_on` chain leads to it -- is pruned from
    /// the generated Makefile. Omit for steps with no git linkage (e.g.
    /// downloading a standalone tool); such steps are unaffected by
    /// group/overlay git exclusion and can only be removed via an overlay's
    /// `install: remove:`.
    #[serde(default)]
    pub depends_on_gits: Option<Vec<String>>,
    /// Optional OS filter (e.g., "darwin", "linux", "windows"). On any other
    /// host the step is dropped from the generated Makefile, together with
    /// any step that `depends_on` it. Unset means every host.
    #[serde(default)]
    pub os: Option<String>,
}

impl InstallConfig {
    /// The sentinel file path for this install step, relative to the
    /// workspace root, or `None` if sentinel tracking is disabled. Always
    /// derived from `name` so callers never need to invent or collide on a
    /// sentinel file name themselves.
    pub fn sentinel_path(&self) -> Option<String> {
        if self.sentinel == Some(true) {
            Some(format!(".cim/{}-installed", self.name))
        } else {
            None
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ToolchainConfig {
    /// Optional name for the toolchain file. If not specified, derived from URL
    #[serde(default)]
    pub name: Option<String>,
    pub url: String,
    pub destination: String,
    #[serde(default)]
    pub strip_components: Option<u32>,
    /// Optional OS filter (e.g., "darwin", "linux", "windows")
    #[serde(default)]
    pub os: Option<String>,
    /// Optional architecture filter (e.g., "x86_64", "arm64", "i386")
    #[serde(default)]
    pub arch: Option<String>,
    /// Optional SHA256 checksum for verifying downloaded archive integrity
    #[serde(default)]
    pub sha256: Option<String>,
    /// Optional mirror destination path (relative to mirror directory)
    /// If not specified, uses the same path as destination
    #[serde(default)]
    pub mirror_destination: Option<String>,
    /// Optional environment variables to set when running post-install commands
    /// Supports variable expansion:
    /// - `$PWD` or `${PWD}` or `${{ PWD }}` - expands to the toolchain installation directory
    /// - `$WORKSPACE` or `${WORKSPACE}` or `${{ WORKSPACE }}` - expands to the workspace root directory
    /// - `$HOME` or `${HOME}` or `${{ HOME }}` - expands to the user's home directory
    /// - Standard environment variables (e.g., `$PATH`) are also expanded
    ///
    /// Example:
    /// ```yaml
    /// environment:
    ///   CARGO_HOME: "${{ WORKSPACE }}/toolchains/cargo"
    ///   RUSTUP_HOME: "${{ WORKSPACE }}/toolchains/rustup"
    ///   PATH: "$PWD/cargo/bin:$PATH"
    /// ```
    #[serde(default)]
    pub environment: Option<HashMap<String, String>>,
    /// Optional post-install commands to run after extraction.
    /// These commands are executed in the destination directory.
    /// Only executed when actually extracting (not when reusing existing symlinks).
    ///
    /// cim expands the following variables in each command before passing it to the shell:
    /// - `${{ WORKSPACE }}` (preferred) or `$WORKSPACE` / `${WORKSPACE}` - workspace root
    /// - `${{ PWD }}` or `$PWD` / `${PWD}` - toolchain installation directory (dest_path)
    /// - `${{ HOME }}` or `$HOME` / `${HOME}` - user home directory
    /// - Any standard environment variable using `$VAR`, `${VAR}`, or `${{ VAR }}`
    ///
    /// The `${{ VAR }}` template syntax (with optional whitespace inside the braces) is
    /// recommended because it is unambiguous and will not be mis-interpreted by the shell.
    ///
    /// Example:
    /// ```yaml
    /// post_install_commands: |
    ///   mkdir -p cargo rustup
    ///   CARGO_HOME=${{ WORKSPACE }}/toolchains/cargo \
    ///   RUSTUP_HOME=${{ WORKSPACE }}/toolchains/rustup \
    ///   bash ./sh.rustup.rs -y --no-modify-path
    /// ```
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub post_install_commands: Option<Vec<String>>,
    /// Optional: custom HTTP header(s) sent with the download request, a
    /// map of header name to value. Values may reference a host env var
    /// via `$VAR`/`${VAR}`. Use `resolved_headers()` to expand + validate
    /// before use -- never send `headers` directly, they may still
    /// contain an unexpanded `$VAR`.
    #[serde(default)]
    pub headers: Option<BTreeMap<String, String>>,
    /// Optional: HTTP Basic auth, curl `-u` style ("user:password"). Same
    /// expansion contract as `headers`, via `resolved_basic_auth()`.
    #[serde(default)]
    pub basic_auth: Option<String>,
}

impl ToolchainConfig {
    /// See `resolve_headers_map` -- never send `headers` directly, they
    /// may still contain an unexpanded `$VAR`.
    pub fn resolved_headers(&self) -> Result<Vec<(String, String)>, String> {
        resolve_headers_map(&self.headers, &self.basic_auth)
    }

    /// See `resolve_basic_auth_value`.
    pub fn resolved_basic_auth(&self) -> Result<Option<(String, String)>, String> {
        resolve_basic_auth_value(&self.basic_auth)
    }

    /// Get the effective name, either from explicit name field or derived from URL
    pub fn get_name(&self) -> String {
        if let Some(ref name) = self.name {
            if !name.is_empty() {
                return name.clone();
            }
        }

        // Derive name from URL - extract filename from path
        if let Some(filename) = self.url.split('/').next_back() {
            if !filename.is_empty() && filename.contains('.') {
                return filename.to_string();
            }
        }

        // Fallback: use URL as name
        self.url.clone()
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct AlternateSourceConfig {
    pub url: String,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct CopyFileConfig {
    pub source: String,
    pub dest: String,
    /// Optional: cache downloaded files in mirror for reuse
    #[serde(default)]
    pub cache: Option<bool>,
    /// Optional: SHA256 checksum for verification
    #[serde(default)]
    pub sha256: Option<String>,
    /// Optional: POST data for HTTP POST requests (form-urlencoded)
    #[serde(default)]
    pub post_data: Option<String>,
    /// Optional: create symlink instead of copying when cache is true
    #[serde(default)]
    pub symlink: Option<bool>,
    /// Optional: custom HTTP header(s), a map of header name to value.
    /// Values may reference a host env var via `$VAR`/`${VAR}`. Use
    /// `resolved_headers()` to expand + validate before use -- never send
    /// `headers` directly, they may still contain an unexpanded `$VAR`.
    #[serde(default)]
    pub headers: Option<BTreeMap<String, String>>,
    /// Optional: HTTP Basic auth, curl `-u` style ("user:password"). Same
    /// expansion contract as `headers`, via `resolved_basic_auth()`.
    #[serde(default)]
    pub basic_auth: Option<String>,
    /// Optional OS filter (e.g., "darwin", "linux", "windows"); the entry is
    /// skipped on any other host. Unset means every host.
    #[serde(default)]
    pub os: Option<String>,
}

/// Expand env vars in each `headers:` value and validate the result.
/// Returns `Err` naming the specific unresolved `$VAR`/`${VAR}` if the
/// referenced env var is not set, naming a header name that collides with
/// another one case-insensitively (HTTP header names are case-insensitive
/// even though YAML map keys are not), or if an `Authorization` header is
/// combined with `basic_auth` (both would set the request's Authorization
/// header). Never touches the network. Shared by
/// `CopyFileConfig`/`ToolchainConfig`'s `resolved_headers()`.
fn resolve_headers_map(
    headers: &Option<BTreeMap<String, String>>,
    basic_auth: &Option<String>,
) -> Result<Vec<(String, String)>, String> {
    if basic_auth.is_some() {
        if let Some((name, _)) = headers
            .iter()
            .flatten()
            .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        {
            return Err(format!(
                "header '{}' cannot be combined with 'basic_auth' -- both would set the request's Authorization header",
                name
            ));
        }
    }
    let mut out = Vec::new();
    let mut seen_lower = HashSet::new();
    for (name, raw_value) in headers.iter().flatten() {
        if !seen_lower.insert(name.to_ascii_lowercase()) {
            return Err(format!(
                "header '{}' is defined more than once (header names are case-insensitive)",
                name
            ));
        }
        let value = workspace::expand_env_vars(raw_value);
        if let Some(var) = workspace::find_unresolved_env_var_name(&value) {
            return Err(format!(
                "header '{}' references environment variable '{}' which is not set",
                name, var
            ));
        }
        out.push((name.clone(), value));
    }
    Ok(out)
}

/// Same expansion/fail-fast contract as `resolve_headers_list`, for a
/// `basic_auth: "user:password"` value. Shared by
/// `CopyFileConfig`/`ToolchainConfig`'s `resolved_basic_auth()`.
fn resolve_basic_auth_value(
    basic_auth: &Option<String>,
) -> Result<Option<(String, String)>, String> {
    let Some(raw) = basic_auth else {
        return Ok(None);
    };
    let expanded = workspace::expand_env_vars(raw);
    if let Some(var) = workspace::find_unresolved_env_var_name(&expanded) {
        return Err(format!(
            "basic_auth references environment variable '{}' which is not set",
            var
        ));
    }
    let (user, pass) = expanded
        .split_once(':')
        .ok_or_else(|| "basic_auth value must be in 'user:password' format".to_string())?;
    Ok(Some((user.to_string(), pass.to_string())))
}

impl CopyFileConfig {
    /// See `resolve_headers_map` -- never send `headers` directly, they
    /// may still contain an unexpanded `$VAR`.
    pub fn resolved_headers(&self) -> Result<Vec<(String, String)>, String> {
        resolve_headers_map(&self.headers, &self.basic_auth)
    }

    /// See `resolve_basic_auth_value`.
    pub fn resolved_basic_auth(&self) -> Result<Option<(String, String)>, String> {
        resolve_basic_auth_value(&self.basic_auth)
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(untagged)]
enum PackageList {
    Flat(Vec<String>),
    Nested(Vec<PackageListEntry>),
}

impl Default for PackageList {
    fn default() -> Self {
        PackageList::Flat(Vec::new())
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(untagged)]
enum PackageListEntry {
    Single(String),
    Group(Vec<String>),
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct PackageManagerConfig {
    pub command: String,
    packages: PackageList,
}

impl PackageManagerConfig {
    /// Returns a flat, deduplicated list of packages.
    ///
    /// Accepts both a plain list (`packages: [a, b]`) and a composed list of
    /// lists (`packages: [*base, *extras]`). Duplicate entries across groups
    /// are removed; insertion order within each group is preserved.
    pub fn resolved_packages(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut result = Vec::new();
        match &self.packages {
            PackageList::Flat(pkgs) => {
                for p in pkgs {
                    if seen.insert(p.clone()) {
                        result.push(p.clone());
                    }
                }
            }
            PackageList::Nested(entries) => {
                for entry in entries {
                    match entry {
                        PackageListEntry::Single(s) => {
                            if seen.insert(s.clone()) {
                                result.push(s.clone());
                            }
                        }
                        PackageListEntry::Group(g) => {
                            for p in g {
                                if seen.insert(p.clone()) {
                                    result.push(p.clone());
                                }
                            }
                        }
                    }
                }
            }
        }
        result
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct DistroConfig {
    // TODO: Remove backward compatibility after migration period
    /// Legacy version field - used in old format where distro key is just "ubuntu"
    /// In new format, version is extracted from key like "ubuntu-22.04"
    #[serde(default)]
    pub version: Option<String>,
    #[serde(flatten)]
    pub package_manager: PackageManagerConfig,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct OsConfig {
    #[serde(flatten)]
    pub distros: HashMap<String, DistroConfig>,
}

/// Custom deserializer for OsDependencies that skips non-OsConfig entries (like anchor definitions)
fn deserialize_os_dependencies<'de, D>(
    deserializer: D,
) -> Result<HashMap<String, OsConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use noyalib::Value;
    use serde::de::{Deserialize, Error};

    let value = Value::deserialize(deserializer)?;
    let mut result = HashMap::new();

    if let Value::Mapping(map) = value {
        for (key, val) in map {
            // Try to deserialize as OsConfig
            // If it fails (e.g., it's a sequence for an anchor definition), skip it
            if let Ok(os_config) = OsConfig::deserialize(&val) {
                result.insert(key, os_config);
            }
            // Silently skip entries that aren't OsConfig (like anchor definitions)
        }
    } else {
        return Err(D::Error::custom("Expected a mapping"));
    }

    Ok(result)
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct OsDependencies {
    #[serde(deserialize_with = "deserialize_os_dependencies")]
    #[serde(flatten)]
    pub os_configs: HashMap<String, OsConfig>,
}

impl OsDependencies {
    /// Parse a distro key to extract distro name and version.
    ///
    /// Supports new format: "ubuntu-22.04", "debian-12", "rocky-linux-9.0"
    /// Regex pattern: `^(.+?)-(\d+(?:\.\d+)*)$`
    ///
    /// # Arguments
    /// * `distro_key` - The distro key from os-dependencies.yml (e.g., "ubuntu-22.04", "debian-12")
    ///
    /// # Returns
    /// * `Some((distro_name, version))` if key contains version (e.g., ("ubuntu", "22.04"), ("debian", "12"))
    /// * `None` if key doesn't match the pattern (legacy format without version)
    ///
    /// # Examples
    /// ```
    /// # use dsdk_cli::config::OsDependencies;
    /// assert_eq!(
    ///     OsDependencies::parse_distro_key("ubuntu-22.04"),
    ///     Some(("ubuntu".to_string(), "22.04".to_string()))
    /// );
    /// assert_eq!(
    ///     OsDependencies::parse_distro_key("debian-12"),
    ///     Some(("debian".to_string(), "12".to_string()))
    /// );
    /// assert_eq!(
    ///     OsDependencies::parse_distro_key("rocky-linux-9.0"),
    ///     Some(("rocky-linux".to_string(), "9.0".to_string()))
    /// );
    /// assert_eq!(OsDependencies::parse_distro_key("ubuntu"), None);
    /// ```
    pub fn parse_distro_key(distro_key: &str) -> Option<(String, String)> {
        // Match pattern: distro-name-VERSION where VERSION is numeric
        // Example: "ubuntu-22.04" -> ("ubuntu", "22.04")
        // Example: "debian-12" -> ("debian", "12")
        // Example: "rocky-linux-9.0" -> ("rocky-linux", "9.0")
        // Pattern: ^(.+?)-(\d+(?:\.\d+)*)$
        //   ^(.+?) - capture one or more characters (non-greedy) from start
        //   - - literal dash before version
        //   (\d+(?:\.\d+)*)$ - capture version number (digits with optional .digits) at end

        // Find the last occurrence of '-' followed by a version pattern
        if let Some(last_dash_pos) = distro_key.rfind('-') {
            let potential_version = &distro_key[last_dash_pos + 1..];

            // Check if what follows the dash looks like a version number
            // Must start with a digit and contain only digits and dots
            // Examples: "12", "22.04", "9.0", "3.18"
            if !potential_version.is_empty()
                && potential_version.chars().next().unwrap().is_ascii_digit()
                && potential_version
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == '.')
            {
                let distro_name = distro_key[..last_dash_pos].to_string();
                let version = potential_version.to_string();
                return Some((distro_name, version));
            }
        }

        None
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct PythonProfile {
    #[serde(default)]
    pub packages: Vec<String>,
    /// Optional workspace-relative paths to `requirements.txt` files. Their
    /// contents are installed alongside the inline `packages` list, letting a
    /// profile reuse a repository's existing requirements file instead of
    /// duplicating its pins here.
    #[serde(default)]
    pub requirements: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct PythonDependencies {
    pub profiles: HashMap<String, PythonProfile>,
    #[serde(default = "default_python_profile")]
    pub default: String,
}

fn default_python_profile() -> String {
    "docs".to_string()
}

/// Declares that a target's sdk.yml is based on another target ("base"),
/// pinned to an explicit version (branch/tag). The actual remove/modify
/// diff against the base lives in this same sdk.yml's `overlay:` key, not in
/// this struct.
///
/// Accepts two YAML forms:
///
/// **Shorthand** — a single string, optionally with an `@version` suffix:
/// ```yaml
/// extends: platform-sdk@v1.4.0
/// extends: platform-sdk
/// ```
///
/// **Structured** — an object form, needed when the base target lives in a
/// different manifest source than the current target:
/// ```yaml
/// extends:
///   target: platform-sdk
///   version: v1.4.0
///   source: https://github.com/example/other-manifests
/// ```
#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct ExtendsConfig {
    /// Name of the base target (e.g. "platform-sdk").
    pub target: String,
    /// Explicit base version (branch or tag name) to resolve against.
    pub version: Option<String>,
    /// Optional manifest source override. When absent, the base target is
    /// resolved from the same source(s) used to resolve the current target.
    pub source: Option<String>,
}

/// Custom deserializer for the `extends:` key, accepting both the shorthand
/// string form (`target` or `target@version`) and the structured mapping
/// form (`{target, version, source}`).
fn deserialize_extends<'de, D>(deserializer: D) -> Result<Option<ExtendsConfig>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ExtendsValue {
        Shorthand(String),
        Structured {
            target: String,
            #[serde(default)]
            version: Option<String>,
            #[serde(default)]
            source: Option<String>,
        },
    }

    let value = Option::<ExtendsValue>::deserialize(deserializer)?;
    Ok(match value {
        Some(ExtendsValue::Shorthand(s)) => {
            let (target, version) = match s.rsplit_once('@') {
                Some((t, v)) => (t.to_string(), Some(v.to_string())),
                None => (s, None),
            };
            Some(ExtendsConfig {
                target,
                version,
                source: None,
            })
        }
        Some(ExtendsValue::Structured {
            target,
            version,
            source,
        }) => Some(ExtendsConfig {
            target,
            version,
            source,
        }),
        None => None,
    })
}

#[derive(Debug, Default, Deserialize, Serialize, Clone)]
pub struct SdkConfig {
    #[serde(default, deserialize_with = "deserialize_gits")]
    pub gits: Vec<GitConfig>,
    #[serde(default)]
    pub toolchains: Option<Vec<ToolchainConfig>>,
    #[serde(default)]
    pub copy_files: Option<Vec<CopyFileConfig>>,
    #[serde(default)]
    pub install: Option<Vec<InstallConfig>>,
    #[serde(default)]
    pub makefile_include: Option<MakefileInclude>,
    /// Declares this target extends another ("base") target, pinned to an
    /// explicit version. The remove/modify diff lives in this sdk.yml's own
    /// `overlay:` key. See [`ExtendsConfig`] for the accepted forms.
    #[serde(default, deserialize_with = "deserialize_extends")]
    pub extends: Option<ExtendsConfig>,
    /// Remove/modify diff against the `extends:` base target's content.
    /// Only meaningful when `extends:` is set; new entries never go here --
    /// they go directly in this sdk.yml's own `gits:`/`toolchains:`/etc.
    #[serde(default)]
    pub overlay: Option<OverlayConfig>,
    /// Workspace-relative directories in which per-git `<name>.mk` fragments
    /// are auto-discovered by `cim makefile`, as a single path or a list.
    /// With a list, the last directory that has `<name>.mk` provides it (the
    /// later entry wins, as with gits marked `fragments: true`), so a derived
    /// target can put its own fragments after the base's to override them.
    /// When absent the default location `build/` is used (see
    /// [`build_folders`]).
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub build_folder: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_sdk_target")]
    pub envsetup: Option<SdkTarget>,
    #[serde(default, deserialize_with = "deserialize_sdk_target")]
    pub test: Option<SdkTarget>,
    #[serde(default, deserialize_with = "deserialize_sdk_target")]
    pub clean: Option<SdkTarget>,
    #[serde(default, deserialize_with = "deserialize_sdk_target")]
    pub build: Option<SdkTarget>,
    #[serde(default, deserialize_with = "deserialize_sdk_target")]
    pub flash: Option<SdkTarget>,
    /// Commands for `sdk-help`. Unlike the other standard phases, `sdk-help`
    /// is always generated: when this is absent, `cim makefile` emits a
    /// default body that lists the available `sdk-<phase>`/`install-<name>`
    /// targets.
    #[serde(default, deserialize_with = "deserialize_sdk_target")]
    pub help: Option<SdkTarget>,
    /// Optional manifest-level variables. Values may reference host env vars
    /// using `$VAR` syntax, which are resolved at cim invocation time.
    /// In YAML commands, use `${{ VAR }}` to reference these variables.
    #[serde(default)]
    pub variables: Option<HashMap<String, String>>,
    /// Ordered list of phase names.
    /// Controls which `sdk-<phase>` targets are generated and which
    /// `<repo>-<phase>` overlay targets are auto-discovered.
    /// When absent the default `[envsetup, build, clean, test, flash]` is used.
    #[serde(default)]
    pub phases: Option<Vec<String>>,
    /// Optional direnv integration — generates .envrc and creates a Python venv.
    #[serde(default)]
    pub direnv: Option<DirenvConfig>,
    /// Top-level targets for custom phases named in `phases:` (e.g. a
    /// `prune:` key next to `build:`), in the same forms as the standard
    /// phases. Collected from every top-level key that is not a known
    /// field; keys whose value is not a valid target are ignored.
    #[serde(flatten, default, deserialize_with = "deserialize_custom_phases")]
    pub custom_phases: HashMap<String, SdkTarget>,
}

/// Collect unrecognised top-level keys as custom phase targets, silently
/// skipping values that are not valid targets so unrelated extra keys in a
/// manifest keep loading.
fn deserialize_custom_phases<'de, D>(
    deserializer: D,
) -> Result<HashMap<String, SdkTarget>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = HashMap::<String, noyalib::Value>::deserialize(deserializer)?;
    Ok(raw
        .iter()
        .filter_map(|(k, v)| {
            let value = SdkTargetValue::deserialize(v).ok()?;
            sdk_target_from_value(Some(value)).map(|t| (k.clone(), t))
        })
        .collect())
}

impl SdkConfigCore for SdkConfig {
    fn gits(&self) -> &Vec<GitConfig> {
        &self.gits
    }

    fn install(&self) -> &Option<Vec<InstallConfig>> {
        &self.install
    }

    fn makefile_include(&self) -> Option<&MakefileInclude> {
        self.makefile_include.as_ref()
    }

    fn build_folder(&self) -> &Option<Vec<String>> {
        &self.build_folder
    }

    fn phases(&self) -> Vec<String> {
        let mut result = default_phases();
        if let Some(extra) = &self.phases {
            for phase in extra {
                if !result.contains(phase) {
                    result.push(phase.clone());
                }
            }
        }
        result
    }

    fn phase_target(&self, phase: &str) -> Option<&SdkTarget> {
        match phase {
            "envsetup" => self.envsetup.as_ref(),
            "test" => self.test.as_ref(),
            "clean" => self.clean.as_ref(),
            "build" => self.build.as_ref(),
            "flash" => self.flash.as_ref(),
            "help" => self.help.as_ref(),
            other => self.custom_phases.get(other),
        }
    }

    fn envsetup(&self) -> &Option<SdkTarget> {
        &self.envsetup
    }

    fn test(&self) -> &Option<SdkTarget> {
        &self.test
    }

    fn clean(&self) -> &Option<SdkTarget> {
        &self.clean
    }

    fn build(&self) -> &Option<SdkTarget> {
        &self.build
    }

    fn flash(&self) -> &Option<SdkTarget> {
        &self.flash
    }

    fn help(&self) -> &Option<SdkTarget> {
        &self.help
    }

    fn variables(&self) -> &Option<HashMap<String, String>> {
        &self.variables
    }

    fn direnv(&self) -> Option<&DirenvConfig> {
        self.direnv.as_ref()
    }
}

/// Try to produce a more specific error message when `noyalib` fails to parse an `SdkConfig`.
///
/// Re-parses the YAML as a raw `Value` and checks known sections for unrecognized fields,
/// falling back to the original error when no specific cause can be identified.
fn enhance_config_error(
    yaml_content: &str,
    path: &Path,
    original_error: &noyalib::Error,
) -> String {
    let Ok(raw) = noyalib::from_str::<noyalib::Value>(yaml_content) else {
        return format!(
            "Config validation error in {}: {}",
            path.display(),
            original_error
        );
    };

    let sections = ["build", "envsetup", "test", "clean", "flash"];
    if let noyalib::Value::Mapping(ref map) = raw {
        for &section in &sections {
            if let Some(noyalib::Value::Mapping(ref sec_map)) = map.get(section) {
                let known = ["commands", "depends_on"];
                let unknown: Vec<&str> = sec_map
                    .keys()
                    .map(|k| k.as_str())
                    .filter(|k| !known.contains(k))
                    .collect();
                if !unknown.is_empty() {
                    return format!(
                        "Config validation error in {}: '{}' section has unrecognized \
                         field(s): {}. Valid fields are: commands, depends_on",
                        path.display(),
                        section,
                        unknown.join(", "),
                    );
                }
            }
        }
    }

    format!(
        "Config validation error in {}: {}",
        path.display(),
        original_error
    )
}

/// Load SDK configuration from a YAML file with include support.
///
/// # Errors
///
/// Returns an error if:
/// - The file cannot be read
/// - The YAML format is invalid
/// - The YAML structure doesn't match the expected `SdkConfig` schema
pub fn load_config<P: AsRef<Path>>(path: P) -> Result<SdkConfig, Box<dyn std::error::Error>> {
    let path_buf = PathBuf::from(path.as_ref());

    // Check if file exists first to provide a better error message
    if !path_buf.exists() {
        return Err(format!("Config file not found: {}", path_buf.display()).into());
    }

    // Check if file is readable
    if let Err(e) = fs::read_to_string(&path_buf) {
        return Err(format!("Cannot read config file {}: {}", path_buf.display(), e).into());
    }

    // Load and parse YAML directly without include processing
    let file_content = fs::read_to_string(&path_buf)
        .map_err(|e| format!("Cannot read config file {}: {}", path_buf.display(), e))?;

    let preprocessed = quote_numeric_commit_values(&file_content);
    let config: SdkConfig = noyalib::from_str(&preprocessed)
        .map_err(|e| enhance_config_error(&file_content, &path_buf, &e))?;

    crate::overlay::validate_inherit_usage(&config)
        .map_err(|e| format!("{}: {}", path_buf.display(), e))?;

    Ok(config)
}

/// Load OS dependencies configuration from a YAML file.
///
/// # Errors
///
/// Returns an error if:
/// - The file cannot be read
/// - The YAML format is invalid
/// - The YAML structure doesn't match the expected `OsDependencies` schema
pub fn load_os_dependencies<P: AsRef<Path>>(
    path: P,
) -> Result<OsDependencies, Box<dyn std::error::Error>> {
    let file_content = fs::read_to_string(path)?;
    let os_deps: OsDependencies = noyalib::from_str(&file_content)?;
    Ok(os_deps)
}

/// Load Python dependencies configuration from a YAML file.
///
/// # Errors
///
/// Returns an error if:
/// - The file cannot be read
/// - The YAML format is invalid
/// - The YAML structure doesn't match the expected `PythonDependencies` schema
pub fn load_python_dependencies<P: AsRef<Path>>(
    path: P,
) -> Result<PythonDependencies, Box<dyn std::error::Error>> {
    let file_content = fs::read_to_string(path)?;
    let python_deps: PythonDependencies = noyalib::from_str(&file_content)?;
    Ok(python_deps)
}

/// User configuration file for personal preferences.
/// Located at $HOME/.config/cim/config.toml
///
/// This config contains user-level preferences that apply across all SDK workspaces.
/// Workspace-specific settings (toolchains, build commands, etc.) should remain in
/// the manifest sdk.yml files.
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct UserConfig {
    /// Workspace creation/layout settings: mirror location, workspace
    /// directory/prefix, mirror skipping, extra copy_files.
    #[serde(default)]
    pub workspace: WorkspaceConfig,

    /// Manifest source settings: default and alternate manifest locations.
    #[serde(default)]
    pub sources: SourcesConfig,

    /// Build/generation behavior: shell used for post-install commands,
    /// documentation search dirs, Makefile divider style.
    #[serde(default)]
    pub build: BuildConfig,

    /// Network-facing settings: TLS certificate validation, git subprocess
    /// timeout.
    #[serde(default)]
    pub network: NetworkConfig,

    /// `cim bootstrap` behavior: which phases to auto-run after workspace
    /// creation, and whether to pass --force/--symlink to the underlying init.
    #[serde(default)]
    pub bootstrap: BootstrapConfig,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceConfig {
    /// Override default mirror directory
    #[serde(default)]
    pub mirror: Option<PathBuf>,

    /// Default workspace directory
    #[serde(default)]
    pub default_workspace: Option<PathBuf>,

    /// Workspace name prefix (default: "dsdk-")
    #[serde(default)]
    pub workspace_prefix: Option<String>,

    /// Skip mirror operations (behaves as if --no-mirror flag is always specified)
    #[serde(default)]
    pub no_mirror: Option<bool>,

    /// Additional files to copy during initialization (merged with manifest)
    #[serde(default)]
    pub copy_files: Option<Vec<CopyFileConfig>>,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct SourcesConfig {
    /// Default manifest source location
    #[serde(default)]
    pub default_source: Option<String>,

    /// Additional manifest sources to search alongside default_source
    #[serde(default)]
    pub alternate_sources: Option<Vec<AlternateSourceConfig>>,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct BuildConfig {
    /// Override default shell for post-install commands
    #[serde(default)]
    pub shell: Option<String>,

    /// Override default shell argument (e.g., "-c" for bash, "/C" for cmd)
    #[serde(default)]
    pub shell_arg: Option<String>,

    /// Additional documentation directories to search for index.rst files
    /// Comma-separated list of directories (e.g., "my_docs, custom_docs")
    /// These are combined with built-in defaults and per-repository settings
    #[serde(default)]
    pub documentation_dirs: Option<String>,

    /// Skip section dividers in generated Makefiles
    /// When true, `cim makefile` will not insert comment banners between sections
    #[serde(default)]
    pub no_dividers: Option<bool>,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct BootstrapConfig {
    /// Ordered list of logical phase names `cim bootstrap` runs after
    /// workspace creation (each resolves to a `make sdk-<phase>` call).
    /// Absent entirely -> built-in default (see `default_bootstrap_phases()`).
    /// Explicit empty list (`phases = []`) -> run no phases.
    #[serde(default)]
    pub phases: Option<Vec<String>>,

    /// Pass `--force` to the underlying `cim init` (removes an existing
    /// workspace directory at the target path). Default: false.
    #[serde(default)]
    pub force: Option<bool>,

    /// Pass `--symlink` to the underlying `cim init` (toolchains/pip
    /// installed to the mirror with symlinks in the workspace). Default: false.
    #[serde(default)]
    pub symlink: Option<bool>,

    /// Parallel job count passed as `-j<N>` to each `make sdk-<phase>`
    /// invocation. Absent entirely -> the number of logical CPUs on this
    /// machine, queried at runtime (see `default_bootstrap_jobs()`). A
    /// value of 0 is treated the same as if the key were absent.
    #[serde(default)]
    pub jobs: Option<u32>,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct NetworkConfig {
    /// TLS certificate validation mode for downloads
    /// Values: "strict" (never bypass SSL), "relaxed" (always bypass), "auto" (fallback)
    /// Default: "strict" - requires valid certificates, recommended for security
    /// Use "relaxed" or "auto" only in corporate environments with SSL inspection
    #[serde(default)]
    pub cert_validation: Option<String>,

    /// Hard timeout (in seconds) applied to every git subprocess invocation
    /// (clone, fetch, checkout, ls-remote, ...) as a backstop against hangs
    /// the HTTP low-speed check can't see. Default: 1800 (30 minutes).
    /// Increase this for very large repositories (e.g. full kernel/monorepo
    /// histories) on slower links, where a full `fetch --all --tags` can
    /// legitimately take longer than the default even with no stalls.
    #[serde(default)]
    pub git_timeout_secs: Option<u64>,

    /// Git's `http.lowSpeedLimit` (bytes/sec): abort an HTTP(S) transfer
    /// once its average speed drops below this for `low_speed_time_secs`.
    /// Unset by default, meaning no low-speed abort is applied -- only the
    /// `git_timeout_secs` hard timeout guards against hangs. Large clones
    /// (e.g. full kernel histories) can legitimately dip below typical
    /// low-speed thresholds without being stalled, so both this and
    /// `low_speed_time_secs` must be set explicitly to opt back in.
    #[serde(default)]
    pub low_speed_limit: Option<u64>,

    /// Git's `http.lowSpeedTime` (seconds): how long the transfer must
    /// stay below `low_speed_limit` before git aborts it. See
    /// `low_speed_limit` -- unset by default (low-speed detection disabled).
    #[serde(default)]
    pub low_speed_time_secs: Option<u64>,
}

impl UserConfig {
    /// Get the default path for user config file
    /// On Windows: %LOCALAPPDATA%\cim\config.toml (machine-specific config)
    /// On Unix: ~/.config/cim/config.toml
    pub fn default_path() -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            // Use LOCALAPPDATA instead of APPDATA since config contains machine-specific paths
            // (mirror directories, workspace locations, etc.) that shouldn't roam
            if let Ok(localappdata) = env::var("LOCALAPPDATA") {
                return PathBuf::from(localappdata).join("cim").join("config.toml");
            }
            // Fallback to APPDATA if LOCALAPPDATA is not set (shouldn't happen on modern Windows)
            if let Ok(appdata) = env::var("APPDATA") {
                return PathBuf::from(appdata).join("cim").join("config.toml");
            }
        }

        workspace::get_home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".config")
            .join("cim")
            .join("config.toml")
    }

    /// Generate a template config.toml with all supported options and examples
    pub fn generate_template() -> String {
        r#"# Code in Motion Configuration
# Location: ~/.config/cim/config.toml
#
# This file allows you to override manifest settings with personal preferences
# that apply across all SDK targets and workspaces.
#
# All settings are optional and are grouped into tables below. Uncomment and
# modify values as needed. Changes take effect immediately on next cim
# command.
#
# IMPORTANT: every setting lives under one of the [workspace] / [sources] /
# [build] / [network] / [bootstrap] tables below. In TOML, a bare
# `key = value` line always belongs to whichever table header appears above
# it in the file -- there is no way to "return to root". If you add a new
# setting, make sure
# it goes under the correct table header, not after some unrelated table or
# array entry (e.g. not right after a [[sources.alternate_sources]] block).

[workspace]

# =============================================================================
# Mirror Directory
# =============================================================================
# Override the default mirror directory location.
# The mirror stores git repositories and toolchains for fast workspace creation.
#
# Resolution order (highest priority first):
#   1. --mirror <DIR>     command-line flag (init / update)
#   2. mirror = ...       this config file
#   3. $HOME/tmp/mirror   built-in default
#
# Note: a `mirror:` key in sdk.yml is ignored. Configure the mirror here or
# with --mirror instead.
#
# Use cases:
#   - Store on faster SSD for better performance
#   - Use shared network location for team collaboration
#   - Separate location with more disk space
#
# Examples:
# mirror = "/fast-ssd/sdk-mirror"
# mirror = "/Volumes/ExternalDrive/mirror"
# mirror = "/mnt/shared/team-mirror"

# =============================================================================
# Default Workspace Directory
# =============================================================================
# Set the default workspace directory for 'init' command.
# Used when --workspace flag is not provided.
#
# Default: $HOME/dsdk-{target-name}
# Use cases:
#   - Organize all workspaces in a dedicated projects directory
#   - Use a different drive with more space
#   - Keep workspaces separate from personal files
#
# Examples:
# default_workspace = "/projects/workspaces"
# default_workspace = "/Volumes/Work/sdk-workspaces"
# default_workspace = "/home/user/development/sdks"

# =============================================================================
# Workspace Name Prefix
# =============================================================================
# Set the prefix for auto-generated workspace names.
# When --workspace is not specified, workspace name is: {prefix}{target-name}
#
# Default: "dsdk-"
# Use cases:
#   - Use custom prefix like "sdk-" or "dev-"
#   - Remove prefix entirely with empty string: workspace_prefix = ""
#   - Match your organization's naming convention
#
# Examples:
# workspace_prefix = "dsdk-"     # Default: ~/dsdk-adi-sdk
# workspace_prefix = "sdk-"      # Creates: ~/sdk-adi-sdk
# workspace_prefix = ""          # Creates: ~/adi-sdk (no prefix)
# workspace_prefix = "project-"  # Creates: ~/project-adi-sdk

# =============================================================================
# Skip Mirror Operations
# =============================================================================
# Skip mirror operations and clone repositories directly from remote URLs.
# Behaves as if --no-mirror flag is always specified.
#
# Default: false
# Use cases:
#   - Avoid local mirror overhead for single workspace use
#   - Reduce disk space usage when mirror is not needed
#   - Simplify workflow when always working with latest remote versions
#   - CI/CD environments where mirror adds no value
#
# Examples:
# no_mirror = true
# no_mirror = false

# =============================================================================
# Additional Copy Files
# =============================================================================
# Additional files to copy during workspace initialization.
# These are merged with copy_files from the manifest target.
# Useful for personal scripts, patches, or configuration files.
#
# Use cases:
#   - Add personal initialization scripts to all workspaces
#   - Include custom patches or configuration files
#   - Add team-specific tools or helpers
#
# Format:
#   [[workspace.copy_files]]
#   source = "path/to/source/file"
#   dest = "destination/in/workspace"
#
# Examples:
# [[workspace.copy_files]]
# source = "~/.my-scripts/personal-init.sh"
# dest = "personal-init.sh"
#
# [[workspace.copy_files]]
# source = "/path/to/patches/my-custom-fix.patch"
# dest = "patches/my-custom-fix.patch"
#
# [[workspace.copy_files]]
# source = "~/dotfiles/.vimrc"
# dest = ".vimrc"

[sources]

# =============================================================================
# Default Manifest Source
# =============================================================================
# Set the default manifest source location.
# Used when --source flag is not provided to 'init' or 'list-targets'.
# Can be a local path or git URL.
#
# Default: $HOME/devel/cim-manifests
# Note: cim also checks legacy path $HOME/devel/sdk-manager-manifests automatically
# Use cases:
#   - Use company-internal manifest repository
#   - Point to local development manifests
#   - Use fork with custom targets
#
# Examples:
# default_source = "https://github.com/mycompany/sdk-manifests"
# default_source = "git@github.com:myteam/custom-manifests.git"
# default_source = "/home/user/projects/my-manifests"
# default_source = "file:///srv/git/sdk-manifests.git"
# default_source = "/srv/git/sdk-manifests.git"   # bare repository
# default_source = "https://github.com/joabech/cim-manifests"

# =============================================================================
# Alternate Manifest Sources
# =============================================================================
# Additional manifest repositories or directories to search alongside
# default_source. When listing targets, results from all sources are merged
# and displayed grouped by source. For 'init', the first source containing
# the requested target wins (default_source is tried first).
#
# Use cases:
#   - Use company manifests + personal fork with custom targets
#   - Combine manifests from multiple teams or product lines
#   - Test new targets in a side repository before merging upstream
#
# Examples:
# [[sources.alternate_sources]]
# url = "https://github.com/myteam/custom-manifests"
#
# [[sources.alternate_sources]]
# url = "git@github.com:team-b/manifests.git"
#
# [[sources.alternate_sources]]
# url = "/home/user/experimental-manifests"

[build]

# =============================================================================
# Shell Configuration
# =============================================================================
# Override the default shell used for post-install commands and scripts.
# Useful for Windows environments or custom shell preferences.
#
# Default (Linux/macOS): bash -c
# Default (Windows): cmd /C
# Use cases:
#   - Use PowerShell instead of cmd on Windows
#   - Use specific bash version or zsh on Unix systems
#   - Support corporate environments with restricted shells
#
# Examples (Windows):
# shell = "powershell"
# shell_arg = "-Command"
#
# Examples (Unix):
# shell = "zsh"
# shell_arg = "-c"
#
# shell = "/bin/bash"
# shell_arg = "-c"

# =============================================================================
# Documentation Directories
# =============================================================================
# Additional directories to search for index.rst files when discovering documentation.
# Comma-separated list of directory names (e.g., "my_docs, custom_docs").
# These are combined with built-in defaults and per-repository settings.
#
# Built-in defaults: docs, doc, documentation, documents, . (root)
# Use cases:
#   - Add custom documentation directory names used in your repositories
#   - Support legacy or non-standard documentation locations
#   - Search additional directories across all repositories
#
# Note: Per-repository directories can be specified in sdk.yml using:
#   gits:
#     - name: my-repo
#       documentation_dir: "custom_docs"
#
# Examples:
# documentation_dirs = "my_docs"                    # Single custom directory
# documentation_dirs = "my_docs, custom_docs"       # Multiple directories
# documentation_dirs = "wiki, manual, reference"    # Multiple alternatives

# =============================================================================
# Makefile Section Dividers
# =============================================================================
# Control whether section dividers (comment banners) are inserted between
# sections in the generated Makefile. Dividers improve readability for large
# Makefiles by visually separating variables, SDK targets, install targets,
# and git repository targets.
#
# Default: false (dividers are included)
# Use cases:
#   - Set to true if you prefer minimal, compact Makefiles
#   - Keep false (or omit) for readable Makefiles with section headers
#
# To temporarily override for a single command, use --no-dividers flag:
#   cim makefile --no-dividers
#
# Examples:
# no_dividers = true     # Never add dividers to generated Makefiles
# no_dividers = false    # Always add dividers (default behavior)

[network]

# =============================================================================
# TLS Certificate Validation (Security)
# =============================================================================
# Control TLS certificate validation for toolchain and file downloads.
# This setting affects security and should be changed with caution.
#
# Values:
#   - "strict" (default): Never bypass SSL certificate validation
#     Recommended for security. Rejects downloads from servers with invalid/self-signed certs.
#   - "relaxed": Always bypass SSL certificate validation
#     Use only in corporate environments with SSL inspection/MITM proxies.
#     WARNING: Exposes you to man-in-the-middle attacks!
#   - "auto": Try strict first, fallback to relaxed if it fails
#     Attempts secure download, uses insecure fallback if needed.
#     WARNING: May allow MITM attacks on fallback!
#
# Default: "strict"
# Use cases:
#   - Corporate proxy with SSL inspection: Use "relaxed" or "auto"
#   - Standard environments: Keep "strict" (recommended)
#   - CI/CD with valid certificates: Keep "strict"
#
# SECURITY WARNING:
#   Using "relaxed" or "auto" can expose you to man-in-the-middle attacks
#   where an attacker intercepts and modifies downloaded files.
#   Only use these modes if you understand the risks and are in a controlled
#   corporate environment with SSL inspection.
#
# To temporarily override for a single command, use --cert-validation flag:
#   cim init --cert-validation relaxed
#   cim install toolchains --cert-validation auto
#
# Examples:
# cert_validation = "strict"     # Default: Maximum security, valid certs required
# cert_validation = "relaxed"    # Corporate: Bypass all cert validation (INSECURE!)
# cert_validation = "auto"       # Fallback: Try strict, use relaxed if fails (INSECURE!)

# =============================================================================
# Git Command Timeout
# =============================================================================
# Hard timeout (in seconds) for every git subprocess invocation (clone,
# fetch, checkout, ls-remote, ...). This is a backstop against hangs that
# git's own HTTP low-speed abort can't see (non-HTTP transports, a stall
# before any bytes flow, credential-helper issues) -- it kills the git
# process if it runs longer than this, no matter what it's doing.
#
# Default: 1800 (30 minutes)
# Use cases:
#   - Very large repositories (e.g. full kernel/monorepo histories) whose
#     `fetch --all --tags` legitimately takes longer than the default,
#     even with zero stalls, especially on slower links (e.g. ~10 Mbps)
#   - Lower it to fail fast in CI or scripted environments
#
# Examples:
# git_timeout_secs = 1800    # Default
# git_timeout_secs = 3600    # Large repos on slow links
# git_timeout_secs = 120     # Fail fast in CI

# =============================================================================
# Git Low-Speed Detection
# =============================================================================
# Git's own `http.lowSpeedLimit`/`http.lowSpeedTime` abort an HTTP(S)
# transfer that drops below a minimum average speed for too long. Disabled
# by default -- only `git_timeout_secs` above guards against hangs. Cloning
# very large repositories (e.g. full kernel histories) can legitimately dip
# below typical low-speed thresholds for a while without being stalled,
# which made this abort fire on healthy clones. Set both values below to
# opt back in.
#
# Values:
#   - low_speed_limit: minimum average transfer speed, in bytes/sec
#   - low_speed_time_secs: seconds the transfer may stay below that speed
#     before git aborts it
#
# Examples:
# low_speed_limit = 1000        # Abort if slower than 1000 bytes/sec...
# low_speed_time_secs = 30      # ...for more than 30 seconds

[bootstrap]

# =============================================================================
# Bootstrap Phases
# =============================================================================
# Ordered list of phases `cim bootstrap` runs after creating the workspace.
# Each name must match a phase the target's sdk.yml declares (or one of the
# standard phases: envsetup, build, clean, test, flash, help) and resolves
# to a `make sdk-<phase>` call. Execution stops at the first failing phase.
#
# Default (when this key is omitted entirely): ["envsetup", "build", "test"]
# Set to an empty list to disable phase execution and only create the
# workspace.
#
# Examples:
# phases = ["envsetup", "build", "test"]   # Default behavior, spelled out
# phases = ["envsetup", "build"]           # Skip running tests
# phases = []                              # Only create the workspace

# =============================================================================
# Bootstrap Force/Symlink
# =============================================================================
# Whether `cim bootstrap` passes --force and --symlink to the underlying
# `cim init`. Both default to false: `cim bootstrap` will not remove an
# existing workspace directory, and will not symlink toolchains/pip to the
# mirror, unless explicitly enabled here.
#
# Examples:
# force = true      # Remove an existing workspace directory before init
# symlink = true     # Install toolchains/pip to mirror with symlinks

# =============================================================================
# Bootstrap Parallel Jobs
# =============================================================================
# Parallel job count passed as `-j<N>` to each `make sdk-<phase>` command
# `cim bootstrap` runs. Absent entirely -> the number of logical CPUs on
# this machine, queried at runtime (never hardcoded). Set explicitly to
# override that default, e.g. to match a CI runner's allotted CPUs or to
# limit resource usage.
#
# Examples:
# jobs = 4      # Always build with 4 parallel jobs
# jobs = 1      # Force serial builds
"#
        .to_string()
    }

    /// Load user config from the default location
    /// Returns None if file doesn't exist, or Ok(UserConfig) if successfully loaded
    pub fn load() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let path = Self::default_path();
        Self::load_from(&path)
    }

    /// Load user config from a specific path
    /// Returns None if file doesn't exist, or Ok(UserConfig) if successfully loaded
    pub fn load_from<P: AsRef<Path>>(path: P) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let path = path.as_ref();

        if !path.exists() {
            return Ok(None);
        }

        let content = fs::read_to_string(path)
            .map_err(|e| format!("Failed to read user config {}: {}", path.display(), e))?;

        let config: UserConfig = toml::from_str(&content)
            .map_err(|e| format!("Failed to parse user config {}: {}", path.display(), e))?;

        Ok(Some(config))
    }

    /// Ensure template config file exists, creating it if necessary
    /// This should be called when running cim without arguments
    /// Returns true if template was created, false if it already existed
    pub fn ensure_template_exists() -> Result<bool, Box<dyn std::error::Error>> {
        let path = Self::default_path();

        if path.exists() {
            return Ok(false);
        }

        // Create parent directories if they don't exist
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                fs::create_dir_all(parent).map_err(|e| {
                    format!(
                        "Failed to create config directory {}: {}",
                        parent.display(),
                        e
                    )
                })?;
            }
        }

        // Generate and write template
        let template = Self::generate_template();
        fs::write(&path, template).map_err(|e| {
            format!(
                "Failed to write template config to {}: {}",
                path.display(),
                e
            )
        })?;

        messages::status("");
        messages::info(&format!(
            "Created user config template at: {}",
            path.display()
        ));
        messages::info("Edit this file to customize cim settings.");
        messages::info("To regenerate: delete the file and run 'cim' again.");
        messages::status("");

        Ok(true)
    }

    /// Apply user config overrides to a SdkConfig
    /// Returns the number of overrides applied
    pub fn apply_to_sdk_config(&self, config: &mut SdkConfig, verbose: bool) -> usize {
        let mut override_count = 0;

        if let Some(ref user_copy_files) = self.workspace.copy_files {
            if verbose {
                messages::verbose(&format!(
                    "User config: adding {} additional copy_files entries",
                    user_copy_files.len()
                ));
            }
            let mut merged = config.copy_files.clone().unwrap_or_default();
            merged.extend(user_copy_files.clone());
            config.copy_files = Some(merged);
            override_count += 1;
        }

        override_count
    }

    /// List all configuration values in key=value format (similar to git config -l)
    /// Uses dot notation for nested tables/arrays (e.g., workspace.copy_files.0.source=/path).
    /// Generic over the current schema: derived from a `toml::Value` serialization of
    /// `self`, so a new table/field never needs separate wiring here.
    pub fn list_all(&self) -> Vec<String> {
        let value = match toml::Value::try_from(self) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        let mut lines = Vec::new();
        flatten_toml_value("", &value, &mut lines);
        lines
    }

    /// Get a specific configuration value by key.
    /// Supports dot notation for nested values (e.g., "workspace.copy_files.0.source").
    pub fn get_value(&self, key: &str) -> Option<String> {
        self.list_all().into_iter().find_map(|line| {
            let (k, v) = line.split_once('=')?;
            (k == key).then(|| v.to_string())
        })
    }
}

/// Recursively flatten a `toml::Value` into `key=value` lines, joining nested
/// table/array path segments with `.` (e.g. `workspace.copy_files.0.source=...`).
fn flatten_toml_value(prefix: &str, value: &toml::Value, out: &mut Vec<String>) {
    match value {
        toml::Value::Table(table) => {
            for (key, val) in table {
                flatten_toml_value(&dotted_key(prefix, key), val, out);
            }
        }
        toml::Value::Array(items) => {
            for (idx, val) in items.iter().enumerate() {
                flatten_toml_value(&dotted_key(prefix, &idx.to_string()), val, out);
            }
        }
        scalar => out.push(format!("{prefix}={}", display_toml_scalar(scalar))),
    }
}

fn dotted_key(prefix: &str, segment: &str) -> String {
    if prefix.is_empty() {
        segment.to_string()
    } else {
        format!("{prefix}.{segment}")
    }
}

/// Render a scalar `toml::Value` the way `list_all`/`get_value` have always
/// rendered it: unquoted, e.g. `mirror=/path` not `mirror="/path"`.
fn display_toml_scalar(value: &toml::Value) -> String {
    match value {
        toml::Value::String(s) => s.clone(),
        toml::Value::Integer(i) => i.to_string(),
        toml::Value::Float(f) => f.to_string(),
        toml::Value::Boolean(b) => b.to_string(),
        toml::Value::Datetime(d) => d.to_string(),
        toml::Value::Table(_) | toml::Value::Array(_) => value.to_string(),
    }
}

/// Load SDK configuration along with any embedded OS dependencies.
///
/// # Errors
///
/// Returns an error if:
/// - The config file cannot be read or parsed
/// - The YAML format is invalid
/// - The YAML structure doesn't match the expected schema
pub fn load_config_with_os_deps<P: AsRef<Path>>(
    path: P,
) -> Result<(SdkConfig, Option<OsDependencies>), Box<dyn std::error::Error>> {
    let path_buf = path.as_ref().to_path_buf();
    let config = load_config(&path_buf)?;

    // Try to load os-dependencies.yml from the same directory as sdk.yml
    let os_deps = if let Some(config_dir) = path_buf.parent() {
        let os_deps_path = config_dir.join(workspace::OS_DEPS_FILE);
        if os_deps_path.exists() {
            match load_os_dependencies(&os_deps_path) {
                Ok(deps) => Some(deps),
                Err(e) => {
                    messages::verbose(&format!(
                        "Warning: Failed to load os-dependencies.yml: {}",
                        e
                    ));
                    None
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    Ok((config, os_deps))
}

/// Determines the certificate validation mode based on CLI flag or user config.
///
/// # Arguments
///
/// * `cli_override` - Optional CLI flag value that takes precedence over config
///
/// # Returns
///
/// Returns a tuple of (mode, show_warning) where:
/// - mode: "strict", "relaxed", or "auto"
/// - show_warning: Whether to display security warning to user
///
/// # Behavior
///
/// Priority order:
/// 1. CLI flag (--cert-validation) if provided
/// 2. User config cert_validation setting
/// 3. Default to "strict" if neither is set
///
/// Security warnings are shown when:
/// - Mode is "relaxed" or "auto"
/// - The setting comes from config (not CLI flag, as CLI users are aware)
pub fn get_cert_validation_mode(cli_override: Option<&str>) -> (String, bool) {
    // CLI flag takes highest priority
    if let Some(mode) = cli_override {
        let mode_str = mode.to_string();
        // No warning for CLI override - user explicitly chose this
        return (mode_str, false);
    }

    // Try to load from user config
    if let Ok(Some(user_config)) = UserConfig::load() {
        if let Some(mode) = user_config.network.cert_validation {
            let show_warning = mode == "relaxed" || mode == "auto";
            return (mode, show_warning);
        }
    }

    // Default to strict mode
    ("strict".to_string(), false)
}

/// Resolve the clone order for git repositories based on their
/// `git_depends_on` fields. Returns a vector of tiers, where each tier is
/// a vector of `GitConfig` entries that can be cloned in parallel. Tiers
/// must be processed sequentially: tier 0 first, then tier 1, etc.
///
/// Uses Kahn's algorithm (BFS-based topological sort) to compute the order.
/// Returns an error if a circular dependency is detected or if a
/// `git_depends_on` entry references a repository name not in the gits list.
pub fn resolve_clone_order(gits: &[GitConfig]) -> Result<Vec<Vec<GitConfig>>, String> {
    if gits.is_empty() {
        return Ok(vec![]);
    }

    // Build a name → index lookup
    let name_to_index: HashMap<&str, usize> = gits
        .iter()
        .enumerate()
        .map(|(i, g)| (g.name.as_str(), i))
        .collect();

    // Validate all git_depends_on references exist in the gits list
    for git_cfg in gits {
        if let Some(deps) = &git_cfg.git_depends_on {
            for dep in deps {
                if !name_to_index.contains_key(dep.as_str()) {
                    return Err(format!(
                        "Repository '{}' has git_depends_on '{}', \
                         which is not defined in the gits list",
                        git_cfg.name, dep
                    ));
                }
            }
        }
    }

    // Build adjacency list and compute in-degrees for Kahn's algorithm
    let n = gits.len();
    let mut in_degree = vec![0usize; n];
    let mut dependents: Vec<Vec<usize>> = vec![vec![]; n];

    for (i, git_cfg) in gits.iter().enumerate() {
        if let Some(deps) = &git_cfg.git_depends_on {
            let unique_deps: HashSet<&str> = deps.iter().map(|s| s.as_str()).collect();
            in_degree[i] = unique_deps.len();
            for dep in &unique_deps {
                let dep_idx = name_to_index[dep];
                dependents[dep_idx].push(i);
            }
        }
    }

    // BFS: process nodes tier by tier
    let mut tiers: Vec<Vec<GitConfig>> = Vec::new();
    let mut queue: VecDeque<usize> = VecDeque::new();
    let mut processed = 0usize;

    // Seed with all repos that have no dependencies (in_degree == 0)
    for (i, &deg) in in_degree.iter().enumerate() {
        if deg == 0 {
            queue.push_back(i);
        }
    }

    while !queue.is_empty() {
        // Drain the current queue into a tier
        let tier_indices: Vec<usize> = queue.drain(..).collect();
        let mut tier = Vec::with_capacity(tier_indices.len());

        for &idx in &tier_indices {
            processed += 1;
            tier.push(gits[idx].clone());

            // Reduce in-degree for dependents and enqueue those that become ready
            for &dep_idx in &dependents[idx] {
                in_degree[dep_idx] -= 1;
                if in_degree[dep_idx] == 0 {
                    queue.push_back(dep_idx);
                }
            }
        }

        tiers.push(tier);
    }

    if processed != n {
        // Some repos were never processed — there's a cycle
        let unprocessed: Vec<&str> = in_degree
            .iter()
            .enumerate()
            .filter(|(_, &deg)| deg > 0)
            .map(|(i, _)| gits[i].name.as_str())
            .collect();
        return Err(format!(
            "Circular dependency detected among repositories: {}",
            unprocessed.join(", ")
        ));
    }

    Ok(tiers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use tempfile::tempdir;

    #[test]
    fn test_build_fragment_gits() {
        let folders = |v: &[&str]| Some(v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(build_fragment_gits(&[], &None), vec!["build"]);
        assert_eq!(build_fragment_gits(&[], &folders(&["./fw/mk"])), vec!["fw"]);
        assert!(build_fragment_gits(&[], &folders(&["/opt/mk"])).is_empty());
        assert_eq!(
            build_fragment_gits(&[], &folders(&["build", "own", "/opt/mk", "own/mk"])),
            vec!["own", "build"]
        );
        let marked = |name: &str| GitConfig {
            name: name.to_string(),
            fragments: Some(true),
            ..Default::default()
        };
        assert_eq!(
            build_fragment_gits(&[marked("build"), marked("own")], &folders(&["x"])),
            vec!["own", "build"]
        );
    }

    #[test]
    fn test_fragment_folders_later_entry_wins() {
        let folders = |v: &[&str]| Some(v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(fragment_folders(&[], &None), vec!["build"]);
        assert_eq!(fragment_folders(&[], &folders(&["mk"])), vec!["mk"]);
        // build_folder: the last-listed folder is searched first.
        assert_eq!(
            fragment_folders(&[], &folders(&["build", "build-own"])),
            vec!["build-own", "build"]
        );
        // Marked gits: the last marked git is searched first.
        let marked = |name: &str| GitConfig {
            name: name.to_string(),
            fragments: Some(true),
            ..Default::default()
        };
        assert_eq!(
            fragment_folders(&[marked("build"), marked("build-own")], &None),
            vec!["build-own", "build"]
        );
    }

    const YAML: &str = r#"
mirror: /tmp/mirror

gits:
  - name: git
    url: git@github.com:git/git.git
    commit: v2.38.1
  - name: busybox
    url: https://github.com/mirror/busybox.git
    commit: master
    depends_on:
      - git
"#;

    #[test]
    fn test_load_config_valid() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join(workspace::SDK_CONFIG_FILE);
        let mut file = File::create(&file_path).unwrap();
        file.write_all(YAML.as_bytes()).unwrap();
        let config = load_config(&file_path).unwrap();
        assert_eq!(config.gits.len(), 2);
        assert_eq!(config.gits[0].name, "git");
        assert_eq!(
            config.gits[1].build_depends_on.as_ref().unwrap(),
            &vec!["git".to_string()]
        );
    }

    #[test]
    fn test_manifest_mirror_key_is_ignored() {
        // A manifest carrying a `mirror:` key still parses; the key is dropped.
        let yaml = "mirror: /some/manifest/mirror\ngits: []\n";
        let dir = tempdir().unwrap();
        let file_path = dir.path().join(workspace::SDK_CONFIG_FILE);
        let mut file = File::create(&file_path).unwrap();
        file.write_all(yaml.as_bytes()).unwrap();

        assert!(load_config(&file_path).is_ok());
    }

    #[test]
    fn test_missing_mirror_key_loads() {
        // `mirror:` is not required; a manifest without it loads fine.
        let yaml = "gits: []\n";
        let dir = tempdir().unwrap();
        let file_path = dir.path().join(workspace::SDK_CONFIG_FILE);
        let mut file = File::create(&file_path).unwrap();
        file.write_all(yaml.as_bytes()).unwrap();

        assert!(load_config(&file_path).is_ok());
    }

    #[test]
    fn test_commit_leading_zero_preserved() {
        // Regression test: an unquoted, all-digit commit hash with a
        // leading zero must not be reinterpreted as a decimal integer
        // (which would silently drop the leading zero).
        let yaml =
            "gits:\n  - name: git\n    url: https://example.com/git.git\n    commit: 0111250\n";
        let dir = tempdir().unwrap();
        let file_path = dir.path().join(workspace::SDK_CONFIG_FILE);
        let mut file = File::create(&file_path).unwrap();
        file.write_all(yaml.as_bytes()).unwrap();

        let config = load_config(&file_path).unwrap();
        assert_eq!(config.gits[0].commit, "0111250");
    }

    #[test]
    fn test_quote_numeric_commit_values() {
        assert_eq!(
            quote_numeric_commit_values("    commit: 0111250\n"),
            "    commit: \"0111250\"\n"
        );
        assert_eq!(
            quote_numeric_commit_values("    commit: main\n"),
            "    commit: main\n"
        );
        assert_eq!(
            quote_numeric_commit_values("    commit: \"0111250\"\n"),
            "    commit: \"0111250\"\n"
        );
        assert_eq!(
            quote_numeric_commit_values("    commit: 20240315  # a comment\n"),
            "    commit: \"20240315\"  # a comment\n"
        );
    }

    #[test]
    fn test_load_config_invalid() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("bad.yml");
        let mut file = File::create(&file_path).unwrap();
        file.write_all(b"not: yaml: - at all").unwrap();
        let result = load_config(&file_path);
        assert!(result.is_err());
    }

    fn parse_install(yaml: &str) -> InstallConfig {
        noyalib::from_str(yaml).expect("install entry should parse")
    }

    #[test]
    fn test_sentinel_absent_is_disabled() {
        let install = parse_install("name: foo\n");
        assert_eq!(install.sentinel, None);
        assert_eq!(install.sentinel_path(), None);
    }

    #[test]
    fn test_sentinel_bool_true_derives_path_from_name() {
        let install = parse_install("name: foo\nsentinel: true\n");
        assert_eq!(install.sentinel, Some(true));
        assert_eq!(
            install.sentinel_path().as_deref(),
            Some(".cim/foo-installed")
        );
    }

    #[test]
    fn test_sentinel_bool_false_is_disabled() {
        let install = parse_install("name: foo\nsentinel: false\n");
        assert_eq!(install.sentinel, Some(false));
        assert_eq!(install.sentinel_path(), None);
    }

    #[test]
    fn test_sentinel_legacy_string_is_treated_as_true() {
        // Backward compatibility: an arbitrary legacy sentinel path string is
        // treated as a truthy flag; its content is ignored in favor of a
        // path derived from `name`.
        let install = parse_install("name: foo\nsentinel: .cim/.foo-installed\n");
        assert_eq!(install.sentinel, Some(true));
        assert_eq!(
            install.sentinel_path().as_deref(),
            Some(".cim/foo-installed")
        );
    }

    #[test]
    fn test_sentinel_string_false_is_disabled() {
        for value in ["false", "FALSE", "False"] {
            let install = parse_install(&format!("name: foo\nsentinel: \"{value}\"\n"));
            assert_eq!(
                install.sentinel,
                Some(false),
                "value {value} should disable sentinel"
            );
            assert_eq!(install.sentinel_path(), None);
        }
    }

    #[test]
    fn test_yaml_anchors_and_aliases() {
        let yaml_with_anchors = r#"
mirror: /tmp/mirror

# Define common build steps with anchor
common_steps: &shared_build
  - "@echo Building"
  - make all

gits:
  - name: repo1
    url: https://github.com/example/repo1.git
    commit: main
    build: *shared_build

  - name: repo2
    url: https://github.com/example/repo2.git
    commit: main
    build: *shared_build
"#;
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("anchor_test.yml");
        let mut file = File::create(&file_path).unwrap();
        file.write_all(yaml_with_anchors.as_bytes()).unwrap();

        let config = load_config(&file_path).unwrap();

        // Verify both repos have the same build steps from the anchor
        assert_eq!(config.gits.len(), 2);
        assert_eq!(config.gits[0].name, "repo1");
        assert_eq!(config.gits[1].name, "repo2");

        let build1 = config.gits[0].build.as_ref().unwrap();
        let build2 = config.gits[1].build.as_ref().unwrap();

        assert_eq!(build1.len(), 2);
        assert_eq!(build1[0], "@echo Building");
        assert_eq!(build1[1], "make all");

        // Both should have identical content from the anchor
        assert_eq!(build1, build2);
    }

    #[test]
    fn test_quoted_reserved_characters() {
        let yaml_with_quotes = r#"
mirror: /tmp/mirror

gits:
  - name: test
    url: https://github.com/example/test.git
    commit: main
    build:
      - "@echo This must be quoted"
      - make test
"#;
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("quoted_test.yml");
        let mut file = File::create(&file_path).unwrap();
        file.write_all(yaml_with_quotes.as_bytes()).unwrap();

        let config = load_config(&file_path).unwrap();
        let build = config.gits[0].build.as_ref().unwrap();

        assert_eq!(build[0], "@echo This must be quoted");
        assert_eq!(build[1], "make test");
    }

    #[test]
    fn test_build_depends_on_only() {
        let yaml = r#"
mirror: /tmp/mirror
gits: []
build:
  depends_on:
    - zephyrproject/zephyr
    - some-other-repo
"#;
        let dir = tempdir().unwrap();
        let file_path = dir.path().join(workspace::SDK_CONFIG_FILE);
        let mut file = File::create(&file_path).unwrap();
        file.write_all(yaml.as_bytes()).unwrap();

        let config = load_config(&file_path).unwrap();
        let build = config
            .build
            .as_ref()
            .expect("build section should be present");
        assert_eq!(build.commands(), &[] as &[String]);
        let expected: Vec<String> = vec![
            "zephyrproject/zephyr".to_string(),
            "some-other-repo".to_string(),
        ];
        assert_eq!(build.depends_on(), Some(expected.as_slice()));
    }

    #[test]
    fn test_build_unknown_field_error() {
        let yaml = r#"
mirror: /tmp/mirror
gits: []
build:
  typo_field: value
"#;
        let dir = tempdir().unwrap();
        let file_path = dir.path().join(workspace::SDK_CONFIG_FILE);
        let mut file = File::create(&file_path).unwrap();
        file.write_all(yaml.as_bytes()).unwrap();

        let result = load_config(&file_path);
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("unrecognized field") && msg.contains("typo_field"),
            "expected error mentioning 'unrecognized field' and 'typo_field', got: {msg}"
        );
    }

    #[test]
    fn test_install_depends_on_gits() {
        let yaml = r#"
mirror: /tmp/mirror
gits:
  - name: zephyr
    url: https://github.com/zephyrproject-rtos/zephyr.git
    commit: main
install:
  - name: zephyr-python-deps
    depends_on_gits:
      - zephyr
    commands:
      - pip install -r requirements.txt
"#;
        let dir = tempdir().unwrap();
        let file_path = dir.path().join(workspace::SDK_CONFIG_FILE);
        let mut file = File::create(&file_path).unwrap();
        file.write_all(yaml.as_bytes()).unwrap();

        let config = load_config(&file_path).unwrap();
        let install = config.install.as_ref().expect("install section missing");
        assert_eq!(install[0].depends_on_gits, Some(vec!["zephyr".to_string()]));
    }

    #[test]
    fn test_install_depends_on_gits_defaults_to_none() {
        let yaml = r#"
mirror: /tmp/mirror
gits: []
install:
  - name: standalone-tool
    commands:
      - echo install
"#;
        let dir = tempdir().unwrap();
        let file_path = dir.path().join(workspace::SDK_CONFIG_FILE);
        let mut file = File::create(&file_path).unwrap();
        file.write_all(yaml.as_bytes()).unwrap();

        let config = load_config(&file_path).unwrap();
        let install = config.install.as_ref().expect("install section missing");
        assert_eq!(install[0].depends_on_gits, None);
    }

    #[test]
    fn test_user_config_template_generation() {
        let template = UserConfig::generate_template();

        // Verify template is not empty
        assert!(!template.is_empty());

        // Verify template contains all supported fields as comments
        assert!(template.contains("mirror"));
        assert!(template.contains("default_workspace"));
        assert!(template.contains("default_source"));
        assert!(template.contains("copy_files"));

        // Verify template has proper structure
        assert!(template.contains("Code in Motion Configuration"));
        assert!(template.contains("~/.config/cim/config.toml"));

        // Verify template is valid TOML
        let parsed: Result<UserConfig, _> = toml::from_str(&template);
        assert!(parsed.is_ok());

        let config = parsed.unwrap();
        // Template has most fields commented out, so they should be None/empty
        assert!(config.workspace.mirror.is_none());
        assert!(config.workspace.default_workspace.is_none());
        assert!(config.sources.default_source.is_none());
        assert!(config.workspace.no_mirror.is_none());
        assert!(config.workspace.copy_files.is_none());
    }

    #[test]
    fn test_user_config_load_nonexistent() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        // Verify file doesn't exist initially
        assert!(!config_path.exists());

        // Load should return None without creating file
        let result = UserConfig::load_from(&config_path);
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());

        // Verify file was NOT created (new behavior)
        assert!(!config_path.exists());
    }

    #[test]
    fn test_user_config_ensure_template_exists() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("subdir").join("config.toml");

        // Verify file doesn't exist initially
        assert!(!config_path.exists());

        // Manually call the template creation logic
        // Create parent directories
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();

        // Generate and write template
        let template = UserConfig::generate_template();
        fs::write(&config_path, template).unwrap();

        // Verify file was created
        assert!(config_path.exists());

        // Verify created file is valid TOML
        let content = fs::read_to_string(&config_path).unwrap();
        let parsed: Result<UserConfig, _> = toml::from_str(&content);
        assert!(parsed.is_ok());
    }

    #[test]
    fn test_user_config_load_with_values() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        // Create a config with actual values
        let config_content = r#"
[workspace]
mirror = "/custom/mirror"
default_workspace = "/custom/workspace"

[[workspace.copy_files]]
source = "file1.txt"
dest = "dest1.txt"

[[workspace.copy_files]]
source = "file2.txt"
dest = "dest2.txt"

[sources]
default_source = "https://example.com/manifests"
"#;
        fs::write(&config_path, config_content).unwrap();

        // Load the config
        let result = UserConfig::load_from(&config_path);
        assert!(result.is_ok());

        let config = result.unwrap();
        assert!(config.is_some());

        let config = config.unwrap();
        assert_eq!(
            config.workspace.mirror.unwrap().to_str().unwrap(),
            "/custom/mirror"
        );
        assert_eq!(
            config
                .workspace
                .default_workspace
                .unwrap()
                .to_str()
                .unwrap(),
            "/custom/workspace"
        );
        assert_eq!(
            config.sources.default_source.unwrap(),
            "https://example.com/manifests"
        );

        let copy_files = config.workspace.copy_files.unwrap();
        assert_eq!(copy_files.len(), 2);
        assert_eq!(copy_files[0].source, "file1.txt");
        assert_eq!(copy_files[0].dest, "dest1.txt");
    }

    #[test]
    fn test_user_config_partial_values() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        // Create a config with only some values set
        let config_content = r#"
[workspace]
mirror = "/only/mirror/set"
# default_workspace not set
"#;
        fs::write(&config_path, config_content).unwrap();

        // Load the config
        let result = UserConfig::load_from(&config_path);
        assert!(result.is_ok());

        let config = result.unwrap().unwrap();
        assert!(config.workspace.mirror.is_some());
        assert!(config.workspace.default_workspace.is_none());
        assert!(config.sources.default_source.is_none());
        assert!(config.workspace.copy_files.is_none());
    }

    /// Helper to create a GitConfig for testing resolve_clone_order
    fn make_git(name: &str, git_depends_on: Option<Vec<&str>>) -> GitConfig {
        GitConfig {
            name: name.to_string(),
            url: format!("https://example.com/{}.git", name),
            commit: "main".to_string(),
            git_depends_on: git_depends_on.map(|v| v.into_iter().map(String::from).collect()),
            ..Default::default()
        }
    }

    #[test]
    fn test_resolve_clone_order_empty() {
        let result = resolve_clone_order(&[]);
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn test_resolve_clone_order_no_dependencies() {
        let gits = vec![
            make_git("repo-a", None),
            make_git("repo-b", None),
            make_git("repo-c", None),
        ];
        let tiers = resolve_clone_order(&gits).unwrap();
        // All repos should be in a single tier since none have dependencies
        assert_eq!(tiers.len(), 1);
        assert_eq!(tiers[0].len(), 3);
    }

    #[test]
    fn test_resolve_clone_order_linear_chain() {
        // c depends on b, b depends on a
        let gits = vec![
            make_git("a", None),
            make_git("b", Some(vec!["a"])),
            make_git("c", Some(vec!["b"])),
        ];
        let tiers = resolve_clone_order(&gits).unwrap();
        assert_eq!(tiers.len(), 3);
        assert_eq!(tiers[0].len(), 1);
        assert_eq!(tiers[0][0].name, "a");
        assert_eq!(tiers[1].len(), 1);
        assert_eq!(tiers[1][0].name, "b");
        assert_eq!(tiers[2].len(), 1);
        assert_eq!(tiers[2][0].name, "c");
    }

    #[test]
    fn test_resolve_clone_order_fan_out() {
        // b, c, d all depend on a (the nested repo pattern)
        let gits = vec![
            make_git("parent", None),
            make_git("parent/child1", Some(vec!["parent"])),
            make_git("parent/child2", Some(vec!["parent"])),
            make_git("parent/child3", Some(vec!["parent"])),
        ];
        let tiers = resolve_clone_order(&gits).unwrap();
        assert_eq!(tiers.len(), 2);
        assert_eq!(tiers[0].len(), 1);
        assert_eq!(tiers[0][0].name, "parent");
        assert_eq!(tiers[1].len(), 3);
        let tier1_names: HashSet<String> = tiers[1].iter().map(|g| g.name.clone()).collect();
        assert!(tier1_names.contains("parent/child1"));
        assert!(tier1_names.contains("parent/child2"));
        assert!(tier1_names.contains("parent/child3"));
    }

    #[test]
    fn test_resolve_clone_order_circular_dependency() {
        let gits = vec![
            make_git("a", Some(vec!["b"])),
            make_git("b", Some(vec!["a"])),
        ];
        let result = resolve_clone_order(&gits);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("Circular dependency"));
    }

    #[test]
    fn test_resolve_clone_order_missing_dependency() {
        let gits = vec![make_git("a", Some(vec!["nonexistent"]))];
        let result = resolve_clone_order(&gits);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("nonexistent"));
        assert!(err.contains("not defined"));
    }

    #[test]
    fn test_resolve_clone_order_ignores_build_depends_on() {
        // build_depends_on references non-git targets — should not affect clone order
        let gits = vec![GitConfig {
            name: "my-repo".to_string(),
            url: "https://example.com/my-repo.git".to_string(),
            commit: "main".to_string(),
            build_depends_on: Some(vec!["sdk-envsetup".to_string()]),
            ..Default::default()
        }];
        let tiers = resolve_clone_order(&gits).unwrap();
        assert_eq!(tiers.len(), 1);
        assert_eq!(tiers[0][0].name, "my-repo");
    }

    #[test]
    fn test_resolve_clone_order_multiple_dependencies() {
        // d depends on both b and c; b and c depend on a
        let gits = vec![
            make_git("a", None),
            make_git("b", Some(vec!["a"])),
            make_git("c", Some(vec!["a"])),
            make_git("d", Some(vec!["b", "c"])),
        ];
        let tiers = resolve_clone_order(&gits).unwrap();
        assert_eq!(tiers.len(), 3);
        assert_eq!(tiers[0][0].name, "a");
        assert_eq!(tiers[1].len(), 2);
        assert_eq!(tiers[2].len(), 1);
        assert_eq!(tiers[2][0].name, "d");
    }

    #[test]
    fn test_user_config_alternate_sources_table() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        let content = r#"
[sources]
default_source = "https://example.com/manifests"

[[sources.alternate_sources]]
url = "https://alt1.com/repo"

[[sources.alternate_sources]]
url = "https://alt2.com/repo"
"#;
        fs::write(&config_path, content).unwrap();

        let config = UserConfig::load_from(&config_path).unwrap().unwrap();
        assert_eq!(
            config.sources.default_source.unwrap(),
            "https://example.com/manifests"
        );
        let alts = config.sources.alternate_sources.unwrap();
        assert_eq!(alts.len(), 2);
        assert_eq!(alts[0].url, "https://alt1.com/repo");
        assert_eq!(alts[1].url, "https://alt2.com/repo");
    }

    #[test]
    fn test_user_config_alternate_sources_ssh() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        let content = r#"
[[sources.alternate_sources]]
url = "git@github.com:team/manifests.git"
"#;
        fs::write(&config_path, content).unwrap();

        let config = UserConfig::load_from(&config_path).unwrap().unwrap();
        let alts = config.sources.alternate_sources.unwrap();
        assert_eq!(alts.len(), 1);
        assert_eq!(alts[0].url, "git@github.com:team/manifests.git");
    }

    #[test]
    fn test_user_config_git_timeout_secs() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        fs::write(&config_path, "[network]\ngit_timeout_secs = 1800\n").unwrap();

        let config = UserConfig::load_from(&config_path).unwrap().unwrap();
        assert_eq!(config.network.git_timeout_secs, Some(1800));
        assert_eq!(
            config.get_value("network.git_timeout_secs"),
            Some("1800".to_string())
        );
        assert_eq!(
            config.list_all(),
            vec!["network.git_timeout_secs=1800".to_string()]
        );
    }

    #[test]
    fn test_user_config_git_timeout_secs_absent() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        fs::write(&config_path, "").unwrap();

        let config = UserConfig::load_from(&config_path).unwrap().unwrap();
        assert_eq!(config.network.git_timeout_secs, None);
        assert_eq!(config.get_value("network.git_timeout_secs"), None);
    }

    #[test]
    fn test_user_config_low_speed_settings() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        fs::write(
            &config_path,
            "[network]\nlow_speed_limit = 1000\nlow_speed_time_secs = 30\n",
        )
        .unwrap();

        let config = UserConfig::load_from(&config_path).unwrap().unwrap();
        assert_eq!(config.network.low_speed_limit, Some(1000));
        assert_eq!(config.network.low_speed_time_secs, Some(30));
        assert_eq!(
            config.get_value("network.low_speed_limit"),
            Some("1000".to_string())
        );
        assert_eq!(
            config.get_value("network.low_speed_time_secs"),
            Some("30".to_string())
        );
    }

    #[test]
    fn test_user_config_low_speed_settings_absent_by_default() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        fs::write(&config_path, "").unwrap();

        let config = UserConfig::load_from(&config_path).unwrap().unwrap();
        assert_eq!(config.network.low_speed_limit, None);
        assert_eq!(config.network.low_speed_time_secs, None);
    }

    #[test]
    fn test_user_config_no_alternate_sources() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        let content = r#"
[sources]
default_source = "https://example.com/manifests"
"#;
        fs::write(&config_path, content).unwrap();

        let config = UserConfig::load_from(&config_path).unwrap().unwrap();
        assert!(config.sources.alternate_sources.is_none());
    }

    fn copy_file_config(
        headers: Option<BTreeMap<String, String>>,
        basic_auth: Option<String>,
    ) -> CopyFileConfig {
        CopyFileConfig {
            source: "https://example.com/file.tgz".to_string(),
            dest: "downloads/file.tgz".to_string(),
            cache: None,
            sha256: None,
            post_data: None,
            symlink: None,
            headers,
            basic_auth,
            os: None,
        }
    }

    #[test]
    fn test_resolved_headers_none() {
        let cf = copy_file_config(None, None);
        assert_eq!(cf.resolved_headers().unwrap(), vec![]);
    }

    #[test]
    fn test_resolved_headers_expands_env_var() {
        std::env::set_var("TEST_CS_TOKEN", "abc123");
        let cf = copy_file_config(
            Some(BTreeMap::from([(
                "Authorization".to_string(),
                "Bearer $TEST_CS_TOKEN".to_string(),
            )])),
            None,
        );
        assert_eq!(
            cf.resolved_headers().unwrap(),
            vec![("Authorization".to_string(), "Bearer abc123".to_string())]
        );
        std::env::remove_var("TEST_CS_TOKEN");
    }

    #[test]
    fn test_resolved_headers_missing_env_var() {
        std::env::remove_var("TEST_CS_TOKEN_MISSING");
        let cf = copy_file_config(
            Some(BTreeMap::from([(
                "Authorization".to_string(),
                "Bearer $TEST_CS_TOKEN_MISSING".to_string(),
            )])),
            None,
        );
        let err = cf.resolved_headers().unwrap_err();
        assert!(err.contains("TEST_CS_TOKEN_MISSING"));
    }

    #[test]
    fn test_resolved_headers_case_insensitive_duplicate() {
        let cf = copy_file_config(
            Some(BTreeMap::from([
                ("Authorization".to_string(), "a".to_string()),
                ("authorization".to_string(), "b".to_string()),
            ])),
            None,
        );
        assert!(cf.resolved_headers().is_err());
    }

    #[test]
    fn test_resolved_headers_conflicts_with_basic_auth() {
        let cf = copy_file_config(
            Some(BTreeMap::from([(
                "Authorization".to_string(),
                "Bearer x".to_string(),
            )])),
            Some("token:secret".to_string()),
        );
        let err = cf.resolved_headers().unwrap_err();
        assert!(err.contains("basic_auth"));
    }

    #[test]
    fn test_resolved_headers_case_insensitive_authorization_conflicts_with_basic_auth() {
        let cf = copy_file_config(
            Some(BTreeMap::from([(
                "authorization".to_string(),
                "Bearer x".to_string(),
            )])),
            Some("token:secret".to_string()),
        );
        assert!(cf.resolved_headers().is_err());
    }

    #[test]
    fn test_resolved_headers_other_header_allowed_alongside_basic_auth() {
        let cf = copy_file_config(
            Some(BTreeMap::from([(
                "X-Api-Key".to_string(),
                "abc".to_string(),
            )])),
            Some("token:secret".to_string()),
        );
        assert!(cf.resolved_headers().is_ok());
    }

    #[test]
    fn test_resolved_basic_auth_none() {
        let cf = copy_file_config(None, None);
        assert_eq!(cf.resolved_basic_auth().unwrap(), None);
    }

    #[test]
    fn test_resolved_basic_auth_expands_env_var() {
        std::env::set_var("TEST_CS_TOKEN2", "xyz789");
        let cf = copy_file_config(None, Some("token:$TEST_CS_TOKEN2".to_string()));
        assert_eq!(
            cf.resolved_basic_auth().unwrap(),
            Some(("token".to_string(), "xyz789".to_string()))
        );
        std::env::remove_var("TEST_CS_TOKEN2");
    }

    #[test]
    fn test_resolved_basic_auth_missing_env_var() {
        std::env::remove_var("TEST_CS_TOKEN2_MISSING");
        let cf = copy_file_config(None, Some("token:$TEST_CS_TOKEN2_MISSING".to_string()));
        let err = cf.resolved_basic_auth().unwrap_err();
        assert!(err.contains("TEST_CS_TOKEN2_MISSING"));
    }

    #[test]
    fn test_resolved_basic_auth_malformed_value() {
        let cf = copy_file_config(None, Some("no-colon-here".to_string()));
        assert!(cf.resolved_basic_auth().is_err());
    }

    fn toolchain_config(
        headers: Option<BTreeMap<String, String>>,
        basic_auth: Option<String>,
    ) -> ToolchainConfig {
        ToolchainConfig {
            name: Some("toolchain_files.tgz".to_string()),
            url: "https://example.com/toolchain".to_string(),
            destination: "toolchains/test".to_string(),
            strip_components: None,
            os: None,
            arch: None,
            sha256: None,
            mirror_destination: None,
            environment: None,
            post_install_commands: None,
            headers,
            basic_auth,
        }
    }

    // ToolchainConfig delegates to the same resolve_headers_map/
    // resolve_basic_auth_value helpers as CopyFileConfig (tested exhaustively
    // above), so these just confirm the delegation is wired up.
    #[test]
    fn test_toolchain_resolved_headers_none() {
        let tc = toolchain_config(None, None);
        assert_eq!(tc.resolved_headers().unwrap(), vec![]);
    }

    #[test]
    fn test_toolchain_resolved_headers_expands_env_var() {
        std::env::set_var("TEST_TOOLCHAIN_TOKEN", "secret-token");
        let tc = toolchain_config(
            Some(BTreeMap::from([(
                "Authorization".to_string(),
                "Bearer $TEST_TOOLCHAIN_TOKEN".to_string(),
            )])),
            None,
        );
        assert_eq!(
            tc.resolved_headers().unwrap(),
            vec![(
                "Authorization".to_string(),
                "Bearer secret-token".to_string()
            )]
        );
        std::env::remove_var("TEST_TOOLCHAIN_TOKEN");
    }

    #[test]
    fn test_toolchain_resolved_headers_missing_env_var() {
        std::env::remove_var("TEST_TOOLCHAIN_TOKEN_MISSING");
        let tc = toolchain_config(
            Some(BTreeMap::from([(
                "Authorization".to_string(),
                "Bearer $TEST_TOOLCHAIN_TOKEN_MISSING".to_string(),
            )])),
            None,
        );
        let err = tc.resolved_headers().unwrap_err();
        assert!(err.contains("TEST_TOOLCHAIN_TOKEN_MISSING"));
    }

    #[test]
    fn test_toolchain_resolved_basic_auth_expands_env_var() {
        std::env::set_var("TEST_TOOLCHAIN_TOKEN2", "xyz789");
        let tc = toolchain_config(None, Some("token:$TEST_TOOLCHAIN_TOKEN2".to_string()));
        assert_eq!(
            tc.resolved_basic_auth().unwrap(),
            Some(("token".to_string(), "xyz789".to_string()))
        );
        std::env::remove_var("TEST_TOOLCHAIN_TOKEN2");
    }
}
