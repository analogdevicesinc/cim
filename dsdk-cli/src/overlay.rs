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

//! Data model and merge engine for the `extends:`/`overlay:` feature.
//!
//! A target's sdk.yml may declare `extends: <base-target>@<version>` to be
//! based on another target. A derived target's own sdk.yml can freely define
//! brand-new `gits:`/`toolchains:`/`copy_files:`/`install:` entries of its
//! own -- these are merged with the base's list by simple concatenation (an
//! entry whose name/dest collides with one already in the base is a hard
//! error; use the same sdk.yml's `overlay:` key's `modify:` to change a base
//! entry instead).
//!
//! The sdk.yml's own `overlay:` key is reserved for **remove:**/**modify:**
//! operations against the fully merged (base + this target's own) content --
//! it has no `add:` of its own; new entries always go directly in sdk.yml's
//! normal `gits:`/`toolchains:`/etc. lists. This module only implements the
//! pure, in-memory merge logic; resolving `extends:` against a manifest
//! source (network or local disk) lives in `init_cmd.rs`.
//!
//! Merge order for every list section is fixed: **remove (from the base
//! only) -> combine (base-after-removal + this target's own sdk.yml
//! entries) -> modify (on the fully combined result)**. This order lets an
//! overlay "replace" a base entry (remove it, then redefine an entry with
//! the same name directly in sdk.yml) while still catching genuine name
//! collisions as hard errors, and lets `modify:` reach either an inherited
//! base entry or one of this target's own new entries.
//!
//! The phase targets (`envsetup:`/`build:`/`test:`/`clean:`/`flash:`/
//! `help:`) are not lists of named entries. A derived target's value
//! replaces the base's as a whole, so nothing needs removing or modifying.
//! To extend instead of replace, the derived target puts `${{ INHERIT }}`
//! as a list item of its `commands:` and/or `depends_on:` where the base's
//! items belong.

use crate::config::{
    deserialize_string_or_vec, CopyFileConfig, GitConfig, InstallConfig, MakefileInclude,
    MakefileIncludeConfig, SdkConfig, SdkConfigCore, SdkTarget, ToolchainConfig,
};
use crate::dependency_overlay::DependenciesOverlay;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

/// A patch applied to an existing `gits:` entry identified by `name`. Only
/// fields explicitly set in the `overlay:` key are overridden; all other
/// fields of the base entry are preserved unchanged. `name` itself is the
/// identity key and is never modified by a patch (renaming a git via overlay
/// is not supported).
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct GitPatch {
    pub name: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub commit: Option<String>,
    #[serde(default, alias = "depends_on")]
    pub build_depends_on: Option<Vec<String>>,
    #[serde(default)]
    pub git_depends_on: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub build: Option<Vec<String>>,
    #[serde(default)]
    pub documentation_dir: Option<String>,
    #[serde(
        rename = "python-deps",
        default,
        deserialize_with = "deserialize_string_or_vec"
    )]
    pub python_deps: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub group: Option<Vec<String>>,
    #[serde(default)]
    pub fragments: Option<bool>,
}

/// A patch applied to an existing `toolchains:` entry, identified by its
/// effective name (see `ToolchainConfig::get_name()`).
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ToolchainPatch {
    pub name: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub destination: Option<String>,
    #[serde(default)]
    pub strip_components: Option<u32>,
    #[serde(default)]
    pub os: Option<String>,
    #[serde(default)]
    pub arch: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub mirror_destination: Option<String>,
    #[serde(default)]
    pub environment: Option<HashMap<String, String>>,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub post_install_commands: Option<Vec<String>>,
    #[serde(default)]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub basic_auth: Option<String>,
}

/// A patch applied to an existing `install:` entry, identified by `name`.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct InstallPatch {
    pub name: String,
    #[serde(default)]
    pub depends_on: Option<Vec<String>>,
    #[serde(default, deserialize_with = "crate::config::deserialize_sentinel_flag")]
    pub sentinel: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub commands: Option<Vec<String>>,
    #[serde(default)]
    pub os: Option<String>,
}

/// A patch applied to an existing `copy_files:` entry, identified by `dest`
/// (the workspace-relative destination path, which is already unique per
/// entry).
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct CopyFilePatch {
    pub dest: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub cache: Option<bool>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub post_data: Option<String>,
    #[serde(default)]
    pub symlink: Option<bool>,
    #[serde(default)]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub basic_auth: Option<String>,
    #[serde(default)]
    pub os: Option<String>,
}

/// remove/modify diff for the `gits:` section of sdk.yml's `overlay:` key.
/// New gits go directly in the derived target's own `gits:` list instead.
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct GitsOverlay {
    /// Keep only these entries of the base, by the same identity as
    /// `remove:`. Every other base entry is removed, so entries the base
    /// adds later are not inherited. Can't be combined with `remove:`.
    #[serde(default, deserialize_with = "deserialize_keep")]
    pub keep: Option<Vec<String>>,
    #[serde(default)]
    pub remove: Vec<String>,
    #[serde(default)]
    pub modify: Vec<GitPatch>,
}

/// remove/modify diff for the `toolchains:` section of sdk.yml's `overlay:`
/// key. New toolchains go directly in the derived target's own sdk.yml instead.
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct ToolchainsOverlay {
    /// Keep only these entries of the base, by the same identity as
    /// `remove:`. Every other base entry is removed, so entries the base
    /// adds later are not inherited. Can't be combined with `remove:`.
    #[serde(default, deserialize_with = "deserialize_keep")]
    pub keep: Option<Vec<String>>,
    #[serde(default)]
    pub remove: Vec<String>,
    #[serde(default)]
    pub modify: Vec<ToolchainPatch>,
}

/// remove/modify diff for the `install:` section of sdk.yml's `overlay:`
/// key. New install targets go directly in the derived target's own sdk.yml
/// instead.
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct InstallOverlay {
    /// Keep only these entries of the base, by the same identity as
    /// `remove:`. Every other base entry is removed, so entries the base
    /// adds later are not inherited. Can't be combined with `remove:`.
    #[serde(default, deserialize_with = "deserialize_keep")]
    pub keep: Option<Vec<String>>,
    #[serde(default)]
    pub remove: Vec<String>,
    #[serde(default)]
    pub modify: Vec<InstallPatch>,
}

/// remove/modify diff for the `copy_files:` section of sdk.yml's `overlay:`
/// key. New entries go directly in the derived target's own sdk.yml instead.
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct CopyFilesOverlay {
    /// Keep only these entries of the base, by the same identity as
    /// `remove:`. Every other base entry is removed, so entries the base
    /// adds later are not inherited. Can't be combined with `remove:`.
    #[serde(default, deserialize_with = "deserialize_keep")]
    pub keep: Option<Vec<String>>,
    #[serde(default)]
    pub remove: Vec<String>,
    #[serde(default)]
    pub modify: Vec<CopyFilePatch>,
}

/// Add/override/remove diff for the `variables:` section of sdk.yml's
/// `overlay:` key. Unlike the list sections, `set` both adds new keys and
/// overrides existing ones (a key-value map has no meaningful add/modify
/// distinction); `remove` still requires the key to exist in the base.
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct VariablesOverlay {
    #[serde(default)]
    pub set: HashMap<String, String>,
    /// Keep only these entries of the base, by the same identity as
    /// `remove:`. Every other base entry is removed, so entries the base
    /// adds later are not inherited. Can't be combined with `remove:`.
    #[serde(default, deserialize_with = "deserialize_keep")]
    pub keep: Option<Vec<String>>,
    #[serde(default)]
    pub remove: Vec<String>,
}

/// Contents of sdk.yml's `overlay:` key: the remove/modify diff applied to a
/// base target's resolved configuration. All sections are optional; an
/// entirely absent `overlay:` key is valid and is a no-op merge.
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct OverlayConfig {
    #[serde(default)]
    pub gits: Option<GitsOverlay>,
    #[serde(default)]
    pub toolchains: Option<ToolchainsOverlay>,
    #[serde(default)]
    pub install: Option<InstallOverlay>,
    #[serde(default)]
    pub copy_files: Option<CopyFilesOverlay>,
    #[serde(default)]
    pub variables: Option<VariablesOverlay>,
    /// Packages of the base levels' `os-dependencies.yml` files to drop.
    #[serde(default)]
    pub os_dependencies: Option<DependenciesOverlay>,
    /// Packages of the base levels' `python-dependencies.yml` files to drop.
    #[serde(default)]
    pub python_dependencies: Option<DependenciesOverlay>,
}

/// Reads a `keep:` list. A `keep:` with nothing after it is YAML's null,
/// which would otherwise count as no `keep:` at all and silently keep the
/// whole base, so it is an error. An empty list, `keep: []`, keeps nothing.
pub(crate) fn deserialize_keep<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match Option::<Vec<String>>::deserialize(deserializer)? {
        Some(names) => Ok(Some(names)),
        None => Err(serde::de::Error::custom(
            "keep: needs a list of names; write 'keep: []' to keep nothing",
        )),
    }
}

/// The base entries a section's overlay removes: its `remove:` list, or
/// with `keep:`, every base entry that is not kept. A kept name the base
/// doesn't have is an error, so a `keep:` list can't silently go stale.
pub(crate) fn names_to_remove(
    kind: &str,
    base_names: &[String],
    keep: &Option<Vec<String>>,
    remove: &[String],
) -> Result<Vec<String>, String> {
    let Some(keep) = keep else {
        return Ok(remove.to_vec());
    };
    if !remove.is_empty() {
        return Err(format!(
            "overlay: {}: use either keep: or remove:, not both",
            kind
        ));
    }
    if let Some(missing) = keep.iter().find(|k| !base_names.contains(k)) {
        return Err(format!(
            "overlay: cannot keep {} '{}': not found in base",
            kind, missing
        ));
    }
    Ok(base_names
        .iter()
        .filter(|name| !keep.contains(name))
        .cloned()
        .collect())
}

fn install_names(install: &[InstallConfig]) -> Vec<String> {
    install.iter().map(|i| i.name.clone()).collect()
}

/// Find the index of the item whose `key_of` value matches `key`.
fn position_by<T>(items: &[T], key: &str, key_of: impl Fn(&T) -> String) -> Option<usize> {
    items.iter().position(|item| key_of(item) == key)
}

/// Concatenate `base` with `own` (the derived target's own new sdk.yml
/// entries), erroring if any `own` entry's identity collides with one
/// already present -- silently shadowing a base entry is never allowed;
/// use the `overlay:` key's `modify:` to change an existing entry instead.
fn combine_with_own<T>(
    base: Vec<T>,
    own: Vec<T>,
    key_of: impl Fn(&T) -> String,
    kind: &str,
) -> Result<Vec<T>, String> {
    let mut result = base;
    for item in own {
        let key = key_of(&item);
        if result.iter().any(|existing| key_of(existing) == key) {
            return Err(format!(
                "sdk.yml: cannot add {} '{}': already exists in the inherited base \
                 content; rename this one, or use the overlay: key's modify: to \
                 change the base's instead",
                kind, key
            ));
        }
        result.push(item);
    }
    Ok(result)
}

fn apply_git_patch(target: &mut GitConfig, patch: &GitPatch) {
    if let Some(v) = &patch.url {
        target.url = v.clone();
    }
    if let Some(v) = &patch.commit {
        target.commit = v.clone();
    }
    if patch.build_depends_on.is_some() {
        target.build_depends_on = patch.build_depends_on.clone();
    }
    if patch.git_depends_on.is_some() {
        target.git_depends_on = patch.git_depends_on.clone();
    }
    if patch.build.is_some() {
        target.build = patch.build.clone();
    }
    if patch.documentation_dir.is_some() {
        target.documentation_dir = patch.documentation_dir.clone();
    }
    if patch.python_deps.is_some() {
        target.python_deps = patch.python_deps.clone();
    }
    if patch.group.is_some() {
        target.group = patch.group.clone();
    }
    if patch.fragments.is_some() {
        target.fragments = patch.fragments;
    }
}

fn apply_toolchain_patch(target: &mut ToolchainConfig, patch: &ToolchainPatch) {
    if let Some(v) = &patch.url {
        target.url = v.clone();
    }
    if let Some(v) = &patch.destination {
        target.destination = v.clone();
    }
    if patch.strip_components.is_some() {
        target.strip_components = patch.strip_components;
    }
    if patch.os.is_some() {
        target.os = patch.os.clone();
    }
    if patch.arch.is_some() {
        target.arch = patch.arch.clone();
    }
    if patch.sha256.is_some() {
        target.sha256 = patch.sha256.clone();
    }
    if patch.mirror_destination.is_some() {
        target.mirror_destination = patch.mirror_destination.clone();
    }
    if patch.environment.is_some() {
        target.environment = patch.environment.clone();
    }
    if patch.post_install_commands.is_some() {
        target.post_install_commands = patch.post_install_commands.clone();
    }
    if patch.headers.is_some() {
        target.headers = patch.headers.clone();
    }
    if patch.basic_auth.is_some() {
        target.basic_auth = patch.basic_auth.clone();
    }
}

fn apply_install_patch(target: &mut InstallConfig, patch: &InstallPatch) {
    if patch.depends_on.is_some() {
        target.depends_on = patch.depends_on.clone();
    }
    if patch.sentinel.is_some() {
        target.sentinel = patch.sentinel;
    }
    if patch.commands.is_some() {
        target.commands = patch.commands.clone();
    }
    if patch.os.is_some() {
        target.os = patch.os.clone();
    }
}

fn apply_copy_file_patch(target: &mut CopyFileConfig, patch: &CopyFilePatch) {
    if let Some(v) = &patch.source {
        target.source = v.clone();
    }
    if patch.cache.is_some() {
        target.cache = patch.cache;
    }
    if patch.sha256.is_some() {
        target.sha256 = patch.sha256.clone();
    }
    if patch.post_data.is_some() {
        target.post_data = patch.post_data.clone();
    }
    if patch.symlink.is_some() {
        target.symlink = patch.symlink;
    }
    if patch.headers.is_some() {
        target.headers = patch.headers.clone();
    }
    if patch.basic_auth.is_some() {
        target.basic_auth = patch.basic_auth.clone();
    }
    if patch.os.is_some() {
        target.os = patch.os.clone();
    }
}

/// Merge the `gits:` section. Order: overlay's `remove:` is applied to the
/// base list first, then this target's own new gits (from its sdk.yml) are
/// concatenated in (collision-checked against what's left of the base),
/// then overlay's `modify:` is applied to the fully combined result -- so
/// `modify:` can target either an inherited base entry or one of this
/// target's own new entries.
pub fn merge_gits(
    base: Vec<GitConfig>,
    own: Vec<GitConfig>,
    overlay: Option<&GitsOverlay>,
) -> Result<Vec<GitConfig>, String> {
    let mut base = base;
    if let Some(overlay) = overlay {
        let base_names: Vec<String> = base.iter().map(|g| g.name.clone()).collect();
        let remove = names_to_remove("git", &base_names, &overlay.keep, &overlay.remove)?;
        for name in &remove {
            match position_by(&base, name, |g| g.name.clone()) {
                Some(idx) => {
                    base.remove(idx);
                }
                None => {
                    return Err(format!(
                        "overlay: cannot remove git '{}': not found in base",
                        name
                    ))
                }
            }
        }
    }

    let mut result = combine_with_own(base, own, |g| g.name.clone(), "git")?;

    if let Some(overlay) = overlay {
        for patch in &overlay.modify {
            match position_by(&result, &patch.name, |g| g.name.clone()) {
                Some(idx) => apply_git_patch(&mut result[idx], patch),
                None => {
                    return Err(format!(
                        "overlay: cannot modify git '{}': not found (it may have \
                         been removed by this overlay, or never existed)",
                        patch.name
                    ))
                }
            }
        }
    }

    Ok(result)
}

/// Merge the `toolchains:` section. Same remove -> combine -> modify order
/// as `merge_gits`, keyed by the toolchain's effective name
/// (`ToolchainConfig::get_name()`).
pub fn merge_toolchains(
    base: Option<Vec<ToolchainConfig>>,
    own: Option<Vec<ToolchainConfig>>,
    overlay: Option<&ToolchainsOverlay>,
) -> Result<Option<Vec<ToolchainConfig>>, String> {
    let mut base = base.unwrap_or_default();
    if let Some(overlay) = overlay {
        let base_names: Vec<String> = base.iter().map(|t| t.get_name()).collect();
        let remove = names_to_remove("toolchain", &base_names, &overlay.keep, &overlay.remove)?;
        for name in &remove {
            match position_by(&base, name, |t| t.get_name()) {
                Some(idx) => {
                    base.remove(idx);
                }
                None => {
                    return Err(format!(
                        "overlay: cannot remove toolchain '{}': not found in base",
                        name
                    ))
                }
            }
        }
    }

    let mut result =
        combine_with_own(base, own.unwrap_or_default(), |t| t.get_name(), "toolchain")?;

    if let Some(overlay) = overlay {
        for patch in &overlay.modify {
            match position_by(&result, &patch.name, |t| t.get_name()) {
                Some(idx) => apply_toolchain_patch(&mut result[idx], patch),
                None => {
                    return Err(format!(
                        "overlay: cannot modify toolchain '{}': not found (it may \
                         have been removed by this overlay, or never existed)",
                        patch.name
                    ))
                }
            }
        }
    }

    Ok(if result.is_empty() {
        None
    } else {
        Some(result)
    })
}

/// Merge the `install:` section. Same remove -> combine -> modify order as
/// `merge_gits`, keyed by `name`.
pub fn merge_install(
    base: Option<Vec<InstallConfig>>,
    own: Option<Vec<InstallConfig>>,
    overlay: Option<&InstallOverlay>,
) -> Result<Option<Vec<InstallConfig>>, String> {
    let mut base = base.unwrap_or_default();
    if let Some(overlay) = overlay {
        let remove = names_to_remove(
            "install target",
            &install_names(&base),
            &overlay.keep,
            &overlay.remove,
        )?;
        for name in &remove {
            match position_by(&base, name, |i| i.name.clone()) {
                Some(idx) => {
                    base.remove(idx);
                }
                None => {
                    return Err(format!(
                        "overlay: cannot remove install target '{}': not found in base",
                        name
                    ))
                }
            }
        }
    }

    let mut result = combine_with_own(
        base,
        own.unwrap_or_default(),
        |i| i.name.clone(),
        "install target",
    )?;

    if let Some(overlay) = overlay {
        for patch in &overlay.modify {
            match position_by(&result, &patch.name, |i| i.name.clone()) {
                Some(idx) => apply_install_patch(&mut result[idx], patch),
                None => {
                    return Err(format!(
                        "overlay: cannot modify install target '{}': not found (it \
                         may have been removed by this overlay, or never existed)",
                        patch.name
                    ))
                }
            }
        }
    }

    Ok(if result.is_empty() {
        None
    } else {
        Some(result)
    })
}

/// Merge the `copy_files:` section. Same remove -> combine -> modify order
/// as `merge_gits`, keyed by `dest`.
pub fn merge_copy_files(
    base: Option<Vec<CopyFileConfig>>,
    own: Option<Vec<CopyFileConfig>>,
    overlay: Option<&CopyFilesOverlay>,
) -> Result<Option<Vec<CopyFileConfig>>, String> {
    let mut base = base.unwrap_or_default();
    if let Some(overlay) = overlay {
        let base_dests: Vec<String> = base.iter().map(|c| c.dest.clone()).collect();
        let remove = names_to_remove(
            "copy_files entry",
            &base_dests,
            &overlay.keep,
            &overlay.remove,
        )?;
        for dest in &remove {
            match position_by(&base, dest, |c| c.dest.clone()) {
                Some(idx) => {
                    base.remove(idx);
                }
                None => {
                    return Err(format!(
                        "overlay: cannot remove copy_files entry '{}': not found in base",
                        dest
                    ))
                }
            }
        }
    }

    let mut result = combine_with_own(
        base,
        own.unwrap_or_default(),
        |c| c.dest.clone(),
        "copy_files entry",
    )?;

    if let Some(overlay) = overlay {
        for patch in &overlay.modify {
            match position_by(&result, &patch.dest, |c| c.dest.clone()) {
                Some(idx) => apply_copy_file_patch(&mut result[idx], patch),
                None => {
                    return Err(format!(
                        "overlay: cannot modify copy_files entry '{}': not found (it \
                         may have been removed by this overlay, or never existed)",
                        patch.dest
                    ))
                }
            }
        }
    }

    Ok(if result.is_empty() {
        None
    } else {
        Some(result)
    })
}

/// Merge the `variables:` section: `own` (the derived target's own sdk.yml
/// `variables:`) upserts keys on top of `base`, then the `overlay:` key's
/// `set` upserts keys and `remove` deletes an existing key (erroring if it
/// doesn't exist).
pub fn merge_variables(
    base: Option<HashMap<String, String>>,
    own: Option<HashMap<String, String>>,
    overlay: Option<&VariablesOverlay>,
) -> Result<Option<HashMap<String, String>>, String> {
    let mut result = base.unwrap_or_default();
    // keep: applies to the base's variables only, before this target's own
    // are added.
    if let Some(overlay) = overlay {
        if overlay.keep.is_some() {
            let mut base_names: Vec<String> = result.keys().cloned().collect();
            base_names.sort();
            let remove = names_to_remove("variable", &base_names, &overlay.keep, &overlay.remove)?;
            for key in &remove {
                result.remove(key);
            }
        }
    }
    for (k, v) in own.unwrap_or_default() {
        result.insert(k, v);
    }
    if let Some(overlay) = overlay {
        for key in &overlay.remove {
            if result.remove(key).is_none() {
                return Err(format!(
                    "overlay: cannot remove variable '{}': not found in base",
                    key
                ));
            }
        }
        for (k, v) in &overlay.set {
            result.insert(k.clone(), v.clone());
        }
    }
    Ok(if result.is_empty() {
        None
    } else {
        Some(result)
    })
}

/// Merge the `makefile_include:` section across an `extends:` chain.
///
/// Like the phase targets, a derived value replaces the base's as a whole
/// once it uses `${{ INHERIT }}` as an item of `files:` and/or `exclude:`
/// (the marker stands for the base's items at that position).
///
/// Transitional: without the marker, the base's entries are still merged in
/// first (exact duplicates skipped), as releases up to now always did, and a
/// warning asks the author to write the marker. A later release will make
/// this a plain replacement, as for the phase targets.
fn merge_makefile_include(
    base: Option<MakefileInclude>,
    derived: Option<MakefileInclude>,
) -> Result<Option<MakefileInclude>, String> {
    let Some(derived) = derived else {
        return Ok(base);
    };
    let (base_files, base_exclude): (&[String], &[String]) = match &base {
        Some(b) => (b.files(), b.exclude()),
        None => (&[], &[]),
    };
    let explicit = derived
        .files()
        .iter()
        .chain(derived.exclude())
        .any(|i| mentions_inherit(i));

    let (files, exclude) = if explicit {
        (
            expand_inherit(derived.files(), base_files, "makefile_include: files", true)?,
            expand_inherit(
                derived.exclude(),
                base_exclude,
                "makefile_include: exclude",
                true,
            )?,
        )
    } else {
        if !base_files.is_empty() || !base_exclude.is_empty() {
            crate::messages::info(&format!(
                "Warning: makefile_include: the entries of the base target are only \
                 merged in implicitly for now; add '{}' to files:/exclude: to keep \
                 them, as a later release will replace them instead",
                INHERIT_MARKER
            ));
        }
        let mut files = base_files.to_vec();
        for f in derived.files() {
            if !files.contains(f) {
                files.push(f.clone());
            }
        }
        let mut exclude = base_exclude.to_vec();
        for e in derived.exclude() {
            if !exclude.contains(e) {
                exclude.push(e.clone());
            }
        }
        (files, exclude)
    };

    Ok(Some(MakefileInclude::Structured(MakefileIncludeConfig {
        files,
        exclude,
    })))
}

/// The marker a derived target writes, as a whole list item in a phase
/// target's `commands:` or `depends_on:`, to include the value inherited
/// from the base at that position.
pub const INHERIT_MARKER: &str = "${{ INHERIT }}";

fn inherit_regex() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\$\{\{\s*INHERIT\s*\}\}").expect("valid regex"))
}

/// True if `item` is exactly the inherit marker (surrounding whitespace and
/// the spacing inside the braces don't matter).
fn is_inherit_marker(item: &str) -> bool {
    let item = item.trim();
    inherit_regex()
        .find(item)
        .is_some_and(|m| m.start() == 0 && m.end() == item.len())
}

/// True if `item` mentions the inherit marker anywhere.
fn mentions_inherit(item: &str) -> bool {
    inherit_regex().is_match(item)
}

/// Replace every inherit marker in `own` with the `inherited` items. A
/// marker embedded in a longer string is an error, since it expands to
/// several items. With `dedup`, an inherited item already present is not
/// added again.
fn expand_inherit(
    own: &[String],
    inherited: &[String],
    what: &str,
    dedup: bool,
) -> Result<Vec<String>, String> {
    let mut result: Vec<String> = Vec::new();
    for item in own {
        if is_inherit_marker(item) {
            for inh in inherited {
                if !dedup || !result.contains(inh) {
                    result.push(inh.clone());
                }
            }
        } else if mentions_inherit(item) {
            return Err(format!(
                "{}: '{}' must be a list item of its own, not part of '{}'",
                what, INHERIT_MARKER, item
            ));
        } else if !dedup || !result.contains(item) {
            result.push(item.clone());
        }
    }
    Ok(result)
}

/// The gits that provide build fragments (see
/// [`crate::config::build_fragment_gits`]) and are really in `gits`.
fn fragment_gits_present(gits: &[GitConfig], build_folder: &Option<Vec<String>>) -> Vec<String> {
    crate::config::build_fragment_gits(gits, build_folder)
        .into_iter()
        .filter(|name| gits.iter().any(|g| &g.name == name))
        .collect()
}

/// A warning for a derived target that left no git providing build
/// fragments in the merged result although the base had one, for example
/// because `keep:` or `remove:` dropped it. The workspace then has no
/// `<git>-<phase>` targets, and nothing else says why.
pub fn dropped_fragment_git_warning(
    base_fragment_gits: &[String],
    merged_gits: &[GitConfig],
    merged_build_folder: &Option<Vec<String>>,
) -> Option<String> {
    if base_fragment_gits.is_empty()
        || !fragment_gits_present(merged_gits, merged_build_folder).is_empty()
    {
        return None;
    }
    Some(format!(
        "the base's build fragments come from the git '{}', which the merged \
         gits: no longer has (dropped with keep: or remove:?), so no <git>-<phase> \
         targets are discovered; keep it or mark a git of your own 'fragments: true'",
        base_fragment_gits.join("', '")
    ))
}

/// Merge one phase target (`envsetup`/`build`/`test`/`clean`/`flash`/`help`,
/// or a custom phase) across an `extends:` chain. A derived value replaces
/// the base's as a
/// whole, except that `${{ INHERIT }}` as a list item of its `commands:`
/// or `depends_on:` stands for the base's list at that position. A derived
/// target without the section inherits the base's unchanged. Using the
/// marker when the base has no such section expands to nothing.
fn merge_phase_target(
    name: &str,
    base: Option<SdkTarget>,
    derived: Option<SdkTarget>,
) -> Result<Option<SdkTarget>, String> {
    let Some(derived) = derived else {
        return Ok(base);
    };
    let base_commands = base.as_ref().map(|b| b.commands()).unwrap_or_default();
    let base_deps = base
        .as_ref()
        .and_then(|b| b.depends_on())
        .unwrap_or_default();

    let commands = expand_inherit(
        derived.commands(),
        base_commands,
        &format!("{}: commands", name),
        false,
    )?;
    let depends_on = expand_inherit(
        derived.depends_on().unwrap_or_default(),
        base_deps,
        &format!("{}: depends_on", name),
        true,
    )?;

    Ok(match (commands.is_empty(), depends_on.is_empty()) {
        (true, true) => None,
        (false, true) => Some(SdkTarget::Commands(commands)),
        _ => Some(SdkTarget::CommandsWithDeps {
            commands,
            depends_on: Some(depends_on),
        }),
    })
}

/// Merge `envsetup:` across an `extends:` chain.
///
/// With `${{ INHERIT }}` this is `merge_phase_target`. Transitional:
/// without the marker, the merge of releases up to now is kept, and a
/// warning asks the author to write the marker. The base's `depends_on`
/// come first, followed by the derived target's own (exact duplicates
/// skipped), and an `envsetup:` without commands keeps the base's commands.
/// A later release will make this a plain replacement, as for the other
/// phase targets.
fn merge_envsetup(
    base: Option<SdkTarget>,
    derived: Option<SdkTarget>,
) -> Result<Option<SdkTarget>, String> {
    let (Some(base), Some(derived)) = (base.clone(), derived.clone()) else {
        return merge_phase_target("envsetup", base, derived);
    };
    let explicit = derived
        .commands()
        .iter()
        .chain(derived.depends_on().unwrap_or_default())
        .any(|i| mentions_inherit(i));
    if explicit {
        return merge_phase_target("envsetup", Some(base), Some(derived));
    }

    let keeps_base_commands = derived.commands().is_empty() && !base.commands().is_empty();
    let base_deps = base.depends_on().unwrap_or_default();
    let keeps_base_deps = base_deps
        .iter()
        .any(|d| !derived.depends_on().unwrap_or_default().contains(d));
    if keeps_base_commands || keeps_base_deps {
        crate::messages::info(&format!(
            "Warning: envsetup: the base target's {} only merged in implicitly for now; \
             add '{}' to {} to keep them, as a later release will replace them instead",
            match (keeps_base_commands, keeps_base_deps) {
                (true, true) => "commands and depends_on are",
                (true, false) => "commands are",
                _ => "depends_on are",
            },
            INHERIT_MARKER,
            match (keeps_base_commands, keeps_base_deps) {
                (true, true) => "commands:/depends_on:",
                (true, false) => "commands:",
                _ => "depends_on:",
            },
        ));
    }

    let commands = if derived.commands().is_empty() {
        base.commands().to_vec()
    } else {
        derived.commands().to_vec()
    };
    let mut depends_on = base_deps.to_vec();
    for dep in derived.depends_on().unwrap_or_default() {
        if !depends_on.contains(dep) {
            depends_on.push(dep.clone());
        }
    }
    Ok(match (commands.is_empty(), depends_on.is_empty()) {
        (true, true) => None,
        (false, true) => Some(SdkTarget::Commands(commands)),
        _ => Some(SdkTarget::CommandsWithDeps {
            commands,
            depends_on: Some(depends_on),
        }),
    })
}

/// Top-level sections where `${{ INHERIT }}` has a meaning.
const INHERIT_SECTIONS: &[&str] = &[
    "envsetup",
    "build",
    "test",
    "clean",
    "flash",
    "help",
    "makefile_include",
];

/// Reject `${{ INHERIT }}` anywhere except in the phase targets (custom
/// phases too) and `makefile_include:`. Elsewhere nothing would resolve it,
/// and it would reach the Makefile as an empty `$(INHERIT)`.
fn reject_inherit_outside_phase_targets(config: &SdkConfig) -> Result<(), String> {
    let Ok(serde_json::Value::Object(top)) = serde_json::to_value(config) else {
        return Ok(());
    };
    for (key, value) in &top {
        if INHERIT_SECTIONS.contains(&key.as_str()) || config.custom_phases.contains_key(key) {
            continue;
        }
        if let Some(path) = find_inherit(value, key) {
            return Err(format!(
                "{}: '{}' can only be used in the phase targets (envsetup/build/test/\
                 clean/flash/help and custom phases) and makefile_include:",
                path, INHERIT_MARKER
            ));
        }
    }
    Ok(())
}

/// Path of the first string under `value` that mentions the inherit marker.
/// List items with a `name` or `dest` are shown by it, e.g. `gits[foo].build`.
fn find_inherit(value: &serde_json::Value, path: &str) -> Option<String> {
    match value {
        serde_json::Value::String(s) => mentions_inherit(s).then(|| path.to_string()),
        serde_json::Value::Array(items) => items.iter().enumerate().find_map(|(i, item)| {
            let id = item
                .get("name")
                .or_else(|| item.get("dest"))
                .and_then(|v| v.as_str())
                .map_or_else(|| i.to_string(), str::to_string);
            find_inherit(item, &format!("{}[{}]", path, id))
        }),
        serde_json::Value::Object(map) => map
            .iter()
            .find_map(|(k, v)| find_inherit(v, &format!("{}.{}", path, k))),
        _ => None,
    }
}

/// Reject `${{ INHERIT }}` in a manifest that has no base to inherit from,
/// and a manifest variable that would shadow the marker's name.
pub fn validate_inherit_usage(config: &SdkConfig) -> Result<(), String> {
    if config
        .variables
        .as_ref()
        .is_some_and(|v| v.contains_key("INHERIT"))
    {
        return Err(format!(
            "variables: 'INHERIT' is reserved for '{}' and can't be defined",
            INHERIT_MARKER
        ));
    }
    reject_inherit_outside_phase_targets(config)?;
    if config.extends.is_some() {
        return Ok(());
    }
    let sections = [
        ("envsetup", &config.envsetup),
        ("build", &config.build),
        ("test", &config.test),
        ("clean", &config.clean),
        ("flash", &config.flash),
        ("help", &config.help),
    ];
    if let Some(mi) = &config.makefile_include {
        if mi
            .files()
            .iter()
            .chain(mi.exclude())
            .any(|i| mentions_inherit(i))
        {
            return Err(format!(
                "makefile_include: '{}' can only be used in a target that declares extends:",
                INHERIT_MARKER
            ));
        }
    }
    let custom = config
        .custom_phases
        .iter()
        .map(|(n, t)| (n.as_str(), Some(t)));
    for (name, target) in sections
        .into_iter()
        .map(|(n, t)| (n, t.as_ref()))
        .chain(custom)
    {
        let Some(target) = target else { continue };
        let items = target
            .commands()
            .iter()
            .chain(target.depends_on().unwrap_or_default());
        if items.into_iter().any(|i| mentions_inherit(i)) {
            return Err(format!(
                "{}: '{}' can only be used in a target that declares extends:",
                name, INHERIT_MARKER
            ));
        }
    }
    Ok(())
}

/// Drop the base's references to install steps this overlay removes with
/// `install: remove:` (unless the derived target defines a replacement
/// under the same name). The references live in the phase targets'
/// `depends_on` and in the gits' `build_depends_on`; without this, a
/// derived target that inherits them gets a Makefile that fails with "No
/// rule to make target 'install-<name>'". Only inherited references are
/// stripped: a dangling reference in the derived target's own sdk.yml is
/// left alone, as it is the author's own mistake.
fn strip_removed_install_refs(base: &mut SdkConfig, derived: &SdkConfig, overlay: &OverlayConfig) {
    let Some(install_overlay) = overlay.install.as_ref() else {
        return;
    };
    let redefined: HashSet<&str> = derived
        .install
        .iter()
        .flatten()
        .map(|i| i.name.as_str())
        .collect();
    // An invalid keep:/remove: is reported by merge_install.
    let Ok(removed_names) = names_to_remove(
        "install target",
        &install_names(base.install.as_deref().unwrap_or_default()),
        &install_overlay.keep,
        &install_overlay.remove,
    ) else {
        return;
    };
    let removed: HashSet<String> = removed_names
        .iter()
        .filter(|name| !redefined.contains(name.as_str()))
        .map(|name| format!("install-{}", name))
        .collect();
    if removed.is_empty() {
        return;
    }

    let strip = |target: &mut SdkTarget| {
        if let SdkTarget::CommandsWithDeps {
            depends_on: Some(deps),
            ..
        } = target
        {
            deps.retain(|d| !removed.contains(d));
        }
    };
    for target in [
        &mut base.envsetup,
        &mut base.build,
        &mut base.test,
        &mut base.clean,
        &mut base.flash,
        &mut base.help,
    ]
    .into_iter()
    .flatten()
    {
        strip(target);
    }
    base.custom_phases.values_mut().for_each(strip);
    for git in &mut base.gits {
        if let Some(deps) = git.build_depends_on.as_mut() {
            deps.retain(|d| !removed.contains(d));
        }
    }
}

/// Merge a base target's resolved `SdkConfig` with a derived target's own
/// `SdkConfig` (the one declaring `extends:`) and that derived target's own
/// `overlay:` key, producing the effective, in-memory `SdkConfig` for this
/// level of the chain.
///
/// List sections (gits/toolchains/install/copy_files) in `derived` are the
/// derived target's own new entries, merged with `base`'s list by
/// concatenation (a name/dest collision with a base entry is a hard error;
/// use the `overlay:` key's `modify:` to change a base entry instead).
/// `build_folder:` in `derived` replaces the base's as a whole.
/// `makefile_include:` and the phase targets (envsetup/build/test/clean/
/// flash/help) in `derived` replace the value inherited from `base` as a
/// whole, unless they use `${{ INHERIT }}` to include the base's list (see
/// `merge_phase_target` and, for
/// `makefile_include:` and `envsetup:`, `merge_makefile_include` and
/// `merge_envsetup`, which still merge implicitly for now). The remaining
/// scalar sections (direnv/phases) override the inherited value when
/// present.
/// Inherited references to install steps that the overlay removes are
/// stripped first (see `strip_removed_install_refs`), so they never come
/// back through `${{ INHERIT }}`.
pub fn apply_overlay(
    mut base: SdkConfig,
    derived: SdkConfig,
    overlay: &OverlayConfig,
) -> Result<SdkConfig, String> {
    strip_removed_install_refs(&mut base, &derived, overlay);
    let base_fragment_gits = fragment_gits_present(&base.gits, &base.build_folder);
    let gits = merge_gits(base.gits, derived.gits, overlay.gits.as_ref())?;
    let toolchains = merge_toolchains(
        base.toolchains,
        derived.toolchains,
        overlay.toolchains.as_ref(),
    )?;
    let install = merge_install(base.install, derived.install, overlay.install.as_ref())?;
    let copy_files = merge_copy_files(
        base.copy_files,
        derived.copy_files,
        overlay.copy_files.as_ref(),
    )?;
    let variables = merge_variables(
        base.variables,
        derived.variables,
        overlay.variables.as_ref(),
    )?;

    // Custom phase targets merge per phase name like the standard ones: a
    // derived entry replaces the base's entry of the same name (or extends
    // it with `${{ INHERIT }}`), other base entries are inherited.
    let mut custom_phases = base.custom_phases;
    for (name, target) in derived.custom_phases {
        let inherited = custom_phases.remove(&name);
        if let Some(merged) = merge_phase_target(&name, inherited, Some(target))? {
            custom_phases.insert(name, merged);
        }
    }

    // A derived build_folder: replaces the base's as a whole. Layering
    // fragments across levels is what gits marked `fragments: true` are for.
    let build_folder = derived.build_folder.or(base.build_folder);
    if let Some(warning) = dropped_fragment_git_warning(&base_fragment_gits, &gits, &build_folder) {
        crate::messages::info(&format!("Warning: {}", warning));
    }

    Ok(SdkConfig {
        gits,
        toolchains,
        copy_files,
        install,
        makefile_include: merge_makefile_include(base.makefile_include, derived.makefile_include)?,
        build_folder,
        envsetup: merge_envsetup(base.envsetup, derived.envsetup)?,
        test: merge_phase_target("test", base.test, derived.test)?,
        clean: merge_phase_target("clean", base.clean, derived.clean)?,
        build: merge_phase_target("build", base.build, derived.build)?,
        flash: merge_phase_target("flash", base.flash, derived.flash)?,
        help: merge_phase_target("help", base.help, derived.help)?,
        variables,
        phases: derived.phases.or(base.phases),
        direnv: derived.direnv.or(base.direnv),
        custom_phases,
        ..Default::default()
    })
}

/// Validate that every `build_depends_on`/`git_depends_on` (gits) and
/// `depends_on`/`depends_on_gits` (install) reference resolves to an
/// existing entry in the final, fully-merged configuration. Collects every
/// dangling reference into a single error rather than failing on the first
/// one, so a manifest author can fix them all in one pass.
///
/// `build_depends_on` is emitted verbatim as a Makefile prerequisite (see
/// `makefile::add_makefile_target`), so besides other git names it may also
/// legitimately reference a phase target (`sdk-envsetup`, `sdk-build`, ...)
/// or an install target (`install-<name>`); both are accepted here.
/// `git_depends_on` (clone ordering) only makes sense against other gits, as
/// does `depends_on_gits` (install-step git linkage, used later to prune
/// install steps whose gits were filtered out by group/pattern selection).
pub fn validate_dependencies(config: &SdkConfig) -> Result<(), String> {
    let git_names: std::collections::HashSet<&str> =
        config.gits.iter().map(|g| g.name.as_str()).collect();
    let install_names: std::collections::HashSet<String> = config
        .install
        .as_ref()
        .map(|installs| installs.iter().map(|i| i.name.clone()).collect())
        .unwrap_or_default();

    let mut valid_build_targets: std::collections::HashSet<String> =
        git_names.iter().map(|n| n.to_string()).collect();
    valid_build_targets.extend(config.phases().iter().map(|p| format!("sdk-{}", p)));
    valid_build_targets.extend(install_names.iter().map(|n| format!("install-{}", n)));

    let mut errors = Vec::new();

    for git in &config.gits {
        if let Some(deps) = &git.build_depends_on {
            for dep in deps {
                if !valid_build_targets.contains(dep.as_str()) {
                    errors.push(format!(
                        "git '{}': build_depends_on references unknown target '{}' \
                         (not a git, phase, or install target)",
                        git.name, dep
                    ));
                }
            }
        }
        if let Some(deps) = &git.git_depends_on {
            for dep in deps {
                if !git_names.contains(dep.as_str()) {
                    errors.push(format!(
                        "git '{}': git_depends_on references unknown git '{}'",
                        git.name, dep
                    ));
                }
            }
        }
    }

    if let Some(installs) = &config.install {
        for install in installs {
            if let Some(deps) = &install.depends_on {
                for dep in deps {
                    if !install_names.contains(dep.as_str()) {
                        errors.push(format!(
                            "install '{}': depends_on references unknown install target '{}'",
                            install.name, dep
                        ));
                    }
                }
            }
            if let Some(deps) = &install.depends_on_gits {
                for dep in deps {
                    if !git_names.contains(dep.as_str()) {
                        errors.push(format!(
                            "install '{}': depends_on_gits references unknown git '{}'",
                            install.name, dep
                        ));
                    }
                }
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Dependency validation failed after resolving extends/overlay:\n  - {}",
            errors.join("\n  - ")
        ))
    }
}

/// Names of the entries "owned" by a target's `overlay:` key -- i.e. added
/// or modified by this target, as opposed to inherited unmodified from the
/// base target.
/// Used by commands that must scope their effect (or their writes back to
/// disk) to only what a derived target's own manifest actually controls:
/// `cim release` (tagging/freezing commits) and `cim utils hash-toolchains`/
/// `hash-copy-files` (writing computed hashes back into a manifest file).
#[derive(Debug, Clone, Default)]
pub struct OwnedEntries {
    pub gits: std::collections::HashSet<String>,
    pub toolchains: std::collections::HashSet<String>,
    pub install: std::collections::HashSet<String>,
    pub copy_files: std::collections::HashSet<String>,
}

/// Compute the set of entry identities (`name`, or `dest` for copy_files)
/// owned by a derived target: its own new sdk.yml entries, plus anything
/// its `overlay:` key modifies (there's no `add:` in `overlay:` -- new
/// entries always live directly in sdk.yml).
pub fn compute_owned_entries(derived: &SdkConfig, overlay: &OverlayConfig) -> OwnedEntries {
    let mut owned = OwnedEntries::default();

    owned
        .gits
        .extend(derived.gits.iter().map(|g| g.name.clone()));
    if let Some(gits) = &overlay.gits {
        owned
            .gits
            .extend(gits.modify.iter().map(|p| p.name.clone()));
    }

    if let Some(toolchains) = &derived.toolchains {
        owned
            .toolchains
            .extend(toolchains.iter().map(|t| t.get_name()));
    }
    if let Some(toolchains) = &overlay.toolchains {
        owned
            .toolchains
            .extend(toolchains.modify.iter().map(|p| p.name.clone()));
    }

    if let Some(install) = &derived.install {
        owned.install.extend(install.iter().map(|i| i.name.clone()));
    }
    if let Some(install) = &overlay.install {
        owned
            .install
            .extend(install.modify.iter().map(|p| p.name.clone()));
    }

    if let Some(copy_files) = &derived.copy_files {
        owned
            .copy_files
            .extend(copy_files.iter().map(|c| c.dest.clone()));
    }
    if let Some(copy_files) = &overlay.copy_files {
        owned
            .copy_files
            .extend(copy_files.modify.iter().map(|p| p.dest.clone()));
    }

    owned
}
