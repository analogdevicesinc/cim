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

//! `cim release --flatten` against a local manifest source.

use std::path::Path;
use std::process::{Command, Output};

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
    std::fs::write(path, content).expect("write file");
}

fn cim(root: &Path, args: &[&str]) -> Output {
    cim_in(root, root, args)
}

fn cim_in(root: &Path, cwd: &Path, args: &[&str]) -> Output {
    let home = root.join("home");
    std::fs::create_dir_all(&home).expect("create home");
    Command::new(env!("CARGO_BIN_EXE_cim"))
        .args(args)
        .current_dir(cwd)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("run cim")
}

/// A manifest source with `base` and `derived` (extends: base) targets.
fn manifest_source(root: &Path) -> std::path::PathBuf {
    let src = root.join("manifests");
    write(
        &src.join("targets/base/sdk.yml"),
        r#"
gits:
  - name: app
    url: https://example.com/app.git
    commit: main
  - name: internal-only
    url: https://example.com/internal-only.git
    commit: main
copy_files:
  - source: shared.mk
    dest: shared.mk
  - source: docs/
    dest: docs/
  - source: internal.txt
    dest: internal.txt
build:
  - make all
"#,
    );
    write(&src.join("targets/base/shared.mk"), "# base fragment\n");
    write(&src.join("targets/base/docs/guide.md"), "base guide\n");
    write(&src.join("targets/base/internal.txt"), "internal\n");
    write(
        &src.join("targets/base/os-dependencies.yml"),
        "linux-x86_64:\n  ubuntu-24.04:\n    command: apt install\n    packages: [make]\n",
    );
    write(
        &src.join("targets/base/python-dependencies.yml"),
        "profiles:\n  docs:\n    packages: [sphinx]\ndefault: docs\n",
    );
    write(
        &src.join("targets/derived/sdk.yml"),
        r#"
extends: base
copy_files:
  - source: notes.txt
    dest: notes.txt
overlay:
  gits:
    remove: [internal-only]
  copy_files:
    remove: [internal.txt]
"#,
    );
    write(
        &src.join("targets/derived/notes.txt"),
        "derived notes\nsee internal-only for details\n",
    );
    write(
        &src.join("targets/derived/os-dependencies.yml"),
        "linux-x86_64:\n  ubuntu-24.04:\n    command: apt install\n    packages: [jq, make]\n",
    );
    src
}

#[test]
fn test_release_flatten_writes_a_standalone_target() {
    let root = tempfile::tempdir().expect("tempdir");
    let src = manifest_source(root.path());
    let out = root.path().join("out");

    let result = release_into(root.path(), &src, &out, &[]);
    assert!(
        result.status.success(),
        "flatten failed: {}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );

    let sdk = std::fs::read_to_string(out.join("sdk.yml")).expect("sdk.yml");
    assert!(!sdk.contains("extends"), "{}", sdk);
    assert!(!sdk.contains("internal"), "{}", sdk);
    assert!(sdk.contains("make all"), "{}", sdk);

    // Local copy_files sources from every level, with paths relative to
    // the flattened target, and nothing for removed entries.
    assert_eq!(
        std::fs::read_to_string(out.join("shared.mk")).unwrap(),
        "# base fragment\n"
    );
    assert!(out.join("docs/guide.md").is_file());
    assert!(out.join("notes.txt").is_file());
    assert!(!out.join("internal.txt").exists());
    let config = dsdk_cli::config::load_config(out.join("sdk.yml")).expect("loads");
    let sources: Vec<String> = config
        .copy_files
        .unwrap()
        .into_iter()
        .map(|c| c.source)
        .collect();
    assert_eq!(sources, vec!["shared.mk", "docs/", "notes.txt"]);

    let os = std::fs::read_to_string(out.join("os-dependencies.yml")).unwrap();
    let packages = os.find("make").unwrap() < os.find("jq").unwrap();
    assert!(packages, "base packages first: {}", os);
    assert_eq!(os.matches("make").count(), 1, "{}", os);
    assert!(out.join("python-dependencies.yml").is_file());

    // The output is a manifest source as it is: a root .cim.yml exposes
    // the root sdk.yml, so init/list-targets need no --manifest-path.
    let cim_yml = std::fs::read_to_string(out.join(".cim.yml")).expect(".cim.yml");
    assert!(
        cim_yml.contains("targets:\n  derived: sdk.yml"),
        "{}",
        cim_yml
    );
    let found = dsdk_cli::manifest_index::discover_targets(&out).expect("discover");
    let entry = found.iter().find(|t| t.name == "derived").expect("derived");
    assert_eq!(entry.manifest_path, Path::new("sdk.yml"));
    let listed = cim(root.path(), &["list-targets", "-s", out.to_str().unwrap()]);
    assert!(listed.status.success());
    assert!(
        String::from_utf8_lossy(&listed.stdout).contains("- derived"),
        "flattened output not listed as a source"
    );
}

#[test]
fn test_release_flatten_drops_packages_the_overlay_removes_from_dependency_files() {
    let root = tempfile::tempdir().expect("tempdir");
    let src = manifest_source(root.path());
    write(
        &src.join("targets/base/os-dependencies.yml"),
        "linux-x86_64:\n  ubuntu-24.04:\n    command: apt install\n    packages: [make, secret-tool]\n",
    );
    write(
        &src.join("targets/derived/sdk.yml"),
        r#"
extends: base
overlay:
  os_dependencies:
    remove: [secret-tool]
  python_dependencies:
    keep: []
"#,
    );
    let out = root.path().join("out");

    let result = release_into(root.path(), &src, &out, &[]);
    assert!(
        result.status.success(),
        "flatten failed: {}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );

    let os = std::fs::read_to_string(out.join("os-dependencies.yml")).unwrap();
    assert!(!os.contains("secret-tool"), "{}", os);
    assert!(os.contains("make") && os.contains("jq"), "{}", os);
    let python = std::fs::read_to_string(out.join("python-dependencies.yml")).unwrap();
    assert!(!python.contains("sphinx"), "{}", python);
}

#[test]
fn test_release_flatten_fails_on_a_package_the_base_does_not_have() {
    let root = tempfile::tempdir().expect("tempdir");
    let src = manifest_source(root.path());
    write(
        &src.join("targets/derived/sdk.yml"),
        "extends: base\noverlay:\n  os_dependencies:\n    remove: [not-there]\n",
    );
    let out = root.path().join("out");

    let result = release_into(root.path(), &src, &out, &[]);
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("not-there"), "{}", stderr);
}

#[test]
fn test_release_flatten_refuses_a_non_empty_output_dir() {
    let root = tempfile::tempdir().expect("tempdir");
    let src = manifest_source(root.path());
    let out = root.path().join("out");
    write(&out.join("keep.txt"), "x");

    let result = release_into(root.path(), &src, &out, &[]);
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(output.contains("not empty"), "{}", output);
    assert!(!out.join("sdk.yml").exists());
    assert!(out.join("keep.txt").exists());

    // --force replaces the directory.
    let again = root.path().join("again");
    std::fs::create_dir_all(&again).unwrap();
    let forced = release_into(&again, &src, &out, &["--force"]);
    assert!(forced.status.success());
    assert!(out.join("sdk.yml").exists());
    assert!(!out.join("keep.txt").exists());
}

#[test]
fn test_release_flatten_reports_removed_names_left_in_the_output() {
    let root = tempfile::tempdir().expect("tempdir");
    let src = manifest_source(root.path());
    let out = root.path().join("out");
    let result = release_into(root.path(), &src, &out, &[]);
    assert!(result.status.success());
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(stdout.contains("notes.txt: internal-only"), "{}", stdout);
    assert!(
        !stdout.contains("internal.txt"),
        "removed file not copied: {}",
        stdout
    );
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "cim test")
        .env("GIT_AUTHOR_EMAIL", "cim@test.invalid")
        .env("GIT_COMMITTER_NAME", "cim test")
        .env("GIT_COMMITTER_EMAIL", "cim@test.invalid")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {:?} failed", args);
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A workspace initialized from `derived`, with the inherited `app`
/// repository cloned. Returns the workspace and `app`'s HEAD.
fn release_workspace(root: &Path, src: &Path) -> (std::path::PathBuf, String) {
    release_workspace_recording(root, src, src)
}

/// Like [`release_workspace`], with `recorded` as the marker's source.
fn release_workspace_recording(
    root: &Path,
    src: &Path,
    recorded: &Path,
) -> (std::path::PathBuf, String) {
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).expect("create ws");
    std::fs::copy(src.join("targets/derived/sdk.yml"), ws.join("sdk.yml")).unwrap();
    write(
        &ws.join(".cim/target-overlays/base-sdk.yml"),
        &std::fs::read_to_string(src.join("targets/base/sdk.yml")).unwrap(),
    );
    write(
        &ws.join(".workspace"),
        &format!(
            "workspace_version: \"1\"\ncreated_at: \"0\"\nconfig_file: sdk.yml\n\
             target: derived\ntarget_version: latest\nconfig_sha256: \"x\"\n\
             mirror_path: /nonexistent\ncim_version: \"0\"\ncim_sha256: \"x\"\n\
             cim_commit: \"x\"\nconfig_source_dir: \"{}\"\n",
            recorded.display()
        ),
    );
    let app = ws.join("app");
    std::fs::create_dir_all(&app).unwrap();
    git(&app, &["init", "-q", "-b", "main"]);
    std::fs::write(app.join("README"), "app").unwrap();
    git(&app, &["add", "."]);
    git(&app, &["commit", "-q", "-m", "init"]);
    let head = git(&app, &["rev-parse", "HEAD"]);
    (ws, head)
}

/// Run `cim release --flatten OUT` from a workspace initialized from
/// `derived`, with `extra` arguments added.
fn release_into(root: &Path, src: &Path, out: &Path, extra: &[&str]) -> Output {
    let (ws, _) = release_workspace(root, src);
    let mut args = vec!["release", "--flatten", out.to_str().unwrap()];
    args.extend_from_slice(extra);
    cim_in(root, &ws, &args)
}

#[test]
fn test_release_flatten_freezes_inherited_repositories() {
    let root = tempfile::tempdir().expect("tempdir");
    let src = manifest_source(root.path());
    let (ws, head) = release_workspace(root.path(), &src);
    let out = root.path().join("release");

    let result = cim_in(
        root.path(),
        &ws,
        &["release", "--flatten", out.to_str().unwrap()],
    );
    assert!(
        result.status.success(),
        "release failed: {}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    let config = dsdk_cli::config::load_config(out.join("sdk.yml")).expect("loads");
    assert!(config.extends.is_none());
    let app = config.gits.iter().find(|g| g.name == "app").expect("app");
    assert_eq!(app.commit, head, "inherited repository is frozen");
    assert!(out.join("shared.mk").is_file());
    // The release output is a manifest source too.
    assert!(out.join(".cim.yml").is_file());
    let found = dsdk_cli::manifest_index::discover_targets(&out).expect("discover");
    assert!(found.iter().any(|t| t.name == "derived"));
}

#[test]
fn test_release_flatten_writes_nothing_when_a_deny_pattern_matches() {
    let root = tempfile::tempdir().expect("tempdir");
    let src = manifest_source(root.path());
    let (ws, _) = release_workspace(root.path(), &src);
    let out = root.path().join("release");
    let deny = root.path().join("deny.txt");
    write(&deny, "# internal names\ninternal-only\n");

    let result = cim_in(
        root.path(),
        &ws,
        &[
            "release",
            "--flatten",
            out.to_str().unwrap(),
            "--deny",
            deny.to_str().unwrap(),
        ],
    );
    assert!(!result.status.success());
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        stdout.contains("notes.txt:2: see internal-only for details"),
        "{}",
        stdout
    );
    assert!(!out.exists(), "nothing written");
    let leftovers: Vec<_> = std::fs::read_dir(root.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".cim-release-"))
        .collect();
    assert!(leftovers.is_empty(), "staging directory removed");
}

#[test]
fn test_release_flatten_from_a_workspace_that_recorded_the_target_dir() {
    // `cim init` from a local default source, without `--source`,
    // records the target's own directory rather than the source root.
    let root = tempfile::tempdir().expect("tempdir");
    let src = manifest_source(root.path());
    let (ws, head) = release_workspace_recording(root.path(), &src, &src.join("targets/derived"));
    let out = root.path().join("release");

    let result = cim_in(
        root.path(),
        &ws,
        &["release", "--flatten", out.to_str().unwrap()],
    );
    assert!(
        result.status.success(),
        "release failed: {}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    let config = dsdk_cli::config::load_config(out.join("sdk.yml")).expect("loads");
    let app = config.gits.iter().find(|g| g.name == "app").expect("app");
    assert_eq!(app.commit, head);
    assert!(out.join("shared.mk").is_file());
}

#[test]
fn test_release_flatten_dry_run_resolves_and_writes_nothing() {
    let root = tempfile::tempdir().expect("tempdir");
    let src = manifest_source(root.path());
    let (ws, _) = release_workspace(root.path(), &src);
    let out = root.path().join("out/release");

    let result = cim_in(
        root.path(),
        &ws,
        &["release", "--flatten", out.to_str().unwrap(), "--dry-run"],
    );
    assert!(result.status.success());
    assert!(!root.path().join("out").exists(), "nothing written");

    // A deny hit fails the dry run as it would the real one.
    let deny = root.path().join("deny.txt");
    write(&deny, "internal-only\n");
    let result = cim_in(
        root.path(),
        &ws,
        &[
            "release",
            "--flatten",
            out.to_str().unwrap(),
            "--deny",
            deny.to_str().unwrap(),
            "-n",
        ],
    );
    assert!(!result.status.success(), "deny hit fails the dry run");

    // So does a source the target cannot be resolved from.
    let result = cim_in(
        root.path(),
        &ws,
        &[
            "release",
            "--flatten",
            out.to_str().unwrap(),
            "--source",
            ws.to_str().unwrap(),
            "-n",
        ],
    );
    assert!(
        !result.status.success(),
        "unresolvable source fails the dry run"
    );
    assert!(!root.path().join("out").exists(), "nothing written");
}

#[test]
fn test_release_flatten_from_a_workspace_initd_on_a_flattened_source() {
    // Regression: a workspace initialized from a flattened manifest (its
    // sdk.yml at the source root, no targets/ layout) must still be
    // releasable. The flattened source carries a root .cim.yml, and the
    // marker records the manifest path, so 'cim release --flatten' can
    // re-resolve the target instead of failing with 'not found'.
    let root = tempfile::tempdir().expect("tempdir");
    let src = manifest_source(root.path());
    let flat = root.path().join("flat");

    // Produce a flattened manifest directory (sdk.yml at its root).
    let result = release_into(root.path(), &src, &flat, &[]);
    assert!(
        result.status.success(),
        "flatten failed: {}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!flat.join("targets").exists());
    assert!(flat.join("sdk.yml").is_file());

    // A workspace whose marker points at the flattened directory. It has
    // no targets/ layout, so resolution must go through .cim.yml and/or
    // the recorded manifest path rather than the default scan.
    let ws = root.path().join("ws");
    std::fs::create_dir_all(&ws).expect("create ws");
    std::fs::copy(flat.join("sdk.yml"), ws.join("sdk.yml")).unwrap();
    write(
        &ws.join(".workspace"),
        &format!(
            "workspace_version: \"1\"\ncreated_at: \"0\"\nconfig_file: sdk.yml\n\
             target: derived\ntarget_version: latest\nconfig_sha256: \"x\"\n\
             mirror_path: /nonexistent\ncim_version: \"0\"\ncim_sha256: \"x\"\n\
             cim_commit: \"x\"\nconfig_source_dir: \"{}\"\nmanifest_path: \"sdk.yml\"\n",
            flat.display()
        ),
    );

    let out = root.path().join("release");
    let result = cim_in(
        root.path(),
        &ws,
        &["release", "--flatten", out.to_str().unwrap()],
    );
    assert!(
        result.status.success(),
        "release from a flattened source failed: {}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    let config = dsdk_cli::config::load_config(out.join("sdk.yml")).expect("loads");
    assert!(config.extends.is_none());
    assert!(out.join(".cim.yml").is_file());

    // Same again without the recorded manifest path (a workspace created
    // before it was recorded): the flattened source's .cim.yml must
    // resolve the target on its own.
    let marker_path = ws.join(".workspace");
    let marker = std::fs::read_to_string(&marker_path).unwrap();
    std::fs::write(
        &marker_path,
        marker.replace("manifest_path: \"sdk.yml\"\n", ""),
    )
    .unwrap();
    let out2 = root.path().join("release2");
    let result = cim_in(
        root.path(),
        &ws,
        &["release", "--flatten", out2.to_str().unwrap()],
    );
    assert!(
        result.status.success(),
        "release without a recorded manifest path failed: {}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(out2.join(".cim.yml").is_file());
}

/// Commit everything in `dir` as a fresh git repository.
fn git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", "init"]);
}

#[test]
fn test_release_flatten_keeps_the_priority_of_layered_fragment_gits() {
    // Each level marks its own fragment git; the derived one wins for app.
    let root = tempfile::tempdir().expect("tempdir");
    let src = root.path().join("manifests");
    let base = r#"
gits:
  - name: build
    url: https://example.com/build.git
    commit: main
    fragments: true
  - name: app
    url: https://example.com/app.git
    commit: main
  - name: lib
    url: https://example.com/lib.git
    commit: main
"#;
    let derived = r#"
extends: base
gits:
  - name: build-own
    url: https://example.com/build-own.git
    commit: main
    fragments: true
"#;
    write(&src.join("targets/base/sdk.yml"), base);
    write(&src.join("targets/derived/sdk.yml"), derived);

    let ws = root.path().join("ws");
    write(&ws.join("sdk.yml"), derived);
    write(&ws.join(".cim/target-overlays/base-sdk.yml"), base);
    write(
        &ws.join(".workspace"),
        &format!(
            "workspace_version: \"1\"\ncreated_at: \"0\"\nconfig_file: sdk.yml\n\
             target: derived\ntarget_version: latest\nconfig_sha256: \"x\"\n\
             mirror_path: /nonexistent\ncim_version: \"0\"\ncim_sha256: \"x\"\n\
             cim_commit: \"x\"\nconfig_source_dir: \"{}\"\n",
            src.display()
        ),
    );
    write(&ws.join("build/app.mk"), "app-build:\n\t@echo base\n");
    write(&ws.join("build/lib.mk"), "lib-build:\n\t@echo base\n");
    write(&ws.join("build-own/app.mk"), "app-build:\n\t@echo own\n");
    for name in ["build", "build-own", "app", "lib"] {
        git_repo(&ws.join(name));
    }

    let out = root.path().join("release");
    let result = cim_in(
        root.path(),
        &ws,
        &["release", "--flatten", out.to_str().unwrap()],
    );
    assert!(
        result.status.success(),
        "release failed: {}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );

    // The fragment gits are gone; build_folder: lists the folders in use
    // with the winning one last, and only the fragments in use ship.
    let config = dsdk_cli::config::load_config(out.join("sdk.yml")).expect("loads");
    let names: Vec<_> = config.gits.iter().map(|g| g.name.as_str()).collect();
    assert_eq!(names, vec!["app", "lib"]);
    assert_eq!(
        config.build_folder,
        Some(vec!["build".to_string(), "build-own".to_string()])
    );
    assert!(out.join("build-own/app.mk").is_file());
    assert!(out.join("build/lib.mk").is_file());
    assert!(
        !out.join("build/app.mk").exists(),
        "shadowed fragment shipped"
    );

    // A workspace from the release finds the derived fragment for app even
    // when a stale base fragment sits next to it.
    let ws2 = root.path().join("ws2");
    std::fs::copy(out.join("sdk.yml"), {
        std::fs::create_dir_all(&ws2).unwrap();
        ws2.join("sdk.yml")
    })
    .unwrap();
    for rel in ["build-own/app.mk", "build/lib.mk"] {
        write(
            &ws2.join(rel),
            &std::fs::read_to_string(out.join(rel)).unwrap(),
        );
    }
    write(&ws2.join("build/app.mk"), "app-build:\n\t@echo stale\n");
    write(
        &ws2.join(".workspace"),
        "workspace_version: \"1\"\ncreated_at: \"0\"\nconfig_file: sdk.yml\n\
         target: derived\ntarget_version: latest\nconfig_sha256: \"x\"\n\
         mirror_path: /nonexistent\ncim_version: \"0\"\ncim_sha256: \"x\"\n\
         cim_commit: \"x\"\n",
    );
    let result = cim_in(root.path(), &ws2, &["makefile"]);
    assert!(
        result.status.success(),
        "makefile failed: {}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    let makefile = std::fs::read_to_string(ws2.join("Makefile")).expect("Makefile");
    assert!(
        makefile.contains("-include build-own/app.mk"),
        "{}",
        makefile
    );
    assert!(makefile.contains("-include build/lib.mk"), "{}", makefile);
    assert!(!makefile.contains("-include build/app.mk"), "{}", makefile);
}
