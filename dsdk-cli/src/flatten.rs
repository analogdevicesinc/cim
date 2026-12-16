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

//! Turn the merged result of an `extends:` chain into a standalone target.
//!
//! The merge itself is done by `overlay::apply_overlay()`. This module only
//! serializes its result as an `sdk.yml` without `extends:`/`overlay:`, and
//! combines the per-level `os-dependencies.yml`/`python-dependencies.yml`
//! files into one file each. `${{ VAR }}` references are kept as written.

use crate::config::SdkConfig;
use noyalib::Value;

/// Serialize a merged config as a standalone `sdk.yml`.
///
/// `extends:` and `overlay:` are dropped, as are unset optional fields, so
/// the output only holds what the merged config actually sets. The
/// `variables:` map is written sorted by name so the output is stable, and
/// the top-level sections come in a fixed, readable order.
pub fn flatten_sdk_config(merged: &SdkConfig) -> Result<String, String> {
    let mut config = merged.clone();
    config.extends = None;
    config.overlay = None;

    let mut value =
        noyalib::to_value(&config).map_err(|e| format!("Failed to serialize sdk.yml: {}", e))?;
    prune_nulls(&mut value);
    if let Value::Mapping(top) = &mut value {
        let mut sections: Vec<(String, Value)> = std::mem::take(top).into_iter().collect();
        sections.sort_by_key(|(key, _)| section_rank(key));
        top.extend(sections);
        if let Some(Value::Mapping(vars)) = top.get_mut("variables") {
            let mut sorted: Vec<(String, Value)> = std::mem::take(vars).into_iter().collect();
            sorted.sort_by(|a, b| a.0.cmp(&b.0));
            vars.extend(sorted);
        }
    }
    noyalib::to_string(&value).map_err(|e| format!("Failed to serialize sdk.yml: {}", e))
}

/// Where a top-level key goes in a flattened `sdk.yml`: variables first,
/// then toolchains, the files to copy and install steps, the build phases
/// together, anything else, and the git repositories last. Keys of equal
/// rank keep their order.
fn section_rank(key: &str) -> u8 {
    match key {
        "variables" => 0,
        "toolchains" => 1,
        "copy_files" => 2,
        "install" => 3,
        "envsetup" => 4,
        "build" => 5,
        "test" => 6,
        "clean" => 7,
        "flash" => 8,
        "help" => 9,
        "gits" => 11,
        _ => 10,
    }
}

/// Lay out a serialized `sdk.yml` for reading: a blank line between the
/// entries of the top-level lists, and a blank line (and, with `dividers`,
/// a comment banner like the Makefile's) before each top-level section.
pub fn format_sdk_yaml(yaml: &str, dividers: bool) -> String {
    let mut out = String::new();
    let mut in_list = false;
    let mut first_in_list = false;
    for line in yaml.lines() {
        // The serializer leaves a space after a key that opens a block.
        let line = if line.ends_with(": ") {
            line.trim_end()
        } else {
            line
        };
        let top_key = !line.starts_with([' ', '#', '-']) && line.contains(':');
        if top_key {
            let key = line.split(':').next().unwrap_or(line);
            if !out.is_empty() {
                out.push('\n');
            }
            if dividers {
                out.push_str(&section_divider(&section_title(key)));
            }
            in_list = false;
            first_in_list = true;
        } else if line.starts_with("  - ") {
            if in_list && !first_in_list {
                out.push('\n');
            }
            in_list = true;
            first_in_list = false;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Lay out a serialized `os-dependencies.yml`/`python-dependencies.yml`
/// like the hand-written ones: a blank line between the top-level keys and
/// between the named entries under them (distributions, profiles).
pub fn format_dependencies_yaml(yaml: &str) -> String {
    let mut out = String::new();
    let mut prev_top_key = true;
    // Placeholders become aliases, and the lists they name become anchors.
    let anchors: Vec<&str> = yaml
        .split(ALIAS_MARK)
        .skip(1)
        .map(|rest| {
            let end = rest.find(|c: char| c.is_whitespace()).unwrap_or(rest.len());
            &rest[..end]
        })
        .collect();
    for line in yaml.lines() {
        let line = if line.ends_with(": ") || line.ends_with("- ") {
            line.trim_end()
        } else {
            line
        };
        let anchored;
        let line = match line.strip_suffix(':') {
            Some(name) if anchors.contains(&name) => {
                anchored = format!("{}: &{}", name, name);
                anchored.as_str()
            }
            _ => line,
        };
        let replaced = line.replace(ALIAS_MARK, "*");
        let line = replaced.as_str();
        let top_key = !line.starts_with([' ', '#', '-']) && line.contains(':');
        let entry = line.starts_with("  ")
            && !line.starts_with("   ")
            && !line.starts_with("  -")
            && !line.starts_with("  #")
            && line.contains(':');
        if (top_key && !out.is_empty()) || (entry && !prev_top_key) {
            out.push('\n');
        }
        if top_key || entry {
            prev_top_key = top_key;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Same banner as the generated Makefile's section dividers.
fn section_divider(title: &str) -> String {
    let rule = "#".repeat(80);
    format!("{}\n# {}\n{}\n", rule, title, rule)
}

fn section_title(key: &str) -> String {
    match key {
        "gits" => "Git repositories".to_string(),
        "copy_files" => "Files to copy".to_string(),
        "envsetup" => "Environment setup".to_string(),
        _ => {
            let mut title = key.replace('_', " ");
            if let Some(first) = title.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            title
        }
    }
}

/// Remove null values from mappings, recursively. Every optional field of
/// the manifest defaults to unset, so dropping them changes nothing.
fn prune_nulls(value: &mut Value) {
    match value {
        Value::Mapping(map) => {
            map.retain(|_, v| !v.is_null());
            for (_, v) in map.iter_mut() {
                prune_nulls(v);
            }
        }
        Value::Sequence(items) => items.iter_mut().for_each(prune_nulls),
        _ => {}
    }
}

/// Combine the dependency files of every level, base first.
///
/// Mappings are merged key by key, lists are concatenated with exact
/// duplicates dropped, and any other value from a later level replaces the
/// earlier one. `None` is returned when no level has the file.
pub fn merge_dependency_levels(levels: Vec<Value>) -> Option<Value> {
    levels.into_iter().reduce(merge_values)
}

/// Prefix of the placeholder that stands for a `*name` alias until the
/// merged value has been serialized (see `format_dependencies_yaml()`).
const ALIAS_MARK: &str = "__cim_alias__";

/// Tidy a merged `os-dependencies.yml` so it can be written the way the
/// source files are: with the shared package lists defined once, under a
/// name, and referred to from every distro.
///
/// The parser has already expanded every `*alias`, so a top-level list
/// (`name: &name [..]`, the anchor definitions) is the only place the
/// names survive. A `packages:` list, or an item of one, that equals such a
/// list is replaced by a placeholder for `*name`; definitions nobody uses
/// are dropped, and the used ones go first so an alias never precedes its
/// anchor. A package already contained in a shared list of the same
/// `packages:` is not repeated.
pub fn tidy_os_dependencies(value: Value) -> Value {
    let Value::Mapping(top) = value else {
        return value;
    };
    let mut defs: Vec<(String, Vec<Value>)> = Vec::new();
    let mut rest = Vec::new();
    for (key, entry) in top {
        match entry {
            Value::Sequence(items) => defs.push((key, items)),
            other => rest.push((key, other)),
        }
    }
    let mut used = Vec::new();
    for (_, entry) in rest.iter_mut() {
        use_aliases(entry, &defs, &mut used);
    }
    let mut out = noyalib::Mapping::new();
    for (name, items) in defs {
        if used.contains(&name) {
            out.insert(name, Value::Sequence(items));
        }
    }
    out.extend(rest);
    Value::Mapping(out)
}

fn alias_for(
    items: &[Value],
    defs: &[(String, Vec<Value>)],
    used: &mut Vec<String>,
) -> Option<Value> {
    let (name, _) = defs.iter().find(|(_, def)| def.as_slice() == items)?;
    if !used.contains(name) {
        used.push(name.clone());
    }
    Some(Value::String(format!("{}{}", ALIAS_MARK, name)))
}

fn use_aliases(value: &mut Value, defs: &[(String, Vec<Value>)], used: &mut Vec<String>) {
    let Value::Mapping(map) = value else {
        return;
    };
    for (key, child) in map.iter_mut() {
        if key != "packages" {
            use_aliases(child, defs, used);
            continue;
        }
        let Value::Sequence(items) = child else {
            continue;
        };
        if let Some(alias) = alias_for(items, defs, used) {
            *child = alias;
            continue;
        }
        let shared: Vec<Value> = items
            .iter()
            .filter_map(|i| match i {
                Value::Sequence(inner) => Some(inner.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        let mut kept: Vec<Value> = Vec::new();
        for item in std::mem::take(items) {
            let item = match item {
                Value::Sequence(inner) => {
                    alias_for(&inner, defs, used).unwrap_or(Value::Sequence(inner))
                }
                plain if shared.contains(&plain) => continue,
                plain => plain,
            };
            if !kept.contains(&item) {
                kept.push(item);
            }
        }
        *items = kept;
    }
}

fn merge_values(base: Value, later: Value) -> Value {
    match (base, later) {
        (Value::Mapping(mut base), Value::Mapping(later)) => {
            for (key, value) in later {
                match base.get_mut(&key) {
                    Some(existing) => {
                        let earlier = std::mem::take(existing);
                        *existing = merge_values(earlier, value);
                    }
                    None => {
                        base.insert(key, value);
                    }
                }
            }
            Value::Mapping(base)
        }
        (Value::Sequence(mut base), Value::Sequence(later)) => {
            for item in later {
                if !base.contains(&item) {
                    base.push(item);
                }
            }
            Value::Sequence(base)
        }
        (_, later) => later,
    }
}
