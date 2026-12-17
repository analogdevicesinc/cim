// Copyright (c) 2026 Analog Devices, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Resolve a target's `extends:` chain and write it out as a standalone
//! target, for `cim release --flatten`.

use crate::init_cmd::{
    resolve_extends_chain_from_source, resolve_target_from_sources, TargetFilePair,
};
use dsdk_cli::config::{self, CopyFileConfig};
use dsdk_cli::dependency_overlay::{apply_dependency_overlays, DependencyLevel, PackageKind};
use dsdk_cli::manifest_index::{
    discover_targets, validate_target_name, ManifestSelection, PROJECT_CONFIG_FILE,
};
use dsdk_cli::workspace::{
    copy_dir_recursive, get_all_sources_from_config, is_url, OS_DEPS_FILE, PYTHON_DEPS_FILE,
    SDK_CONFIG_FILE,
};
use dsdk_cli::{flatten, messages, overlay};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The manifest sources to search: `source` if given, otherwise the ones
/// in the user config (or the default location).
pub(crate) fn manifest_sources(source: Option<&str>) -> Vec<String> {
    match source {
        Some(src) => vec![src.to_string()],
        None => {
            let user_config = config::UserConfig::load().ok().flatten();
            get_all_sources_from_config(user_config.as_ref())
        }
    }
}

/// Where to find a target and its `extends:` chain.
pub(crate) struct ChainSource<'a> {
    pub(crate) target: &'a str,
    pub(crate) sources: Vec<String>,
    pub(crate) manifest_path: Option<&'a Path>,
    pub(crate) version: Option<&'a str>,
}

/// A target's chain, resolved from its manifest source.
pub(crate) struct ResolvedChain {
    /// The merged configuration. Ancestors' local `copy_files` sources are
    /// absolute paths into their own directories.
    pub(crate) merged: config::SdkConfig,
    files: Vec<TargetFilePair>,
    /// Every level's directory, primary first.
    level_dirs: Vec<PathBuf>,
}

impl ResolvedChain {
    /// The primary target's own `sdk.yml` in the manifest source.
    pub(crate) fn primary_config_path(&self) -> Option<&Path> {
        self.files
            .iter()
            .find(|pair| pair.dest_name == SDK_CONFIG_FILE)
            .map(|pair| pair.source_path.as_path())
    }

    /// The parsed `os-dependencies.yml` or `python-dependencies.yml` of
    /// each level that has one, base first, after the packages that the
    /// overlays above a level drop from it (see
    /// [`crate::dependency_overlay`]).
    pub(crate) fn dependency_files(&self, file_name: &str) -> Result<Vec<noyalib::Value>, String> {
        let kind = if file_name == OS_DEPS_FILE {
            PackageKind::Os
        } else {
            PackageKind::Python
        };
        let mut levels = Vec::new();
        for sdk in self.files.iter().rev() {
            let Some(prefix) = sdk.dest_name.strip_suffix(SDK_CONFIG_FILE) else {
                continue;
            };
            if !names_file(&sdk.dest_name, SDK_CONFIG_FILE) {
                continue;
            }
            let overlay = config::load_config(&sdk.source_path)
                .map_err(|e| format!("Failed to load {}: {}", sdk.source_path.display(), e))?
                .overlay
                .and_then(|o| match kind {
                    PackageKind::Os => o.os_dependencies,
                    PackageKind::Python => o.python_dependencies,
                });
            let wanted = format!("{}{}", prefix, file_name);
            let file = match self.files.iter().find(|p| p.dest_name == wanted) {
                Some(pair) => {
                    let text = std::fs::read_to_string(&pair.source_path).map_err(|e| {
                        format!("Failed to read {}: {}", pair.source_path.display(), e)
                    })?;
                    Some(noyalib::from_str(&text).map_err(|e| {
                        format!("Failed to parse {}: {}", pair.source_path.display(), e)
                    })?)
                }
                None => None,
            };
            levels.push(DependencyLevel { file, overlay });
        }
        apply_dependency_overlays(&mut levels, kind)?;
        Ok(levels.into_iter().filter_map(|l| l.file).collect())
    }

    /// The names a level declares, as its own entries or in its
    /// `overlay:` `remove:` lists, that are not in the merged result: what
    /// an overlay dropped with `remove:` or `keep:`. They are what a derived
    /// target did not want, so they are worth looking for in a flattened
    /// target that is to be shared.
    pub(crate) fn removed_names(&self) -> Result<Vec<String>, String> {
        let merged = entry_names(&self.merged);
        let mut names: Vec<String> = Vec::new();
        for pair in &self.files {
            if !names_file(&pair.dest_name, SDK_CONFIG_FILE) {
                continue;
            }
            let level = config::load_config(&pair.source_path)
                .map_err(|e| format!("Failed to load {}: {}", pair.source_path.display(), e))?;
            let mut declared = entry_names(&level);
            if let Some(overlay) = &level.overlay {
                let removed = [
                    overlay.gits.as_ref().map(|o| &o.remove),
                    overlay.toolchains.as_ref().map(|o| &o.remove),
                    overlay.install.as_ref().map(|o| &o.remove),
                    overlay.copy_files.as_ref().map(|o| &o.remove),
                    overlay.variables.as_ref().map(|o| &o.remove),
                    overlay.os_dependencies.as_ref().map(|o| &o.remove),
                    overlay.python_dependencies.as_ref().map(|o| &o.remove),
                ];
                declared.extend(removed.into_iter().flatten().flatten().cloned());
            }
            for name in declared {
                if !merged.contains(&name) && !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        Ok(names)
    }
}

/// The identities of a config's entries: git, toolchain, install step and
/// variable names, and copy_files dests.
fn entry_names(config: &config::SdkConfig) -> Vec<String> {
    let mut names: Vec<String> = config.gits.iter().map(|g| g.name.clone()).collect();
    names.extend(config.toolchains.iter().flatten().map(|t| t.get_name()));
    names.extend(config.install.iter().flatten().map(|i| i.name.clone()));
    names.extend(config.copy_files.iter().flatten().map(|c| c.dest.clone()));
    let mut vars: Vec<String> = config
        .variables
        .iter()
        .flatten()
        .map(|(k, _)| k.clone())
        .collect();
    vars.sort();
    names.extend(vars);
    names
}

pub(crate) fn resolve_chain(source: &ChainSource<'_>) -> Result<ResolvedChain, String> {
    let resolved = resolve_target_from_sources(
        source.target,
        source.version,
        &source.sources,
        ManifestSelection::from_override(source.manifest_path),
        None,
    )?;
    let resolution =
        resolve_extends_chain_from_source(&resolved.config_path, source.target, &source.sources)?;
    overlay::validate_dependencies(&resolution.merged)?;

    // `files_to_copy` lists the primary first.
    let level_dirs: Vec<PathBuf> = resolution
        .files_to_copy
        .iter()
        .filter(|pair| names_file(&pair.dest_name, SDK_CONFIG_FILE))
        .filter_map(|pair| pair.source_path.parent())
        .map(|dir| std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf()))
        .collect();
    if level_dirs.is_empty() {
        return Err("could not determine the target's directory".to_string());
    }
    Ok(ResolvedChain {
        merged: resolution.merged,
        files: resolution.files_to_copy,
        level_dirs,
    })
}

/// Write `merged` (the chain's merged config, possibly adjusted by the
/// caller) as a standalone target into the existing directory `output`.
/// `target` is the name the output exposes through its root `.cim.yml`.
///
/// `fragments` are workspace files to ship as they are, each with a
/// `copy_files:` entry of its own, unless the merged config already has one
/// for the same `dest`.
pub(crate) fn write_flattened(
    chain: &ResolvedChain,
    mut merged: config::SdkConfig,
    target: &str,
    output: &Path,
    fragments: Option<&WorkspaceFiles<'_>>,
) -> Result<(), String> {
    validate_target_name(target).map_err(|e| e.to_string())?;
    if let Some(copy_files) = merged.copy_files.as_mut() {
        copy_local_sources(copy_files, &chain.level_dirs[0], &chain.level_dirs, output)?;
    }
    if let Some(files) = fragments {
        ship_workspace_files(&mut merged, files, output)?;
    }

    let content =
        flatten::format_sdk_yaml(&flatten::flatten_sdk_config(&merged)?, dividers_wanted());
    // The header names neither the source target nor its bases, since the
    // output may be shared where those names may not.
    let header = "# Generated by 'cim release --flatten'.\n\n";
    write_file(
        &output.join(SDK_CONFIG_FILE),
        &format!("{}{}", header, content),
    )?;

    // A root .cim.yml makes the output usable as a manifest source as it
    // is: 'cim init -t <target> -s <dir>' finds the root sdk.yml through
    // it, without --manifest-path. The name is the point of this file;
    // the bases are still never named.
    write_file(
        &output.join(PROJECT_CONFIG_FILE),
        &format!("{}targets:\n  {}: {}\n", header, target, SDK_CONFIG_FILE),
    )?;

    for file_name in [OS_DEPS_FILE, PYTHON_DEPS_FILE] {
        // Merge base first.
        let levels = chain.dependency_files(file_name)?;
        if let Some(mut merged_deps) = flatten::merge_dependency_levels(levels) {
            if file_name == OS_DEPS_FILE {
                merged_deps = flatten::tidy_os_dependencies(merged_deps);
            }
            let text = noyalib::to_string(&merged_deps)
                .map_err(|e| format!("Failed to serialize {}: {}", file_name, e))?;
            write_file(
                &output.join(file_name),
                &flatten::format_dependencies_yaml(&text),
            )?;
        }
    }

    // The output must be usable as it is.
    let out_sdk = output.join(SDK_CONFIG_FILE);
    config::load_config(&out_sdk).map_err(|e| format!("Flattened manifest is invalid: {}", e))?;
    let discovered = discover_targets(output)
        .map_err(|e| format!("Flattened {} does not resolve: {}", PROJECT_CONFIG_FILE, e))?;
    if !discovered.iter().any(|t| t.name == target) {
        return Err(format!(
            "Flattened {} does not list target '{}'",
            PROJECT_CONFIG_FILE, target
        ));
    }
    let out_os = output.join(OS_DEPS_FILE);
    if out_os.exists() {
        config::load_os_dependencies(&out_os)
            .map_err(|e| format!("Flattened {} is invalid: {}", OS_DEPS_FILE, e))?;
    }
    let out_py = output.join(PYTHON_DEPS_FILE);
    if out_py.exists() {
        config::load_python_dependencies(&out_py)
            .map_err(|e| format!("Flattened {} is invalid: {}", PYTHON_DEPS_FILE, e))?;
    }
    Ok(())
}

/// Files of a workspace to put in a flattened target.
pub(crate) struct WorkspaceFiles<'a> {
    pub workspace: &'a Path,
    /// Workspace-relative paths.
    pub files: &'a [PathBuf],
}

/// Copy `files` into `output` at the same relative paths and make sure
/// `merged` has a `copy_files:` entry that puts each one back.
fn ship_workspace_files(
    merged: &mut config::SdkConfig,
    files: &WorkspaceFiles<'_>,
    output: &Path,
) -> Result<(), String> {
    for rel in files.files {
        let dest = rel.to_string_lossy().into_owned();
        let known = merged
            .copy_files
            .iter()
            .flatten()
            .any(|c| c.dest.trim_start_matches("./") == dest);
        if known {
            continue;
        }
        let from = files.workspace.join(rel);
        let to = output.join(rel);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Cannot create {}: {}", parent.display(), e))?;
        }
        std::fs::copy(&from, &to)
            .map_err(|e| format!("Failed to copy {}: {}", from.display(), e))?;
        merged
            .copy_files
            .get_or_insert_with(Vec::new)
            .push(config::CopyFileConfig {
                source: dest.clone(),
                dest,
                cache: None,
                sha256: None,
                post_data: None,
                symlink: None,
                headers: None,
                basic_auth: None,
                os: None,
            });
    }
    Ok(())
}

/// Section dividers, unless the user config turns them off (as for the
/// generated Makefile).
fn dividers_wanted() -> bool {
    let no_dividers = matches!(config::UserConfig::load(), Ok(Some(user)) if user.build.no_dividers == Some(true));
    !no_dividers
}

/// Print where removed names still show up in `dir`, per file. Files that
/// can break the release come first. Generic names give false hits, so this
/// is a list to review, not an error.
pub(crate) fn report_removed_names(dir: &Path, names: &[String]) {
    // File -> the names it mentions, in the order of `names`, with the
    // number of hits of each.
    let mut per_file: BTreeMap<String, Vec<(String, usize)>> = BTreeMap::new();
    let mut found = 0;
    let mut hits_total = 0;
    for name in names {
        let hits = find_where(dir, &|text| mentions_name(text, name));
        if hits.is_empty() {
            continue;
        }
        found += 1;
        hits_total += hits.len();
        // A hit is `path` or `path:line: text`; count them per path.
        let mut counts: Vec<(String, usize)> = Vec::new();
        for hit in &hits {
            let file = hit.split(':').next().unwrap_or(hit);
            match counts.iter_mut().find(|(f, _)| f == file) {
                Some((_, count)) => *count += 1,
                None => counts.push((file.to_string(), 1)),
            }
        }
        for (file, count) in counts {
            per_file
                .entry(file)
                .or_default()
                .push((name.clone(), count));
        }
    }
    if found == 0 {
        return;
    }
    messages::info(&format!(
        "Warning: {} removed name(s) still in the output ({} hit(s) in {} file(s)):",
        found,
        hits_total,
        per_file.len()
    ));
    for line in removed_report_lines(&per_file, found) {
        messages::status(&line);
    }
}

/// How much a file with a removed name in it matters.
fn file_tier(path: &str) -> usize {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    match ext {
        // They are read by cim or make: a dangling reference breaks the
        // release.
        "yml" | "yaml" | "mk" => 0,
        // Prose, and third party changes that mention a repository.
        "md" | "rst" | "txt" | "patch" | "diff" => 2,
        _ => 1,
    }
}

const TIER_HEADINGS: [&str; 3] = [
    "Manifests and build files (can break the release):",
    "Scripts and other files:",
    "Docs and patches (usually prose):",
];

/// The report lines for `per_file`, one block per tier of files. A file
/// that mentions most of the `total` names found (a document that names
/// every repository) is shown as a count, not as a list.
fn removed_report_lines(
    per_file: &BTreeMap<String, Vec<(String, usize)>>,
    total: usize,
) -> Vec<String> {
    let mut lines = Vec::new();
    for (tier, heading) in TIER_HEADINGS.iter().enumerate() {
        let files: Vec<_> = per_file
            .iter()
            .filter(|(file, _)| file_tier(file) == tier)
            .collect();
        if files.is_empty() {
            continue;
        }
        lines.push(String::new());
        lines.push(heading.to_string());
        for (file, names) in files {
            let head = format!("  {}:", file);
            let items: Vec<String> = if names.len() >= 5 && names.len() * 2 > total {
                vec![format!("{} of {} names", names.len(), total)]
            } else {
                names
                    .iter()
                    .map(|(name, count)| match count {
                        1 => name.clone(),
                        _ => format!("{} ({})", name, count),
                    })
                    .collect()
            };
            // A long path leaves no room next to it: names go below.
            if head.len() + 1 + items[0].len() > REPORT_WIDTH {
                lines.push(head);
                lines.extend(wrap_list("   ", &items, REPORT_WIDTH));
            } else {
                lines.extend(wrap_list(&head, &items, REPORT_WIDTH));
            }
        }
    }
    lines
}

/// Whether `text` mentions `name` as a name of its own. A match inside a
/// longer name does not count: `bm-drivers` is not in `bm-drivers-platforms`,
/// and `openocd` is not in `dst-openocd` or `openocd.zip`. A path separator
/// ends a name, since `linux/Makefile` can well be a reference.
fn mentions_name(text: &str, name: &str) -> bool {
    !name.is_empty()
        && text.match_indices(name).any(|(start, _)| {
            !continues_name(text[..start].chars().rev())
                && !continues_name(text[start + name.len()..].chars())
        })
}

/// Whether the characters next to a match, nearest first, are part of a
/// longer name: a word character, or a `-` or `.` followed by one. A `.`
/// that ends a sentence is not.
fn continues_name(mut next: impl Iterator<Item = char>) -> bool {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    match next.next() {
        Some(c) if is_word(c) => true,
        Some('-' | '.') => next.next().is_some_and(is_word),
        _ => false,
    }
}

/// Terminal width the report is wrapped to.
const REPORT_WIDTH: usize = 80;

/// `head` followed by `items` joined with ", ", wrapped at `width`
/// columns; continuation lines get a four space hanging indent. An item
/// is never split, so a very long one may overflow its line.
fn wrap_list(head: &str, items: &[String], width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = head.to_string();
    let mut on_line = 0;
    for (i, item) in items.iter().enumerate() {
        let last = i + 1 == items.len();
        let piece = if last {
            item.clone()
        } else {
            format!("{},", item)
        };
        if on_line > 0 && line.len() + 1 + piece.len() > width {
            lines.push(line);
            line = String::from("   ");
            on_line = 0;
        }
        line.push(' ');
        line.push_str(&piece);
        on_line += 1;
    }
    lines.push(line);
    lines
}

/// Every place under `dir` where one of `patterns` matches: a file path
/// (`path`), or a line of a text file (`path:line: text`). Binary files are
/// only checked by path.
pub(crate) fn find_matches(dir: &Path, patterns: &[regex::Regex]) -> Vec<String> {
    find_where(dir, &|text| patterns.iter().any(|p| p.is_match(text)))
}

/// Like [`find_matches`], for any test of a path or a line.
fn find_where(dir: &Path, matches: &dyn Fn(&str) -> bool) -> Vec<String> {
    let mut hits = Vec::new();
    let mut files = Vec::new();
    collect_files(dir, &mut files);
    files.sort();
    for file in files {
        let rel = file.strip_prefix(dir).unwrap_or(&file).to_string_lossy();
        if matches(&rel) {
            hits.push(rel.to_string());
        }
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for (n, line) in text.lines().enumerate() {
            if matches(line) {
                hits.push(format!("{}:{}: {}", rel, n + 1, line.trim()));
            }
        }
    }
    hits
}

fn collect_files(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, files);
        } else {
            files.push(path);
        }
    }
}

fn write_file(path: &Path, content: &str) -> Result<(), String> {
    std::fs::write(path, content).map_err(|e| format!("Failed to write {}: {}", path.display(), e))
}

/// Copy every local `copy_files` source into `output`, and point the entry
/// at its copy.
///
/// The primary target's sources are relative to its directory. Sources of
/// an ancestor were made absolute while resolving the chain; they keep
/// their path relative to that ancestor's directory. Two different files
/// that would land on the same path are an error.
fn copy_local_sources(
    copy_files: &mut [CopyFileConfig],
    primary_dir: &Path,
    level_dirs: &[PathBuf],
    output: &Path,
) -> Result<(), String> {
    let mut written: Vec<(PathBuf, PathBuf)> = Vec::new();
    for entry in copy_files.iter_mut() {
        if is_url(&entry.source) {
            continue;
        }
        let source = Path::new(&entry.source);
        let (level_dir, rel) = if source.is_absolute() {
            let level = level_dirs
                .iter()
                .filter(|dir| source.starts_with(dir))
                .max_by_key(|dir| dir.components().count());
            match level {
                Some(dir) => (dir.clone(), source.strip_prefix(dir).unwrap().to_path_buf()),
                None => {
                    messages::info(&format!(
                        "Warning: copy_files source '{}' is outside the manifest; \
                         kept as an absolute path and not copied",
                        entry.source
                    ));
                    continue;
                }
            }
        } else {
            (primary_dir.to_path_buf(), source.to_path_buf())
        };

        for (from, rel_match) in expand_source(&level_dir, &rel)? {
            let to = output.join(&rel_match);
            if let Some((earlier, _)) = written.iter().find(|(_, dest)| dest == &to) {
                if earlier != &from && !same_content(earlier, &from) {
                    return Err(format!(
                        "copy_files: '{}' and '{}' would both be written to '{}' \
                         in the flattened target",
                        earlier.display(),
                        from.display(),
                        rel_match.display()
                    ));
                }
                continue;
            }
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("Cannot create {}: {}", parent.display(), e))?;
            }
            if from.is_dir() {
                copy_dir_recursive(&from, &to)
                    .map_err(|e| format!("Failed to copy {}: {}", from.display(), e))?;
            } else {
                std::fs::copy(&from, &to)
                    .map_err(|e| format!("Failed to copy {}: {}", from.display(), e))?;
            }
            written.push((from, to));
        }
        // A relative source is already relative to the primary target. Keep
        // a trailing '/', which `Path` drops.
        if source.is_absolute() {
            let mut rel_source = rel.to_string_lossy().into_owned();
            if entry.source.ends_with('/') && !rel_source.ends_with('/') {
                rel_source.push('/');
            }
            entry.source = rel_source;
        }
    }
    Ok(())
}

/// The files a source names: itself, or every match when it is a glob.
fn expand_source(level_dir: &Path, rel: &Path) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let full = level_dir.join(rel);
    if full.exists() {
        return Ok(vec![(full, rel.to_path_buf())]);
    }
    let pattern = full.to_string_lossy().into_owned();
    let matches: Vec<PathBuf> = glob::glob(&pattern)
        .map_err(|e| format!("copy_files: invalid source pattern '{}': {}", pattern, e))?
        .filter_map(Result::ok)
        .collect();
    if matches.is_empty() {
        return Err(format!(
            "copy_files: source '{}' not found in {}",
            rel.display(),
            level_dir.display()
        ));
    }
    Ok(matches
        .into_iter()
        .filter_map(|m| {
            let rel_match = m.strip_prefix(level_dir).ok()?.to_path_buf();
            Some((m, rel_match))
        })
        .collect())
}

/// True if `dest_name` is `file_name` or a level's `<target>-<file_name>`.
fn names_file(dest_name: &str, file_name: &str) -> bool {
    dest_name == file_name || dest_name.ends_with(&format!("-{}", file_name))
}

fn same_content(a: &Path, b: &Path) -> bool {
    a.is_file() && b.is_file() && std::fs::read(a).ok() == std::fs::read(b).ok()
}

#[cfg(test)]
mod tests {
    use super::{mentions_name, removed_report_lines, wrap_list};
    use std::collections::BTreeMap;

    #[test]
    fn wrap_list_keeps_lines_within_width() {
        let items: Vec<String> = [
            "README.md (1)",
            "llm/CLAUDE.md (2)",
            "scripts/prune/prune.json (42)",
            "sdk.yml (1)",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let lines = wrap_list("  platforms:", &items, 50);
        assert_eq!(
            lines,
            vec![
                "  platforms: README.md (1), llm/CLAUDE.md (2),",
                "    scripts/prune/prune.json (42), sdk.yml (1)",
            ]
        );
        assert_eq!(
            wrap_list("  a:", &items[..1], 80),
            vec!["  a: README.md (1)"]
        );
    }

    #[test]
    fn mentions_name_skips_longer_names() {
        assert!(mentions_name("  - adi-sdk", "adi-sdk"));
        assert!(mentions_name("build_depends_on: [linux]", "linux"));
        assert!(mentions_name("see linux/Makefile", "linux"));
        assert!(mentions_name("it runs on linux.", "linux"));
        assert!(mentions_name("linux, not mac", "linux"));
        assert!(!mentions_name("name: bm-drivers-platforms", "bm-drivers"));
        assert!(!mentions_name("name: bm-drivers-platforms", "platforms"));
        assert!(!mentions_name("RJ-2026.6-linux", "linux"));
        assert!(!mentions_name("downloads/openocd.zip", "openocd"));
        assert!(!mentions_name("OPENOCD_DIR", "OPENOCD"));
        assert!(!mentions_name("anything", ""));
        // One mention that stands alone is enough.
        assert!(mentions_name("dst-openocd and openocd", "openocd"));
    }

    #[test]
    fn removed_report_groups_by_file_and_tier() {
        let mut per_file: BTreeMap<String, Vec<(String, usize)>> = BTreeMap::new();
        let add = |m: &mut BTreeMap<String, Vec<(String, usize)>>, f: &str, n: &str, c| {
            m.entry(f.to_string()).or_default().push((n.to_string(), c));
        };
        add(&mut per_file, "sdk.yml", "linux", 4);
        add(&mut per_file, "sdk.yml", "adi-sdk", 1);
        add(&mut per_file, "scripts/install.sh", "openocd", 7);
        add(&mut per_file, "README.md", "linux", 1);
        for i in 0..6 {
            add(&mut per_file, "llm/CLAUDE.md", &format!("n{}", i), 1);
        }
        let long = format!("patches/{}.patch", "x".repeat(70));
        add(&mut per_file, &long, "openocd", 2);
        assert_eq!(
            removed_report_lines(&per_file, 8),
            vec![
                "".to_string(),
                "Manifests and build files (can break the release):".to_string(),
                "  sdk.yml: linux (4), adi-sdk".to_string(),
                "".to_string(),
                "Scripts and other files:".to_string(),
                "  scripts/install.sh: openocd (7)".to_string(),
                "".to_string(),
                "Docs and patches (usually prose):".to_string(),
                "  README.md: linux".to_string(),
                "  llm/CLAUDE.md: 6 of 8 names".to_string(),
                format!("  {}:", long),
                "    openocd (2)".to_string(),
            ]
        );
    }
}
