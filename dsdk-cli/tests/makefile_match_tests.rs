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

//! `cim makefile` must apply the `--match` pattern stored by `cim init`.

#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) {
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
        .expect("failed to run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn make_repo(root: &Path, name: &str) {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-q", "-b", "main"]);
    fs::write(dir.join("README"), name).unwrap();
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "init"]);
}

fn cim(root: &Path, cwd: &Path, args: &[&str]) -> Output {
    let home = root.join("home");
    Command::new(env!("CARGO_BIN_EXE_cim"))
        .args(args)
        .current_dir(cwd)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("failed to run cim")
}

fn cim_ok(root: &Path, cwd: &Path, args: &[&str]) {
    let out = cim(root, cwd, args);
    assert!(
        out.status.success(),
        "cim {:?} failed\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn makefile_applies_stored_match_pattern() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("home")).unwrap();
    make_repo(root, "keep");
    make_repo(root, "other");

    let wt = root.join("manifest-wt");
    let target_dir = wt.join("targets").join("demo");
    fs::create_dir_all(&target_dir).unwrap();
    git(&wt, &["init", "-q", "-b", "main"]);
    let sdk = format!(
        "gits:\n  - name: keep\n    url: file://{keep}\n    commit: main\n  \
         - name: other\n    url: file://{other}\n    commit: main\n\
         install:\n  - name: other-deps\n    depends_on_gits:\n      - other\n    \
         commands: |\n      @echo other-deps\n\
         envsetup:\n  depends_on:\n    - install-other-deps\n",
        keep = root.join("keep").display(),
        other = root.join("other").display(),
    );
    fs::write(target_dir.join("sdk.yml"), sdk).unwrap();
    git(&wt, &["add", "."]);
    git(&wt, &["commit", "-q", "-m", "manifest"]);
    git(
        root,
        &["clone", "-q", "--bare", "manifest-wt", "manifest.git"],
    );

    let source = format!("file://{}", root.join("manifest.git").display());
    let ws = root.join("ws");
    let ws_str = ws.to_string_lossy().to_string();
    cim_ok(
        root,
        root,
        &[
            "init",
            "-t",
            "demo",
            "-s",
            &source,
            "-w",
            &ws_str,
            "--no-mirror",
            "--match",
            "^keep$",
        ],
    );
    assert!(!ws.join("other").exists(), "other should not be cloned");

    cim_ok(root, &ws, &["makefile"]);
    let makefile = fs::read_to_string(ws.join("Makefile")).unwrap();
    assert!(
        !makefile.contains("install-other-deps"),
        "pruned install step still in Makefile:\n{makefile}"
    );

    let make = Command::new("make")
        .args(["-n", "sdk-envsetup"])
        .current_dir(&ws)
        .output()
        .expect("failed to run make");
    assert!(
        make.status.success(),
        "make -n sdk-envsetup failed: {}",
        String::from_utf8_lossy(&make.stderr)
    );
}
