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

use dsdk_cli::config::{load_config, SdkConfig};
use dsdk_cli::flatten::{
    flatten_sdk_config, format_dependencies_yaml, format_sdk_yaml, merge_dependency_levels,
    tidy_os_dependencies,
};
use dsdk_cli::workspace::{load_config_with_extends, OVERLAYS_DIR};
use std::path::Path;

const BASE: &str = r#"
gits:
  - name: app
    url: https://example.com/app.git
    commit: main
    build:
      - make app
  - name: internal-only
    url: https://example.com/internal-only.git
    commit: main
install:
  - name: tool
    sentinel: true
    commands: |
      echo tool
copy_files:
  - source: notes.txt
    dest: notes.txt
variables:
  ZED: "z"
  ALPHA: "${{ WORKSPACE }}/a"
envsetup:
  depends_on: [install-tool]
  commands:
    - "@echo base setup"
build:
  depends_on: [sdk-envsetup]
  commands:
    - make all
makefile_include:
  files: [include base.mk]
"#;

const DERIVED: &str = r#"
extends: base
gits:
  - name: extra
    url: https://example.com/extra.git
    commit: v1
build:
  commands:
    - ${{ INHERIT }}
    - make extra
overlay:
  gits:
    remove: [internal-only]
    modify:
      - name: app
        commit: v2
  variables:
    remove: [ZED]
"#;

/// Write a base/derived workspace and return the merged config.
fn merged_chain(dir: &Path) -> SdkConfig {
    let overlays = dir.join(OVERLAYS_DIR);
    std::fs::create_dir_all(&overlays).expect("create overlays dir");
    std::fs::write(overlays.join("base-sdk.yml"), BASE).expect("write base");
    std::fs::write(dir.join("sdk.yml"), DERIVED).expect("write derived");
    load_config_with_extends(&dir.join("sdk.yml")).expect("merge chain")
}

fn without_composition(mut config: SdkConfig) -> SdkConfig {
    config.extends = None;
    config.overlay = None;
    config
}

#[test]
fn test_flattened_manifest_loads_back_to_the_merged_config() {
    let dir = tempfile::tempdir().expect("tempdir");
    let merged = merged_chain(dir.path());
    let flat = flatten_sdk_config(&merged).expect("flatten");
    let flat_path = dir.path().join("flat.yml");
    std::fs::write(&flat_path, &flat).expect("write flat");

    let reloaded = load_config(&flat_path).expect("flattened manifest loads");
    assert_eq!(
        serde_json::to_value(without_composition(merged)).unwrap(),
        serde_json::to_value(reloaded).unwrap()
    );
}

#[test]
fn test_flattened_manifest_has_no_composition_keys_or_removed_entries() {
    let dir = tempfile::tempdir().expect("tempdir");
    let flat = flatten_sdk_config(&merged_chain(dir.path())).expect("flatten");
    assert!(!flat.contains("extends"), "{}", flat);
    assert!(!flat.contains("overlay"), "{}", flat);
    assert!(!flat.contains("internal-only"), "{}", flat);
    assert!(!flat.contains("INHERIT"), "{}", flat);
    assert!(!flat.contains("null"), "{}", flat);
    assert!(flat.contains("make extra"), "{}", flat);
    assert!(flat.contains("${{ WORKSPACE }}/a"), "vars kept as written");
}

#[test]
fn test_flattened_variables_are_sorted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut merged = merged_chain(dir.path());
    merged
        .variables
        .get_or_insert_with(Default::default)
        .insert("MIDDLE".to_string(), "m".to_string());
    let flat = flatten_sdk_config(&merged).expect("flatten");
    let alpha = flat.find("ALPHA").expect("ALPHA");
    let middle = flat.find("MIDDLE").expect("MIDDLE");
    assert!(alpha < middle, "{}", flat);
}

#[test]
fn test_formatted_manifest_has_dividers_and_blank_lines_and_still_loads() {
    let dir = tempfile::tempdir().expect("tempdir");
    let merged = merged_chain(dir.path());
    let flat = flatten_sdk_config(&merged).expect("flatten");

    let plain = format_sdk_yaml(&flat, false);
    assert!(!plain.contains("####"), "{}", plain);
    assert!(plain.contains("\n\ngits:"), "{}", plain);

    let pretty = format_sdk_yaml(&flat, true);
    let rule = "#".repeat(80);
    assert!(pretty.starts_with(&format!("{}\n# ", rule)), "{}", pretty);
    assert!(pretty.contains("# Variables\n"), "{}", pretty);
    assert!(pretty.lines().all(|l| l.len() <= 80 || !l.starts_with('#')));

    for text in [&plain, &pretty] {
        let path = dir.path().join("pretty.yml");
        std::fs::write(&path, text).expect("write");
        let reloaded = load_config(&path).expect("formatted manifest loads");
        assert_eq!(
            serde_json::to_value(without_composition(merged.clone())).unwrap(),
            serde_json::to_value(reloaded).unwrap()
        );
    }
}

#[test]
fn test_flattened_sections_come_in_a_readable_order() {
    let dir = tempfile::tempdir().expect("tempdir");
    let flat = flatten_sdk_config(&merged_chain(dir.path())).expect("flatten");
    let keys: Vec<&str> = flat
        .lines()
        .filter(|l| !l.starts_with([' ', '#']) && l.contains(':'))
        .map(|l| l.split(':').next().unwrap())
        .collect();
    assert_eq!(keys.first(), Some(&"variables"), "{:?}", keys);
    assert_eq!(keys.last(), Some(&"gits"), "{:?}", keys);
    let pos = |k: &str| keys.iter().position(|x| *x == k);
    if let (Some(copy), Some(install)) = (pos("copy_files"), pos("install")) {
        assert_eq!(install, copy + 1, "{:?}", keys);
    }
}

#[test]
fn test_formatted_dependencies_have_blank_lines_between_keys() {
    let raw = "base:\n  - a\n  - b\nlinux:\n  ubuntu:\n    command: x\n    packages:\n      - a\n  fedora:\n    command: y\nmacos:\n  any:\n    command: z\ndefault: full\n";
    let flat = format_dependencies_yaml(raw);
    assert_eq!(
        flat,
        "base:\n  - a\n  - b\n\nlinux:\n  ubuntu:\n    command: x\n    packages:\n      - a\n\n  fedora:\n    command: y\n\nmacos:\n  any:\n    command: z\n\ndefault: full\n"
    );
    assert_eq!(yaml(&flat), yaml(raw));
}

#[test]
fn test_merged_os_dependencies_share_lists_through_anchors() {
    let base = "common: &c [a, b]\nunused: &u [q]\nlinux:\n  ubuntu-24.04:\n    command: apt\n    packages:\n      - *c\n      - [c, a]\n  fedora-43:\n    command: dnf\n    packages: *c\n";
    let overlay = "linux:\n  ubuntu-24.04:\n    command: apt\n    packages: [a, z]\n  arch:\n    command: pacman\n    packages: [x]\n";
    let merged =
        tidy_os_dependencies(merge_dependency_levels(vec![yaml(base), yaml(overlay)]).unwrap());
    let text = format_dependencies_yaml(&noyalib::to_string(&merged).unwrap());

    assert!(
        text.starts_with("common: &common\n  - a\n  - b\n"),
        "{}",
        text
    );
    assert!(!text.contains("unused"), "{}", text);
    assert!(text.contains("packages: *common"), "{}", text);
    assert!(text.contains("      - *common\n"), "{}", text);
    // `a` is in the shared list already, `z` is new.
    assert!(!text.contains("\n      - a\n"), "{}", text);
    assert!(text.contains("\n      - z\n"), "{}", text);

    // Reading it back gives the same packages as the merge intended.
    let back = yaml(&text);
    assert_eq!(
        back["linux"]["ubuntu-24.04"]["packages"],
        yaml("[[a, b], [c, a], z]"),
    );
    assert_eq!(back["linux"]["fedora-43"]["packages"], yaml("[a, b]"));
}

fn yaml(s: &str) -> noyalib::Value {
    noyalib::from_str(s).expect("valid yaml")
}

#[test]
fn test_merge_dependency_levels_combines_mappings_and_lists() {
    let base = yaml(
        "linux-x86_64:\n  ubuntu-24.04:\n    command: apt install\n    packages: [make, gcc]\n",
    );
    let derived = yaml(
        "linux-x86_64:\n  ubuntu-24.04:\n    command: apt-get install\n    packages: [gcc, jq]\n  \
         fedora-43:\n    command: dnf install\n    packages: [jq]\n",
    );
    let merged = merge_dependency_levels(vec![base, derived]).expect("merged");
    let expected = yaml(
        "linux-x86_64:\n  ubuntu-24.04:\n    command: apt-get install\n    packages: [make, gcc, jq]\n  \
         fedora-43:\n    command: dnf install\n    packages: [jq]\n",
    );
    assert_eq!(merged, expected);
}

#[test]
fn test_merge_dependency_levels_keeps_base_key_order() {
    let base = yaml(
        "profiles:\n  docs:\n    packages: [sphinx]\n  dev:\n    packages: [ruff]\ndefault: docs\n",
    );
    let derived =
        yaml("profiles:\n  docs:\n    packages: [furo]\n  demo:\n    packages: [requests]\ndefault: demo\n");
    let merged = merge_dependency_levels(vec![base, derived]).expect("merged");
    let text = noyalib::to_string(&merged).expect("serialize");
    let docs = text.find("docs:").expect("docs");
    let dev = text.find("dev:").expect("dev");
    let demo = text.find("demo:").expect("demo");
    assert!(docs < dev && dev < demo, "{}", text);
    assert!(text.contains("default: demo"), "{}", text);
}

#[test]
fn test_merge_dependency_levels_without_files_is_none() {
    assert!(merge_dependency_levels(vec![]).is_none());
}
