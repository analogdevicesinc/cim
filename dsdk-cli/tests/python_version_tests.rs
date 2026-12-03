use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::tempdir;

fn write_target(source: &Path, name: &str, manifest: &str) -> PathBuf {
    let target = source.join("targets").join(name);
    fs::create_dir_all(&target).expect("Failed to create target directory");
    fs::write(target.join("sdk.yml"), manifest).expect("Failed to write sdk.yml");
    target
}

fn run_cim(args: &[&str], cwd: Option<&Path>, home: &Path) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cim"));
    command.args(args).env("HOME", home);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command.output().expect("Failed to run cim")
}

fn init_workspace(root: &Path, manifest: &str) -> (PathBuf, PathBuf, Output) {
    let source = root.join("manifests");
    let home = root.join("home");
    let workspace = root.join("workspace");
    fs::create_dir_all(&home).expect("Failed to create test home");
    write_target(&source, "test", manifest);

    let output = run_cim(
        &[
            "init",
            "-t",
            "test",
            "-s",
            source.to_str().unwrap(),
            "-w",
            workspace.to_str().unwrap(),
            "--no-mirror",
            "--yes",
        ],
        None,
        &home,
    );
    (workspace, home, output)
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "command failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn init_writes_pinned_python_and_non_creating_direnv_files() {
    let temp = tempdir().unwrap();
    let (workspace, _, output) = init_workspace(
        temp.path(),
        "gits: []\npython:\n  version: '3.13'\ndirenv:\n  used: true\n",
    );

    assert_success(&output);
    assert_eq!(
        fs::read_to_string(workspace.join(".python-version")).unwrap(),
        "3.13\n"
    );
    let envrc = fs::read_to_string(workspace.join(".envrc")).unwrap();
    assert!(envrc.contains("Python 3.13 environment is missing"));
    assert!(!envrc.contains("python3 -m venv"));
    let marker = fs::read_to_string(workspace.join(".workspace")).unwrap();
    assert!(marker.contains("python_version_file_managed: true"));
    assert!(marker.contains("direnv_file_managed: true"));
}

#[test]
fn init_rejects_non_exact_python_versions() {
    for (index, pin) in [">=3.13", "3.13.*", "3.13.7rc1", "3.13.7.1"]
        .into_iter()
        .enumerate()
    {
        let temp = tempdir().unwrap();
        let source = temp.path().join("manifests");
        let home = temp.path().join("home");
        let workspace = temp.path().join(format!("workspace-{index}"));
        fs::create_dir_all(&home).unwrap();
        write_target(
            &source,
            "test",
            &format!("gits: []\npython:\n  version: '{pin}'\n"),
        );

        let output = run_cim(
            &[
                "init",
                "-t",
                "test",
                "-s",
                source.to_str().unwrap(),
                "-w",
                workspace.to_str().unwrap(),
                "--no-mirror",
                "--yes",
            ],
            None,
            &home,
        );

        assert!(!output.status.success(), "{pin:?} should be rejected");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            combined.contains("expected major.minor or major.minor.patch"),
            "{pin:?} returned unexpected error: {combined}"
        );
    }
}

#[test]
fn update_migrates_exact_legacy_direnv_to_pinned_policy() {
    let temp = tempdir().unwrap();
    let (workspace, home, output) =
        init_workspace(temp.path(), "gits: []\ndirenv:\n  used: true\n");
    assert_success(&output);

    let marker_path = workspace.join(".workspace");
    let marker = fs::read_to_string(&marker_path).unwrap();
    let legacy_marker = marker
        .lines()
        .filter(|line| !line.starts_with("direnv_file_managed:"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(marker_path, legacy_marker).unwrap();
    fs::write(
        workspace.join(".envrc"),
        "if [ ! -d \".venv\" ] ; then\n  python3 -m venv .venv\nfi\n. .venv/bin/activate\n",
    )
    .unwrap();
    fs::write(
        workspace.join("sdk.yml"),
        "gits: []\npython:\n  version: '3.13'\ndirenv:\n  used: true\n",
    )
    .unwrap();

    let output = run_cim(&["update", "--no-mirror"], Some(&workspace), &home);

    assert_success(&output);
    let envrc = fs::read_to_string(workspace.join(".envrc")).unwrap();
    assert!(envrc.contains("Python 3.13 environment is missing"));
    assert!(!envrc.contains("python3 -m venv"));
    assert_eq!(
        fs::read_to_string(workspace.join(".python-version")).unwrap(),
        "3.13\n"
    );
    assert!(fs::read_to_string(workspace.join(".workspace"))
        .unwrap()
        .contains("direnv_file_managed: true"));
}

#[test]
fn update_preserves_edited_legacy_direnv_file() {
    let temp = tempdir().unwrap();
    let (workspace, home, output) =
        init_workspace(temp.path(), "gits: []\ndirenv:\n  used: true\n");
    assert_success(&output);

    let marker_path = workspace.join(".workspace");
    let marker = fs::read_to_string(&marker_path).unwrap();
    let legacy_marker = marker
        .lines()
        .filter(|line| !line.starts_with("direnv_file_managed:"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(marker_path, legacy_marker).unwrap();
    let edited_envrc = "if [ ! -d \".venv\" ] ; then\n  python3 -m venv .venv\nfi\n. .venv/bin/activate\nexport USER_SETTING=1\n";
    fs::write(workspace.join(".envrc"), edited_envrc).unwrap();
    fs::write(
        workspace.join("sdk.yml"),
        "gits: []\npython:\n  version: '3.13'\ndirenv:\n  used: true\n",
    )
    .unwrap();

    let output = run_cim(&["update", "--no-mirror"], Some(&workspace), &home);

    assert_success(&output);
    assert_eq!(
        fs::read_to_string(workspace.join(".envrc")).unwrap(),
        edited_envrc
    );
    assert!(!fs::read_to_string(workspace.join(".workspace"))
        .unwrap()
        .contains("direnv_file_managed: true"));
}

#[test]
fn update_preserves_matching_user_python_version_file_when_pin_is_removed() {
    let temp = tempdir().unwrap();
    let (workspace, home, output) =
        init_workspace(temp.path(), "gits: []\ndirenv:\n  used: false\n");
    assert_success(&output);

    fs::write(workspace.join(".python-version"), "3.13\n").unwrap();
    let output = run_cim(&["update", "--no-mirror"], Some(&workspace), &home);

    assert_success(&output);
    assert_eq!(
        fs::read_to_string(workspace.join(".python-version")).unwrap(),
        "3.13\n"
    );
}

#[test]
fn update_rejects_conflicting_user_python_version_file() {
    let temp = tempdir().unwrap();
    let (workspace, home, output) =
        init_workspace(temp.path(), "gits: []\ndirenv:\n  used: false\n");
    assert_success(&output);

    fs::write(workspace.join(".python-version"), "3.14\n").unwrap();
    fs::write(
        workspace.join("sdk.yml"),
        "gits: []\npython:\n  version: '3.13'\ndirenv:\n  used: false\n",
    )
    .unwrap();

    let output = run_cim(&["update", "--no-mirror"], Some(&workspace), &home);

    assert!(!output.status.success());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(combined.contains("already exists with Python '3.14'"));
    assert!(combined.contains("manifest requires '3.13'"));
    assert_eq!(
        fs::read_to_string(workspace.join(".python-version")).unwrap(),
        "3.14\n"
    );
}
