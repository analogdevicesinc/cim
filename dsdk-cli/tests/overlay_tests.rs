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

//! Integration tests for the extends:/overlay: merge engine (dsdk_cli::overlay).
//!
//! Merge model: a derived target's own sdk.yml may freely define brand-new
//! gits/toolchains/copy_files/install entries of its own, merged with the
//! base's list by concatenation. sdk.yml's own `overlay:` key only ever
//! contains remove:/modify: (no add: -- new entries always live directly in
//! sdk.yml). Merge order per section is: remove (from the base) -> combine
//! (base-after-removal + this target's own entries) -> modify (on the
//! combined result).

mod common;

use common::{create_complex_sdk_config, create_minimal_sdk_config};
use dsdk_cli::config::{
    CopyFileConfig, ExtendsConfig, GitConfig, InstallConfig, MakefileInclude,
    MakefileIncludeConfig, SdkTarget, ToolchainConfig,
};
use dsdk_cli::overlay::{
    apply_overlay, compute_owned_entries, dropped_fragment_git_warning, merge_copy_files,
    merge_gits, merge_install, merge_toolchains, merge_variables, validate_dependencies,
    validate_inherit_usage, CopyFilePatch, CopyFilesOverlay, GitPatch, GitsOverlay, InstallOverlay,
    InstallPatch, OverlayConfig, ToolchainPatch, ToolchainsOverlay, VariablesOverlay,
};
use std::collections::{BTreeMap, HashMap};

fn new_git(name: &str, url: &str, commit: &str) -> GitConfig {
    GitConfig {
        name: name.to_string(),
        url: url.to_string(),
        commit: commit.to_string(),
        ..Default::default()
    }
}

fn new_toolchain(name: &str) -> ToolchainConfig {
    ToolchainConfig {
        name: Some(name.to_string()),
        url: "https://example.com/downloads".to_string(),
        destination: "toolchains/test".to_string(),
        strip_components: None,
        os: None,
        arch: None,
        sha256: None,
        mirror_destination: None,
        environment: None,
        post_install_commands: None,
        headers: None,
        basic_auth: None,
    }
}

fn new_install(name: &str, depends_on: Option<Vec<&str>>) -> InstallConfig {
    new_install_with_gits(name, depends_on, None)
}

fn new_install_with_gits(
    name: &str,
    depends_on: Option<Vec<&str>>,
    depends_on_gits: Option<Vec<&str>>,
) -> InstallConfig {
    InstallConfig {
        name: name.to_string(),
        depends_on: depends_on.map(|v| v.into_iter().map(String::from).collect()),
        sentinel: None,
        commands: None,
        depends_on_gits: depends_on_gits.map(|v| v.into_iter().map(String::from).collect()),
        os: None,
    }
}

fn new_copy_file(dest: &str) -> CopyFileConfig {
    CopyFileConfig {
        source: format!("https://example.com/{}", dest),
        dest: dest.to_string(),
        cache: None,
        sha256: None,
        post_data: None,
        symlink: None,
        headers: None,
        basic_auth: None,
        os: None,
    }
}

// ---------------------------------------------------------------------
// gits: merge tests
// ---------------------------------------------------------------------

#[test]
fn test_merge_gits_own_entries_are_concatenated_with_base() {
    let base = create_complex_sdk_config().gits;
    let own = vec![new_git(
        "drone-camera",
        "https://example.com/camera.git",
        "main",
    )];

    let merged = merge_gits(base, own, None).expect("merge should succeed");
    assert_eq!(merged.len(), 4);
    assert!(merged.iter().any(|g| g.name == "drone-camera"));
}

#[test]
fn test_merge_gits_own_entry_colliding_with_base_errors() {
    let base = create_complex_sdk_config().gits;
    let own = vec![new_git("middleware", "https://example.com/dup.git", "main")];

    let err = merge_gits(base, own, None).unwrap_err();
    assert!(err.contains("middleware"));
    assert!(err.contains("already exists"));
    assert!(err.contains("rename"));
}

#[test]
fn test_dropped_fragment_git_is_warned_about_unless_another_one_remains() {
    let git = |name: &str, marked: bool| GitConfig {
        fragments: marked.then_some(true),
        ..new_git(name, "https://example.com/x.git", "main")
    };
    let base = vec!["build".to_string()];

    // keep:/remove: dropped the base's `build` and nothing replaced it.
    let merged = vec![git("linux", false)];
    let warning = dropped_fragment_git_warning(&base, &merged, &None).expect("warning");
    assert!(warning.contains("'build'"), "{warning}");

    // `build` is still there, or the target brought a marked git of its own.
    assert!(dropped_fragment_git_warning(&base, &[git("build", false)], &None).is_none());
    assert!(dropped_fragment_git_warning(&base, &[git("own", true)], &None).is_none());
    // A base without a fragment git has nothing to lose.
    assert!(dropped_fragment_git_warning(&[], &merged, &None).is_none());
}

#[test]
fn test_merge_gits_overlay_remove() {
    let base = create_complex_sdk_config().gits;
    let overlay = GitsOverlay {
        remove: vec!["application".to_string()],
        keep: None,
        modify: vec![],
    };

    let merged = merge_gits(base, vec![], Some(&overlay)).expect("merge should succeed");
    assert_eq!(merged.len(), 2);
    assert!(!merged.iter().any(|g| g.name == "application"));
}

#[test]
fn test_merge_gits_overlay_modify_overrides_only_patched_fields() {
    let base = create_complex_sdk_config().gits;
    let overlay = GitsOverlay {
        remove: vec![],
        keep: None,
        modify: vec![GitPatch {
            name: "middleware".to_string(),
            url: None,
            commit: Some("v2.0.0".to_string()),
            build_depends_on: None,
            git_depends_on: None,
            build: None,
            documentation_dir: None,
            python_deps: None,
            group: None,
            fragments: None,
        }],
    };

    let merged = merge_gits(base, vec![], Some(&overlay)).expect("merge should succeed");
    let middleware = merged.iter().find(|g| g.name == "middleware").unwrap();
    assert_eq!(middleware.commit, "v2.0.0");
    // Unpatched fields preserved
    assert_eq!(middleware.url, "https://github.com/example/middleware.git");
    assert_eq!(
        middleware.build_depends_on,
        Some(vec!["base-lib".to_string()])
    );
}

#[test]
fn test_merge_gits_overlay_modify_can_target_own_new_entry() {
    let base = create_complex_sdk_config().gits;
    let own = vec![new_git(
        "drone-camera",
        "https://example.com/camera.git",
        "main",
    )];
    let overlay = GitsOverlay {
        remove: vec![],
        keep: None,
        modify: vec![GitPatch {
            name: "drone-camera".to_string(),
            url: None,
            commit: Some("v1.2.3".to_string()),
            build_depends_on: None,
            git_depends_on: None,
            build: None,
            documentation_dir: None,
            python_deps: None,
            group: None,
            fragments: None,
        }],
    };

    let merged = merge_gits(base, own, Some(&overlay)).expect("merge should succeed");
    let camera = merged.iter().find(|g| g.name == "drone-camera").unwrap();
    assert_eq!(camera.commit, "v1.2.3");
}

#[test]
fn test_merge_gits_overlay_remove_missing_errors() {
    let base = create_complex_sdk_config().gits;
    let overlay = GitsOverlay {
        remove: vec!["does-not-exist".to_string()],
        keep: None,
        modify: vec![],
    };

    let err = merge_gits(base, vec![], Some(&overlay)).unwrap_err();
    assert!(err.contains("does-not-exist"));
    assert!(err.contains("not found in base"));
}

#[test]
fn test_merge_gits_overlay_modify_missing_errors() {
    let base = create_complex_sdk_config().gits;
    let overlay = GitsOverlay {
        remove: vec![],
        keep: None,
        modify: vec![GitPatch {
            name: "does-not-exist".to_string(),
            url: None,
            commit: Some("v2.0.0".to_string()),
            build_depends_on: None,
            git_depends_on: None,
            build: None,
            documentation_dir: None,
            python_deps: None,
            group: None,
            fragments: None,
        }],
    };

    let err = merge_gits(base, vec![], Some(&overlay)).unwrap_err();
    assert!(err.contains("does-not-exist"));
}

#[test]
fn test_merge_gits_remove_then_own_redefine_allows_replacement() {
    // Removing a base entry and then defining a new sdk.yml entry with the
    // same name (but different data) should succeed, since remove is
    // applied to the base before combining with this target's own entries.
    let base = create_complex_sdk_config().gits;
    let own = vec![new_git(
        "middleware",
        "https://example.com/replaced.git",
        "main",
    )];
    let overlay = GitsOverlay {
        remove: vec!["middleware".to_string()],
        keep: None,
        modify: vec![],
    };

    let merged = merge_gits(base, own, Some(&overlay)).expect("merge should succeed");
    let middleware = merged.iter().find(|g| g.name == "middleware").unwrap();
    assert_eq!(middleware.url, "https://example.com/replaced.git");
}

#[test]
fn test_merge_gits_none_overlay_and_no_own_is_noop() {
    let base = create_complex_sdk_config().gits;
    let base_len = base.len();
    let merged = merge_gits(base, vec![], None).expect("merge should succeed");
    assert_eq!(merged.len(), base_len);
}

// ---------------------------------------------------------------------
// toolchains: merge tests
// ---------------------------------------------------------------------

#[test]
fn test_merge_toolchains_own_remove_modify() {
    let base = Some(vec![new_toolchain("a"), new_toolchain("b")]);
    let own = Some(vec![new_toolchain("c")]);
    let overlay = ToolchainsOverlay {
        remove: vec!["a".to_string()],
        keep: None,
        modify: vec![ToolchainPatch {
            name: "b".to_string(),
            url: None,
            destination: Some("toolchains/patched".to_string()),
            strip_components: None,
            os: None,
            arch: None,
            sha256: None,
            mirror_destination: None,
            environment: None,
            post_install_commands: None,
            headers: Some(BTreeMap::from([(
                "Authorization".to_string(),
                "Bearer $TEST_TOOLCHAIN_TOKEN".to_string(),
            )])),
            basic_auth: None,
        }],
    };

    let merged = merge_toolchains(base, own, Some(&overlay))
        .expect("merge should succeed")
        .unwrap();
    assert_eq!(merged.len(), 2);
    assert!(!merged.iter().any(|t| t.get_name() == "a"));
    assert!(merged.iter().any(|t| t.get_name() == "c"));
    let patched = merged.iter().find(|t| t.get_name() == "b").unwrap();
    assert_eq!(patched.destination, "toolchains/patched");
    assert_eq!(
        patched.headers,
        Some(BTreeMap::from([(
            "Authorization".to_string(),
            "Bearer $TEST_TOOLCHAIN_TOKEN".to_string(),
        )]))
    );
}

#[test]
fn test_merge_toolchains_own_collision_with_base_errors() {
    let base = Some(vec![new_toolchain("a")]);
    let own = Some(vec![new_toolchain("a")]);

    let err = merge_toolchains(base, own, None).unwrap_err();
    assert!(err.contains('a'));
    assert!(err.contains("already exists"));
}

// ---------------------------------------------------------------------
// install: merge tests
// ---------------------------------------------------------------------

#[test]
fn test_merge_install_own_remove_modify() {
    let base = Some(vec![new_install("a", None), new_install("b", None)]);
    let own = Some(vec![new_install("c", Some(vec!["b"]))]);
    let overlay = InstallOverlay {
        remove: vec!["a".to_string()],
        keep: None,
        modify: vec![InstallPatch {
            name: "b".to_string(),
            depends_on: None,
            sentinel: Some(true),
            commands: None,
            os: None,
        }],
    };

    let merged = merge_install(base, own, Some(&overlay))
        .expect("merge should succeed")
        .unwrap();
    assert_eq!(merged.len(), 2);
    let b = merged.iter().find(|i| i.name == "b").unwrap();
    assert_eq!(b.sentinel, Some(true));
    assert_eq!(b.sentinel_path().as_deref(), Some(".cim/b-installed"));
    let c = merged.iter().find(|i| i.name == "c").unwrap();
    assert_eq!(c.depends_on, Some(vec!["b".to_string()]));
}

// ---------------------------------------------------------------------
// copy_files: merge tests (keyed by dest)
// ---------------------------------------------------------------------

#[test]
fn test_merge_copy_files_own_remove_modify() {
    let base = Some(vec![
        new_copy_file("patches/a.patch"),
        new_copy_file("patches/b.patch"),
    ]);
    let own = Some(vec![new_copy_file("patches/c.patch")]);
    let overlay = CopyFilesOverlay {
        remove: vec!["patches/a.patch".to_string()],
        keep: None,
        modify: vec![CopyFilePatch {
            dest: "patches/b.patch".to_string(),
            source: Some("https://example.com/new-b".to_string()),
            cache: Some(true),
            sha256: None,
            post_data: None,
            symlink: None,
            headers: None,
            basic_auth: None,
            os: None,
        }],
    };

    let merged = merge_copy_files(base, own, Some(&overlay))
        .expect("merge should succeed")
        .unwrap();
    assert_eq!(merged.len(), 2);
    assert!(!merged.iter().any(|c| c.dest == "patches/a.patch"));
    let b = merged.iter().find(|c| c.dest == "patches/b.patch").unwrap();
    assert_eq!(b.source, "https://example.com/new-b");
    assert_eq!(b.cache, Some(true));
}

#[test]
fn test_merge_copy_files_remove_missing_errors() {
    let base = Some(vec![new_copy_file("patches/a.patch")]);
    let overlay = CopyFilesOverlay {
        remove: vec!["patches/missing.patch".to_string()],
        keep: None,
        modify: vec![],
    };

    let err = merge_copy_files(base, None, Some(&overlay)).unwrap_err();
    assert!(err.contains("patches/missing.patch"));
}

// ---------------------------------------------------------------------
// variables: merge tests
// ---------------------------------------------------------------------

#[test]
fn test_merge_variables_set_and_remove() {
    let mut base = HashMap::new();
    base.insert("ZEPHYR_BOARD".to_string(), "board-a".to_string());
    base.insert("KEEP_ME".to_string(), "value".to_string());

    let mut set = HashMap::new();
    set.insert("ZEPHYR_BOARD".to_string(), "board-b".to_string());
    set.insert("NEW_VAR".to_string(), "new-value".to_string());

    let overlay = VariablesOverlay {
        set,
        remove: vec!["KEEP_ME".to_string()],
        keep: None,
    };

    let merged = merge_variables(Some(base), None, Some(&overlay))
        .expect("merge should succeed")
        .unwrap();
    assert_eq!(merged.get("ZEPHYR_BOARD"), Some(&"board-b".to_string()));
    assert_eq!(merged.get("NEW_VAR"), Some(&"new-value".to_string()));
    assert!(!merged.contains_key("KEEP_ME"));
}

#[test]
fn test_merge_variables_own_upserts_base() {
    let mut base = HashMap::new();
    base.insert("ZEPHYR_BOARD".to_string(), "board-a".to_string());

    let mut own = HashMap::new();
    own.insert("ZEPHYR_BOARD".to_string(), "board-own".to_string());
    own.insert("OWN_VAR".to_string(), "own-value".to_string());

    let merged = merge_variables(Some(base), Some(own), None)
        .expect("merge should succeed")
        .unwrap();
    assert_eq!(merged.get("ZEPHYR_BOARD"), Some(&"board-own".to_string()));
    assert_eq!(merged.get("OWN_VAR"), Some(&"own-value".to_string()));
}

#[test]
fn test_merge_variables_remove_missing_errors() {
    let overlay = VariablesOverlay {
        set: HashMap::new(),
        remove: vec!["DOES_NOT_EXIST".to_string()],
        keep: None,
    };

    let err = merge_variables(None, None, Some(&overlay)).unwrap_err();
    assert!(err.contains("DOES_NOT_EXIST"));
}

// ---------------------------------------------------------------------
// apply_overlay: full SdkConfig merge tests
// ---------------------------------------------------------------------

#[test]
fn test_apply_overlay_merges_own_entries_and_overrides_scalars() {
    let base = create_complex_sdk_config();
    let mut derived = create_minimal_sdk_config();
    derived.build_folder = Some(vec!["custom-build".to_string()]);
    derived.gits = vec![new_git(
        "drone-camera",
        "https://example.com/camera.git",
        "main",
    )];

    let overlay = OverlayConfig {
        gits: Some(GitsOverlay {
            remove: vec!["application".to_string()],
            keep: None,
            modify: vec![],
        }),
        toolchains: None,
        install: None,
        copy_files: None,
        variables: None,
        ..Default::default()
    };

    let merged = apply_overlay(base, derived, &overlay).expect("apply_overlay should succeed");
    assert_eq!(merged.gits.len(), 3);
    assert!(merged.gits.iter().any(|g| g.name == "drone-camera"));
    assert!(!merged.gits.iter().any(|g| g.name == "application"));
    assert_eq!(merged.build_folder, Some(vec!["custom-build".to_string()]));
    assert!(merged.extends.is_none());
}

#[test]
fn test_apply_overlay_own_collision_with_base_errors() {
    let base = create_complex_sdk_config();
    let mut derived = create_minimal_sdk_config();
    derived.gits = vec![new_git("middleware", "https://example.com/x.git", "main")];

    let err = apply_overlay(base, derived, &OverlayConfig::default()).unwrap_err();
    assert!(err.contains("middleware"));
    assert!(err.contains("already exists"));
}

#[test]
fn test_apply_overlay_missing_overlay_is_noop_on_lists() {
    let base = create_complex_sdk_config();
    let derived = create_minimal_sdk_config();
    let base_len = base.gits.len();

    let merged = apply_overlay(base, derived, &OverlayConfig::default())
        .expect("apply_overlay should succeed");
    assert_eq!(merged.gits.len(), base_len);
}

// ---------------------------------------------------------------------
// apply_overlay: makefile_include without INHERIT is still merged
// additively (transitional, with a warning)
// ---------------------------------------------------------------------

#[test]
fn test_apply_overlay_merges_makefile_include_files_and_exclude() {
    let mut base = create_complex_sdk_config();
    base.makefile_include = Some(MakefileInclude::Structured(MakefileIncludeConfig {
        files: vec!["include base.mk".to_string()],
        exclude: vec!["qemu".to_string()],
    }));
    let mut derived = create_minimal_sdk_config();
    derived.makefile_include = Some(MakefileInclude::Structured(MakefileIncludeConfig {
        files: vec!["include team-a.mk".to_string()],
        exclude: vec!["trusted-services".to_string()],
    }));

    let merged = apply_overlay(base, derived, &OverlayConfig::default())
        .expect("apply_overlay should succeed");
    let mi = merged.makefile_include.expect("makefile_include missing");
    assert_eq!(
        mi.files(),
        &[
            "include base.mk".to_string(),
            "include team-a.mk".to_string()
        ]
    );
    assert_eq!(
        mi.exclude(),
        &["qemu".to_string(), "trusted-services".to_string()]
    );
}

#[test]
fn test_apply_overlay_makefile_include_dedups_repeated_entries() {
    let mut base = create_complex_sdk_config();
    base.makefile_include = Some(MakefileInclude::Structured(MakefileIncludeConfig {
        files: vec!["include shared.mk".to_string()],
        exclude: vec!["qemu".to_string()],
    }));
    let mut derived = create_minimal_sdk_config();
    derived.makefile_include = Some(MakefileInclude::Structured(MakefileIncludeConfig {
        files: vec!["include shared.mk".to_string()],
        exclude: vec!["qemu".to_string()],
    }));

    let merged = apply_overlay(base, derived, &OverlayConfig::default())
        .expect("apply_overlay should succeed");
    let mi = merged.makefile_include.expect("makefile_include missing");
    assert_eq!(mi.files(), &["include shared.mk".to_string()]);
    assert_eq!(mi.exclude(), &["qemu".to_string()]);
}

#[test]
fn test_apply_overlay_makefile_include_one_sided_is_preserved() {
    let mut base = create_complex_sdk_config();
    base.makefile_include = Some(MakefileInclude::Legacy(vec!["include base.mk".to_string()]));
    let derived = create_minimal_sdk_config();

    let merged = apply_overlay(base, derived, &OverlayConfig::default())
        .expect("apply_overlay should succeed");
    let mi = merged.makefile_include.expect("makefile_include missing");
    assert_eq!(mi.files(), &["include base.mk".to_string()]);
    assert!(mi.exclude().is_empty());
}

fn structured_include(files: &[&str], exclude: &[&str]) -> Option<MakefileInclude> {
    Some(MakefileInclude::Structured(MakefileIncludeConfig {
        files: strings(files),
        exclude: strings(exclude),
    }))
}

#[test]
fn test_makefile_include_inherit_places_base_entries_where_marked() {
    let mut base = create_complex_sdk_config();
    base.makefile_include = structured_include(&["include base.mk"], &["qemu"]);
    let mut derived = create_minimal_sdk_config();
    derived.makefile_include = structured_include(
        &["include first.mk", "${{ INHERIT }}", "include last.mk"],
        &["${{ INHERIT }}", "other"],
    );
    let merged = apply_overlay(base, derived, &OverlayConfig::default())
        .expect("apply_overlay should succeed");
    let mi = merged.makefile_include.expect("makefile_include missing");
    assert_eq!(
        mi.files(),
        &strings(&["include first.mk", "include base.mk", "include last.mk"])[..]
    );
    assert_eq!(mi.exclude(), &strings(&["qemu", "other"])[..]);
}

#[test]
fn test_makefile_include_inherit_only_in_files_drops_base_exclude() {
    // With the marker present the derived value is explicit: leaving it out
    // of exclude: un-excludes what the base excluded.
    let mut base = create_complex_sdk_config();
    base.makefile_include = structured_include(&["include base.mk"], &["qemu"]);
    let mut derived = create_minimal_sdk_config();
    derived.makefile_include = structured_include(&["${{ INHERIT }}", "include own.mk"], &[]);
    let merged = apply_overlay(base, derived, &OverlayConfig::default())
        .expect("apply_overlay should succeed");
    let mi = merged.makefile_include.expect("makefile_include missing");
    assert_eq!(
        mi.files(),
        &strings(&["include base.mk", "include own.mk"])[..]
    );
    assert!(mi.exclude().is_empty());
}

#[test]
fn test_makefile_include_inherit_works_in_legacy_list_form() {
    let mut base = create_complex_sdk_config();
    base.makefile_include = Some(MakefileInclude::Legacy(strings(&["include base.mk"])));
    let mut derived = create_minimal_sdk_config();
    derived.makefile_include = Some(MakefileInclude::Legacy(strings(&[
        "include own.mk",
        "${{ INHERIT }}",
    ])));
    let merged = apply_overlay(base, derived, &OverlayConfig::default())
        .expect("apply_overlay should succeed");
    let mi = merged.makefile_include.expect("makefile_include missing");
    assert_eq!(
        mi.files(),
        &strings(&["include own.mk", "include base.mk"])[..]
    );
}

#[test]
fn test_makefile_include_inherit_embedded_is_an_error() {
    let mut base = create_complex_sdk_config();
    base.makefile_include = structured_include(&["include base.mk"], &[]);
    let mut derived = create_minimal_sdk_config();
    derived.makefile_include = structured_include(&["include ${{ INHERIT }}.mk"], &[]);
    let err = apply_overlay(base, derived, &OverlayConfig::default())
        .expect_err("embedded marker should fail");
    assert!(err.contains("makefile_include: files"), "{}", err);
}

#[test]
fn test_makefile_include_inherit_without_extends_is_rejected() {
    let mut config = create_minimal_sdk_config();
    config.makefile_include = structured_include(&["${{ INHERIT }}"], &[]);
    let err = validate_inherit_usage(&config).expect_err("no base to inherit from");
    assert!(err.contains("makefile_include"), "{}", err);
}

// ---------------------------------------------------------------------
// apply_overlay: phase targets replace the base's as a whole, and inherited
// references to install steps removed by the overlay are stripped
// ---------------------------------------------------------------------

fn envsetup(commands: &[&str], depends_on: &[&str]) -> Option<SdkTarget> {
    Some(SdkTarget::CommandsWithDeps {
        commands: commands.iter().map(|s| s.to_string()).collect(),
        depends_on: Some(depends_on.iter().map(|s| s.to_string()).collect()),
    })
}

fn remove_install(names: &[&str]) -> OverlayConfig {
    OverlayConfig {
        install: Some(InstallOverlay {
            remove: names.iter().map(|s| s.to_string()).collect(),
            keep: None,
            modify: vec![],
        }),
        ..Default::default()
    }
}

fn base_with_setup_steps() -> dsdk_cli::config::SdkConfig {
    let mut base = create_minimal_sdk_config();
    base.install = Some(vec![
        new_install("step-a", None),
        new_install("step-b", None),
        new_install("step-c", None),
    ]);
    base.envsetup = envsetup(&[], &["install-step-a", "install-step-b", "install-step-c"]);
    base
}

fn deps(target: &Option<SdkTarget>) -> Vec<String> {
    target
        .as_ref()
        .and_then(|t| t.depends_on())
        .unwrap_or_default()
        .to_vec()
}

#[test]
fn test_apply_overlay_inherited_envsetup_drops_removed_install_step() {
    let derived = create_minimal_sdk_config();
    let merged = apply_overlay(
        base_with_setup_steps(),
        derived,
        &remove_install(&["step-b"]),
    )
    .expect("apply_overlay should succeed");
    assert_eq!(
        deps(&merged.envsetup),
        vec!["install-step-a", "install-step-c"]
    );
}

#[test]
fn test_apply_overlay_envsetup_keeps_ref_to_redefined_install_step() {
    let mut derived = create_minimal_sdk_config();
    derived.install = Some(vec![new_install("step-b", None)]);
    let merged = apply_overlay(
        base_with_setup_steps(),
        derived,
        &remove_install(&["step-b"]),
    )
    .expect("apply_overlay should succeed");
    assert_eq!(
        deps(&merged.envsetup),
        vec!["install-step-a", "install-step-b", "install-step-c"]
    );
}

#[test]
fn test_apply_overlay_envsetup_without_marker_joins_and_dedups_depends_on() {
    // Transitional: without ${{ INHERIT }}, envsetup: keeps the merge of
    // earlier releases. A derived target that still repeats the base's list
    // gets the same result as one that only lists its own steps.
    let mut derived = create_minimal_sdk_config();
    derived.install = Some(vec![new_install("step-own", None)]);
    derived.envsetup = envsetup(
        &[],
        &["install-step-a", "install-step-c", "install-step-own"],
    );
    let merged = apply_overlay(
        base_with_setup_steps(),
        derived,
        &remove_install(&["step-b"]),
    )
    .expect("apply_overlay should succeed");
    assert_eq!(
        deps(&merged.envsetup),
        vec!["install-step-a", "install-step-c", "install-step-own"]
    );
}

#[test]
fn test_apply_overlay_envsetup_without_marker_own_commands_keep_base_deps() {
    let mut base = base_with_setup_steps();
    base.envsetup = envsetup(&["@echo base"], &["install-step-a"]);
    let mut derived = create_minimal_sdk_config();
    derived.envsetup = Some(SdkTarget::Commands(vec!["@echo derived".to_string()]));
    let merged = apply_overlay(base, derived, &OverlayConfig::default())
        .expect("apply_overlay should succeed");
    let setup = merged.envsetup.expect("envsetup missing");
    assert_eq!(setup.commands(), &["@echo derived".to_string()]);
    assert_eq!(
        setup.depends_on(),
        Some(&["install-step-a".to_string()][..])
    );
}

#[test]
fn test_apply_overlay_envsetup_without_marker_depends_only_keeps_base_commands() {
    let mut base = base_with_setup_steps();
    base.envsetup = envsetup(&["@echo base"], &["install-step-a"]);
    let mut derived = create_minimal_sdk_config();
    derived.install = Some(vec![new_install("step-own", None)]);
    derived.envsetup = envsetup(&[], &["install-step-own"]);
    let merged = apply_overlay(base, derived, &OverlayConfig::default())
        .expect("apply_overlay should succeed");
    let setup = merged.envsetup.expect("envsetup missing");
    assert_eq!(setup.commands(), &["@echo base".to_string()]);
    assert_eq!(
        deps(&Some(setup)),
        vec!["install-step-a", "install-step-own"]
    );
}

#[test]
fn test_apply_overlay_envsetup_marker_in_depends_on_drops_base_commands() {
    // Once the marker is used anywhere in envsetup:, the phase-target rule
    // applies: commands: and depends_on: are replaced independently.
    let mut base = base_with_setup_steps();
    base.envsetup = envsetup(&["@echo base"], &["install-step-a"]);
    let mut derived = create_minimal_sdk_config();
    derived.install = Some(vec![new_install("step-own", None)]);
    derived.envsetup = envsetup(&[], &["${{ INHERIT }}", "install-step-own"]);
    let merged = apply_overlay(base, derived, &OverlayConfig::default())
        .expect("apply_overlay should succeed");
    let setup = merged.envsetup.expect("envsetup missing");
    assert!(setup.commands().is_empty());
    assert_eq!(
        deps(&Some(setup)),
        vec!["install-step-a", "install-step-own"]
    );
}

#[test]
fn test_apply_overlay_envsetup_marker_in_commands_drops_base_deps() {
    let mut base = base_with_setup_steps();
    base.envsetup = envsetup(&["@echo base"], &["install-step-a"]);
    let mut derived = create_minimal_sdk_config();
    derived.envsetup = Some(SdkTarget::Commands(vec![
        "${{ INHERIT }}".to_string(),
        "@echo derived".to_string(),
    ]));
    let merged = apply_overlay(base, derived, &OverlayConfig::default())
        .expect("apply_overlay should succeed");
    let setup = merged.envsetup.expect("envsetup missing");
    assert_eq!(
        setup.commands(),
        &["@echo base".to_string(), "@echo derived".to_string()]
    );
    assert!(setup.depends_on().is_none());
}

// ---------------------------------------------------------------------
// apply_overlay: ${{ INHERIT }} includes the base's commands/depends_on
// ---------------------------------------------------------------------

fn phase(commands: &[&str], depends_on: &[&str]) -> Option<SdkTarget> {
    if depends_on.is_empty() {
        Some(SdkTarget::Commands(
            commands.iter().map(|s| s.to_string()).collect(),
        ))
    } else {
        envsetup(commands, depends_on)
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn test_inherit_in_commands_wraps_base_commands() {
    let mut base = create_minimal_sdk_config();
    base.build = phase(&["make all", "make install"], &["sdk-envsetup"]);
    let mut derived = create_minimal_sdk_config();
    derived.build = phase(&["echo pre", "${{ INHERIT }}", "echo post"], &[]);
    let merged = apply_overlay(base, derived, &OverlayConfig::default())
        .expect("apply_overlay should succeed");
    let build = merged.build.expect("build missing");
    assert_eq!(
        build.commands(),
        &strings(&["echo pre", "make all", "make install", "echo post"])[..]
    );
    // depends_on is a separate list: no marker there, so base's is dropped.
    assert!(build.depends_on().is_none());
}

#[test]
fn test_inherit_in_depends_on_keeps_base_deps_and_adds_own() {
    let mut base = base_with_setup_steps();
    base.envsetup = envsetup(&["@echo base"], &["install-step-a", "install-step-b"]);
    let mut derived = create_minimal_sdk_config();
    derived.install = Some(vec![new_install("step-own", None)]);
    derived.envsetup = envsetup(
        &["${{ INHERIT }}"],
        &["${{ INHERIT }}", "install-step-own", "install-step-a"],
    );
    let merged = apply_overlay(base, derived, &OverlayConfig::default())
        .expect("apply_overlay should succeed");
    let setup = merged.envsetup.expect("envsetup missing");
    assert_eq!(setup.commands(), &["@echo base".to_string()]);
    // Duplicates are skipped, base entries come first.
    assert_eq!(
        deps(&Some(setup)),
        vec!["install-step-a", "install-step-b", "install-step-own"]
    );
}

#[test]
fn test_inherit_works_for_every_phase_target() {
    let mut base = create_minimal_sdk_config();
    base.envsetup = phase(&["base"], &[]);
    base.build = phase(&["base"], &[]);
    base.test = phase(&["base"], &[]);
    base.clean = phase(&["base"], &[]);
    base.flash = phase(&["base"], &[]);
    base.help = phase(&["base"], &[]);
    let mut derived = create_minimal_sdk_config();
    derived.envsetup = phase(&["${{ INHERIT }}", "own"], &[]);
    derived.build = phase(&["${{ INHERIT }}", "own"], &[]);
    derived.test = phase(&["${{ INHERIT }}", "own"], &[]);
    derived.clean = phase(&["${{ INHERIT }}", "own"], &[]);
    derived.flash = phase(&["${{ INHERIT }}", "own"], &[]);
    derived.help = phase(&["${{ INHERIT }}", "own"], &[]);
    let merged = apply_overlay(base, derived, &OverlayConfig::default())
        .expect("apply_overlay should succeed");
    for target in [
        &merged.envsetup,
        &merged.build,
        &merged.test,
        &merged.clean,
        &merged.flash,
        &merged.help,
    ] {
        let target = target.as_ref().expect("phase target missing");
        assert_eq!(target.commands(), &strings(&["base", "own"])[..]);
    }
}

#[test]
fn test_inherit_works_in_a_custom_phase() {
    let mut base = create_minimal_sdk_config();
    base.custom_phases.extend([
        custom("prune", "echo base prune", &["install-step-a"]),
        custom("lint", "echo base lint", &[]),
    ]);
    let mut derived = create_minimal_sdk_config();
    derived.custom_phases.extend([
        (
            "prune".to_string(),
            phase(
                &["echo pre", "${{ INHERIT }}", "echo post"],
                &["${{ INHERIT }}", "install-own"],
            )
            .unwrap(),
        ),
        // No base phase of this name: the marker expands to nothing.
        (
            "deploy".to_string(),
            phase(&["${{ INHERIT }}", "echo deploy"], &[]).unwrap(),
        ),
    ]);
    let merged = apply_overlay(base, derived, &OverlayConfig::default())
        .expect("apply_overlay should succeed");

    let prune = &merged.custom_phases["prune"];
    assert_eq!(
        prune.commands(),
        &strings(&["echo pre", "echo base prune", "echo post"])[..]
    );
    assert_eq!(
        prune.depends_on().unwrap(),
        &strings(&["install-step-a", "install-own"])[..]
    );
    assert_eq!(
        merged.custom_phases["deploy"].commands(),
        &strings(&["echo deploy"])[..]
    );
    // A base phase the derived target does not touch is inherited as is.
    assert_eq!(
        merged.custom_phases["lint"].commands(),
        &strings(&["echo base lint"])[..]
    );
}

#[test]
fn test_inherit_marker_spacing_is_flexible() {
    let mut base = create_minimal_sdk_config();
    base.build = phase(&["base"], &[]);
    let mut derived = create_minimal_sdk_config();
    derived.build = phase(&["${{INHERIT}}", "  ${{   INHERIT }}  "], &[]);
    let merged = apply_overlay(base, derived, &OverlayConfig::default())
        .expect("apply_overlay should succeed");
    assert_eq!(
        merged.build.expect("build missing").commands(),
        &strings(&["base", "base"])[..]
    );
}

#[test]
fn test_inherit_without_base_section_expands_to_nothing() {
    let base = create_minimal_sdk_config();
    let mut derived = create_minimal_sdk_config();
    derived.build = phase(&["${{ INHERIT }}", "own"], &[]);
    derived.test = phase(&["${{ INHERIT }}"], &[]);
    let merged = apply_overlay(base, derived, &OverlayConfig::default())
        .expect("apply_overlay should succeed");
    assert_eq!(
        merged.build.expect("build missing").commands(),
        &["own".to_string()]
    );
    assert!(merged.test.is_none());
}

#[test]
fn test_inherit_embedded_in_a_command_is_an_error() {
    let mut base = create_minimal_sdk_config();
    base.build = phase(&["base"], &[]);
    let mut derived = create_minimal_sdk_config();
    derived.build = phase(&["echo ${{ INHERIT }}"], &[]);
    let err = apply_overlay(base, derived, &OverlayConfig::default())
        .expect_err("embedded marker should fail");
    assert!(err.contains("build: commands"), "{}", err);
    assert!(err.contains("list item of its own"), "{}", err);
}

#[test]
fn test_inherit_line_in_block_string_keeps_multiline_shell_intact() {
    let dir = tempfile::tempdir().expect("tempdir");
    let write = |name: &str, yaml: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, yaml).expect("write sdk.yml");
        dsdk_cli::config::load_config(&path).expect("load_config")
    };
    let base = write(
        "base.yml",
        "gits: []\nbuild:\n  commands: |\n    @if [ -n \"$$A\" ]; then \\\n      echo a; \\\n    fi\n",
    );
    let derived = write(
        "derived.yml",
        "extends: base\ngits: []\nbuild:\n  commands: |\n    @echo before\n    ${{ INHERIT }}\n    @echo after\n",
    );
    let merged = apply_overlay(base, derived, &OverlayConfig::default())
        .expect("apply_overlay should succeed");
    assert_eq!(
        merged.build.expect("build missing").commands(),
        &strings(&[
            "@echo before",
            "@if [ -n \"$$A\" ]; then \\",
            "  echo a; \\",
            "fi",
            "@echo after",
        ])[..]
    );
}

#[test]
fn test_inherit_in_three_level_chain_resolves_bottom_up() {
    let mut root = create_minimal_sdk_config();
    root.build = phase(&["root"], &[]);
    let mut mid = create_minimal_sdk_config();
    mid.build = phase(&["mid-pre", "${{ INHERIT }}"], &[]);
    let mut top = create_minimal_sdk_config();
    top.build = phase(&["${{ INHERIT }}", "top-post"], &[]);

    let mid_merged =
        apply_overlay(root, mid, &OverlayConfig::default()).expect("apply_overlay should succeed");
    let top_merged = apply_overlay(mid_merged, top, &OverlayConfig::default())
        .expect("apply_overlay should succeed");
    assert_eq!(
        top_merged.build.expect("build missing").commands(),
        &strings(&["mid-pre", "root", "top-post"])[..]
    );
}

#[test]
fn test_inherit_does_not_bring_back_removed_install_step_refs() {
    let mut derived = create_minimal_sdk_config();
    derived.envsetup = envsetup(&["${{ INHERIT }}"], &["${{ INHERIT }}"]);
    let merged = apply_overlay(
        base_with_setup_steps(),
        derived,
        &remove_install(&["step-b"]),
    )
    .expect("apply_overlay should succeed");
    assert_eq!(
        deps(&merged.envsetup),
        vec!["install-step-a", "install-step-c"]
    );
}

#[test]
fn test_inherit_without_extends_is_rejected() {
    let mut config = create_minimal_sdk_config();
    config.build = phase(&["${{ INHERIT }}"], &[]);
    let err = validate_inherit_usage(&config).expect_err("no base to inherit from");
    assert!(err.contains("extends:"), "{}", err);

    config.build = phase(&["make"], &["${{ INHERIT }}"]);
    assert!(validate_inherit_usage(&config).is_err());

    config.build = phase(&["make"], &[]);
    assert!(validate_inherit_usage(&config).is_ok());

    config.custom_phases.insert(
        "prune".to_string(),
        phase(&["${{ INHERIT }}"], &[]).unwrap(),
    );
    let err = validate_inherit_usage(&config).expect_err("no base to inherit from");
    assert!(err.contains("prune"), "{}", err);
}

#[test]
fn test_inherit_variable_name_is_reserved() {
    let mut config = create_minimal_sdk_config();
    config.variables = Some(HashMap::from([("INHERIT".to_string(), "x".to_string())]));
    let err = validate_inherit_usage(&config).expect_err("reserved name");
    assert!(err.contains("reserved"), "{}", err);
}

#[test]
fn test_inherit_in_a_custom_phase_is_accepted_with_extends() {
    let mut config = create_minimal_sdk_config();
    config.extends = Some(ExtendsConfig {
        target: "base".to_string(),
        version: None,
        source: None,
    });
    config.custom_phases.insert(
        "prune".to_string(),
        phase(&["${{ INHERIT }}", "echo own"], &[]).unwrap(),
    );
    assert!(validate_inherit_usage(&config).is_ok());
}

#[test]
fn test_inherit_in_git_build_is_rejected_even_with_extends() {
    let mut config = create_minimal_sdk_config();
    config.extends = Some(ExtendsConfig {
        target: "base".to_string(),
        version: None,
        source: None,
    });
    config.gits = vec![GitConfig {
        build: Some(vec!["${{ INHERIT }}".to_string()]),
        ..new_git("app", "https://example.com/app.git", "main")
    }];
    let err = validate_inherit_usage(&config).expect_err("marker in a git build");
    assert!(err.starts_with("gits[app].build"), "{}", err);
}

#[test]
fn test_inherit_in_variable_value_is_rejected() {
    let mut config = create_minimal_sdk_config();
    config.variables = Some(HashMap::from([(
        "FOO".to_string(),
        "a ${{ INHERIT }} b".to_string(),
    )]));
    let err = validate_inherit_usage(&config).expect_err("marker in a variable");
    assert!(err.starts_with("variables.FOO"), "{}", err);
}

#[test]
fn test_inherit_in_install_commands_is_rejected() {
    let mut config = create_minimal_sdk_config();
    let mut step = new_install("step", None);
    step.commands = Some(vec!["${{ INHERIT }}".to_string()]);
    config.install = Some(vec![step]);
    let err = validate_inherit_usage(&config).expect_err("marker in install");
    assert!(err.starts_with("install[step]"), "{}", err);
}

#[test]
fn test_build_folder_of_a_derived_target_replaces_the_base() {
    let mut base = create_minimal_sdk_config();
    base.build_folder = Some(vec!["fragments".to_string()]);
    let mut derived = create_minimal_sdk_config();
    derived.build_folder = Some(vec!["build-own".to_string()]);
    let merged = apply_overlay(base, derived, &OverlayConfig::default()).expect("merge");
    assert_eq!(merged.build_folder, Some(vec!["build-own".to_string()]));
}

#[test]
fn test_build_folder_of_the_base_is_kept_when_the_derived_sets_none() {
    let mut base = create_minimal_sdk_config();
    base.build_folder = Some(vec!["build".to_string(), "build-own".to_string()]);
    let derived = create_minimal_sdk_config();
    let merged = apply_overlay(base, derived, &OverlayConfig::default()).expect("merge");
    assert_eq!(
        merged.build_folder,
        Some(vec!["build".to_string(), "build-own".to_string()])
    );
}

#[test]
fn test_build_folder_inherit_is_rejected_even_with_extends() {
    let mut config = create_minimal_sdk_config();
    config.extends = Some(ExtendsConfig {
        target: "base".to_string(),
        version: None,
        source: None,
    });
    config.build_folder = Some(vec!["${{ INHERIT }}".to_string(), "own".to_string()]);
    let err = validate_inherit_usage(&config).expect_err("no INHERIT in build_folder");
    assert!(err.starts_with("build_folder"), "{}", err);
}

#[test]
fn test_build_folder_inherit_without_extends_is_rejected() {
    let mut config = create_minimal_sdk_config();
    config.build_folder = Some(vec!["${{ INHERIT }}".to_string()]);
    let err = validate_inherit_usage(&config).expect_err("no base to inherit from");
    assert!(err.starts_with("build_folder"), "{}", err);
}

#[test]
fn test_load_config_accepts_build_folder_as_string_or_list() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("sdk.yml");
    std::fs::write(&path, "gits: []\nbuild_folder: mk\n").expect("write");
    let config = dsdk_cli::config::load_config(&path).expect("string form");
    assert_eq!(config.build_folder, Some(vec!["mk".to_string()]));
    assert_eq!(
        dsdk_cli::config::fragment_folders(&config.gits, &config.build_folder),
        vec!["mk"]
    );
    std::fs::write(&path, "gits: []\nbuild_folder: [mk, own]\n").expect("write");
    let config = dsdk_cli::config::load_config(&path).expect("list form");
    assert_eq!(
        config.build_folder,
        Some(vec!["mk".to_string(), "own".to_string()])
    );
    // The later entry wins, so 'own' is searched first.
    assert_eq!(
        dsdk_cli::config::fragment_folders(&config.gits, &config.build_folder),
        vec!["own", "mk"]
    );
}

#[test]
fn test_load_config_rejects_inherit_in_standalone_manifest() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("sdk.yml");
    std::fs::write(
        &path,
        "gits: []\nbuild:\n  commands:\n    - ${{ INHERIT }}\n",
    )
    .expect("write sdk.yml");
    let err = dsdk_cli::config::load_config(&path).expect_err("should be rejected");
    assert!(err.to_string().contains("INHERIT"), "{}", err);
}

#[test]
fn test_apply_overlay_strips_removed_install_ref_from_base_git_build_depends_on() {
    let mut base = base_with_setup_steps();
    base.gits = vec![GitConfig {
        build_depends_on: Some(vec![
            "install-step-b".to_string(),
            "sdk-envsetup".to_string(),
        ]),
        ..new_git("app", "https://example.com/app.git", "main")
    }];
    let merged = apply_overlay(
        base,
        create_minimal_sdk_config(),
        &remove_install(&["step-b"]),
    )
    .expect("apply_overlay should succeed");
    assert_eq!(
        merged.gits[0].build_depends_on.as_deref(),
        Some(&["sdk-envsetup".to_string()][..])
    );
}

#[test]
fn test_apply_overlay_keeps_dangling_ref_in_derived_own_envsetup() {
    // Only inherited references are stripped; the derived target's own
    // reference to a step it removed is left for the author to fix.
    let mut derived = create_minimal_sdk_config();
    derived.envsetup = envsetup(&[], &["${{ INHERIT }}", "install-step-b"]);
    let merged = apply_overlay(
        base_with_setup_steps(),
        derived,
        &remove_install(&["step-b"]),
    )
    .expect("apply_overlay should succeed");
    assert_eq!(
        deps(&merged.envsetup),
        vec!["install-step-a", "install-step-c", "install-step-b"]
    );
}

// ---------------------------------------------------------------------
// validate_dependencies tests
// ---------------------------------------------------------------------

#[test]
fn test_validate_dependencies_ok() {
    let config = create_complex_sdk_config();
    assert!(validate_dependencies(&config).is_ok());
}

#[test]
fn test_validate_dependencies_allows_phase_target_in_build_depends_on() {
    // build_depends_on is emitted verbatim as a Makefile prerequisite, so
    // besides other git names it may legitimately reference a phase target
    // like "sdk-envsetup" (a real, documented, pre-existing manifest
    // pattern -- see the "example" target in cim-manifests).
    let mut config = create_minimal_sdk_config();
    config.gits = vec![GitConfig {
        name: "git-sandbox".to_string(),
        url: "https://example.com/git-sandbox.git".to_string(),
        commit: "master".to_string(),
        build_depends_on: Some(vec!["sdk-envsetup".to_string()]),
        ..Default::default()
    }];

    assert!(validate_dependencies(&config).is_ok());
}

#[test]
fn test_validate_dependencies_allows_install_target_in_build_depends_on() {
    let mut config = create_minimal_sdk_config();
    config.install = Some(vec![new_install("protoc", None)]);
    config.gits = vec![GitConfig {
        name: "app".to_string(),
        url: "https://example.com/app.git".to_string(),
        commit: "main".to_string(),
        build_depends_on: Some(vec!["install-protoc".to_string()]),
        ..Default::default()
    }];

    assert!(validate_dependencies(&config).is_ok());
}

#[test]
fn test_validate_dependencies_still_rejects_truly_unknown_target() {
    let mut config = create_minimal_sdk_config();
    config.gits = vec![GitConfig {
        name: "app".to_string(),
        url: "https://example.com/app.git".to_string(),
        commit: "main".to_string(),
        build_depends_on: Some(vec!["totally-made-up-target".to_string()]),
        ..Default::default()
    }];

    let err = validate_dependencies(&config).unwrap_err();
    assert!(err.contains("totally-made-up-target"));
}

#[test]
fn test_validate_dependencies_dangling_build_depends_on() {
    let mut config = create_minimal_sdk_config();
    config.gits = vec![GitConfig {
        name: "app".to_string(),
        url: "https://example.com/app.git".to_string(),
        commit: "main".to_string(),
        build_depends_on: Some(vec!["removed-git".to_string()]),
        ..Default::default()
    }];

    let err = validate_dependencies(&config).unwrap_err();
    assert!(err.contains("app"));
    assert!(err.contains("removed-git"));
}

#[test]
fn test_validate_dependencies_dangling_install_depends_on() {
    let mut config = create_minimal_sdk_config();
    config.install = Some(vec![new_install("c", Some(vec!["missing-install"]))]);

    let err = validate_dependencies(&config).unwrap_err();
    assert!(err.contains("missing-install"));
}

#[test]
fn test_validate_dependencies_allows_known_git_in_depends_on_gits() {
    let mut config = create_minimal_sdk_config();
    config.gits = vec![new_git("app", "https://example.com/app.git", "main")];
    config.install = Some(vec![new_install_with_gits(
        "app-python-deps",
        None,
        Some(vec!["app"]),
    )]);

    assert!(validate_dependencies(&config).is_ok());
}

#[test]
fn test_validate_dependencies_dangling_depends_on_gits() {
    let mut config = create_minimal_sdk_config();
    config.install = Some(vec![new_install_with_gits(
        "app-python-deps",
        None,
        Some(vec!["missing-git"]),
    )]);

    let err = validate_dependencies(&config).unwrap_err();
    assert!(err.contains("app-python-deps"));
    assert!(err.contains("missing-git"));
}

// ---------------------------------------------------------------------
// compute_owned_entries tests
// ---------------------------------------------------------------------

#[test]
fn test_compute_owned_entries_across_all_sections() {
    let mut derived = create_minimal_sdk_config();
    derived.gits = vec![new_git(
        "drone-camera",
        "https://example.com/camera.git",
        "main",
    )];
    derived.toolchains = Some(vec![new_toolchain("gcc-drone")]);
    derived.install = Some(vec![new_install("overlay-greeting", None)]);
    derived.copy_files = Some(vec![new_copy_file("patches/drone.patch")]);

    let overlay = OverlayConfig {
        gits: Some(GitsOverlay {
            remove: vec!["mcuboot".to_string()],
            keep: None,
            modify: vec![GitPatch {
                name: "zephyr".to_string(),
                url: None,
                commit: Some("v4.5.0".to_string()),
                build_depends_on: None,
                git_depends_on: None,
                build: None,
                documentation_dir: None,
                python_deps: None,
                group: None,
                fragments: None,
            }],
        }),
        toolchains: None,
        install: Some(InstallOverlay {
            remove: vec![],
            keep: None,
            modify: vec![InstallPatch {
                name: "protoc".to_string(),
                depends_on: None,
                sentinel: None,
                commands: None,
                os: None,
            }],
        }),
        copy_files: None,
        variables: None,
        ..Default::default()
    };

    let owned = compute_owned_entries(&derived, &overlay);

    // Own new gits + overlay-modified gits are both "owned".
    assert_eq!(owned.gits.len(), 2);
    assert!(owned.gits.contains("drone-camera"));
    assert!(owned.gits.contains("zephyr"));
    assert!(!owned.gits.contains("mcuboot")); // remove: doesn't count as "owned"

    assert_eq!(owned.toolchains.len(), 1);
    assert!(owned.toolchains.contains("gcc-drone"));

    // Own new install target + overlay-modified install target.
    assert_eq!(owned.install.len(), 2);
    assert!(owned.install.contains("overlay-greeting"));
    assert!(owned.install.contains("protoc"));

    assert_eq!(owned.copy_files.len(), 1);
    assert!(owned.copy_files.contains("patches/drone.patch"));
}

#[test]
fn test_compute_owned_entries_default_overlay_and_minimal_derived_is_empty() {
    let derived = create_minimal_sdk_config();
    let owned = compute_owned_entries(&derived, &OverlayConfig::default());
    assert!(owned.gits.is_empty());
    assert!(owned.toolchains.is_empty());
    assert!(owned.install.is_empty());
    assert!(owned.copy_files.is_empty());
}

// ---------------------------------------------------------------------
// apply_overlay: top-level custom phase targets
// ---------------------------------------------------------------------

fn custom(name: &str, cmd: &str, deps: &[&str]) -> (String, SdkTarget) {
    (
        name.to_string(),
        SdkTarget::CommandsWithDeps {
            commands: vec![cmd.to_string()],
            depends_on: Some(deps.iter().map(|s| s.to_string()).collect()),
        },
    )
}

#[test]
fn test_apply_overlay_custom_phases_inherited_and_overridden() {
    let mut base = base_with_setup_steps();
    base.custom_phases.extend([
        custom(
            "prune",
            "echo base prune",
            &["install-step-a", "install-step-b"],
        ),
        custom("lint", "echo base lint", &[]),
    ]);
    let mut derived = create_minimal_sdk_config();
    derived
        .custom_phases
        .extend([custom("lint", "echo derived lint", &[])]);
    derived
        .custom_phases
        .extend([custom("deploy", "echo deploy", &[])]);

    let merged = apply_overlay(base, derived, &remove_install(&["step-b"]))
        .expect("apply_overlay should succeed");

    let prune = merged.custom_phases.get("prune").expect("prune inherited");
    assert_eq!(prune.depends_on().unwrap(), ["install-step-a"]);
    assert_eq!(
        merged.custom_phases["lint"].commands(),
        vec!["echo derived lint".to_string()]
    );
    assert!(merged.custom_phases.contains_key("deploy"));
}

// ---------------------------------------------------------------------
// overlay keep: inherit only the listed base entries
// ---------------------------------------------------------------------

fn keep_gits(names: &[&str]) -> OverlayConfig {
    OverlayConfig {
        gits: Some(GitsOverlay {
            keep: Some(names.iter().map(|s| s.to_string()).collect()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn base_with_gits(names: &[&str]) -> dsdk_cli::config::SdkConfig {
    let mut base = create_minimal_sdk_config();
    base.gits = names
        .iter()
        .map(|n| new_git(n, &format!("https://example.com/{}.git", n), "main"))
        .collect();
    base
}

fn git_names(config: &dsdk_cli::config::SdkConfig) -> Vec<&str> {
    config.gits.iter().map(|g| g.name.as_str()).collect()
}

#[test]
fn test_keep_inherits_only_listed_gits_and_keeps_own() {
    let mut derived = create_minimal_sdk_config();
    derived.gits = vec![new_git("own", "https://example.com/own.git", "main")];
    let merged = apply_overlay(
        base_with_gits(&["a", "b", "c"]),
        derived,
        &keep_gits(&["c", "a"]),
    )
    .expect("merge");
    assert_eq!(git_names(&merged), vec!["a", "c", "own"]);
}

#[test]
fn test_keep_does_not_inherit_entries_the_base_adds_later() {
    let merged = apply_overlay(
        base_with_gits(&["a", "new-in-base"]),
        create_minimal_sdk_config(),
        &keep_gits(&["a"]),
    )
    .expect("merge");
    assert_eq!(git_names(&merged), vec!["a"]);
}

#[test]
fn test_keep_empty_inherits_no_gits() {
    let merged = apply_overlay(
        base_with_gits(&["a", "b"]),
        create_minimal_sdk_config(),
        &keep_gits(&[]),
    )
    .expect("merge");
    assert!(merged.gits.is_empty());
}

#[test]
fn test_keep_of_a_name_missing_in_base_is_an_error() {
    let err = apply_overlay(
        base_with_gits(&["a"]),
        create_minimal_sdk_config(),
        &keep_gits(&["a", "gone"]),
    )
    .expect_err("stale keep");
    assert!(err.contains("cannot keep git 'gone'"), "{}", err);
}

#[test]
fn test_keep_and_remove_together_is_an_error() {
    let overlay = OverlayConfig {
        gits: Some(GitsOverlay {
            keep: Some(vec!["a".to_string()]),
            remove: vec!["b".to_string()],
            modify: vec![],
        }),
        ..Default::default()
    };
    let err = apply_overlay(
        base_with_gits(&["a", "b"]),
        create_minimal_sdk_config(),
        &overlay,
    )
    .expect_err("both");
    assert!(err.contains("either keep: or remove:"), "{}", err);
}

#[test]
fn test_keep_install_strips_refs_to_dropped_steps() {
    let overlay = OverlayConfig {
        install: Some(InstallOverlay {
            keep: Some(vec!["step-a".to_string()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let merged = apply_overlay(
        base_with_setup_steps(),
        create_minimal_sdk_config(),
        &overlay,
    )
    .expect("merge");
    assert_eq!(deps(&merged.envsetup), vec!["install-step-a"]);
    let names: Vec<&str> = merged
        .install
        .iter()
        .flatten()
        .map(|i| i.name.as_str())
        .collect();
    assert_eq!(names, vec!["step-a"]);
}

#[test]
fn test_keep_variables_applies_to_base_only() {
    let mut base = create_minimal_sdk_config();
    base.variables = Some(HashMap::from([
        ("KEPT".to_string(), "base".to_string()),
        ("DROPPED".to_string(), "base".to_string()),
        ("REDEFINED".to_string(), "base".to_string()),
    ]));
    let mut derived = create_minimal_sdk_config();
    derived.variables = Some(HashMap::from([
        ("REDEFINED".to_string(), "own".to_string()),
        ("OWN".to_string(), "own".to_string()),
    ]));
    let overlay = OverlayConfig {
        variables: Some(VariablesOverlay {
            keep: Some(vec!["KEPT".to_string()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let vars = apply_overlay(base, derived, &overlay)
        .expect("merge")
        .variables
        .expect("variables");
    let mut keys: Vec<&str> = vars.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, vec!["KEPT", "OWN", "REDEFINED"]);
    assert_eq!(vars["REDEFINED"], "own");
}

#[test]
fn test_keep_copy_files_by_dest_and_parses_from_yaml() {
    let overlay: OverlayConfig =
        noyalib::from_str("copy_files:\n  keep: [docs/a.md]\ntoolchains:\n  keep: []\n")
            .expect("parse");
    let mut base = create_minimal_sdk_config();
    base.copy_files = Some(vec![new_copy_file("docs/a.md"), new_copy_file("docs/b.md")]);
    base.toolchains = Some(vec![new_toolchain("tc")]);
    let merged = apply_overlay(base, create_minimal_sdk_config(), &overlay).expect("merge");
    let dests: Vec<&str> = merged
        .copy_files
        .iter()
        .flatten()
        .map(|c| c.dest.as_str())
        .collect();
    assert_eq!(dests, vec!["docs/a.md"]);
    assert!(merged.toolchains.unwrap_or_default().is_empty());
}

#[test]
fn test_bare_keep_is_an_error_and_empty_list_keeps_nothing() {
    // A bare "keep:" is YAML null; taking it for "no keep:" would silently
    // inherit the whole base.
    for section in ["gits", "toolchains", "install", "copy_files", "variables"] {
        let bare = format!("{section}:\n  keep:\n");
        let err = noyalib::from_str::<OverlayConfig>(&bare)
            .expect_err(&bare)
            .to_string();
        assert!(err.contains("keep: needs a list"), "{section}: {err}");
        assert!(err.contains("keep: []"), "{section}: {err}");

        let empty = format!("{section}:\n  keep: []\n");
        noyalib::from_str::<OverlayConfig>(&empty).expect(&empty);
    }
}

#[test]
fn test_bare_keep_in_a_dependency_overlay_is_an_error() {
    for section in ["os_dependencies", "python_dependencies"] {
        let bare = format!("{section}:\n  keep:\n");
        let err = noyalib::from_str::<OverlayConfig>(&bare)
            .expect_err(&bare)
            .to_string();
        assert!(err.contains("keep: needs a list"), "{section}: {err}");

        let empty = format!("{section}:\n  keep: []\n");
        noyalib::from_str::<OverlayConfig>(&empty).expect(&empty);
    }
}
