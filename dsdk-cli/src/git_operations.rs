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

//! Centralized git operations using host git binary
//!
//! This module provides a consistent interface for all git operations
//! using the host system's git command rather than libgit2.

use anyhow::{anyhow, Result};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct GitResult {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

impl GitResult {
    pub fn is_success(&self) -> bool {
        self.success
    }
}

// Backstop for hangs a low-speed check can't see (non-HTTP transports, a
// stall before any bytes flow, credential-helper weirdness). A single git
// subprocess can never wedge the mirror-sync thread pool past this, no
// matter what. Overridable via `git_timeout_secs` under `[network]` in
// `~/.config/cim/config.toml` -- large repositories (e.g. full kernel
// histories) on slower links can legitimately need more than the default.
const DEFAULT_GIT_COMMAND_HARD_TIMEOUT_SECS: u64 = 1800;

/// Resolve the effective hard timeout from an optional user config,
/// falling back to [`DEFAULT_GIT_COMMAND_HARD_TIMEOUT_SECS`]. Split out from
/// [`effective_git_command_timeout`] so the resolution logic is testable
/// without touching disk.
fn resolve_git_command_timeout(user_config: Option<&crate::config::UserConfig>) -> Duration {
    let secs = user_config
        .and_then(|c| c.network.git_timeout_secs)
        .unwrap_or(DEFAULT_GIT_COMMAND_HARD_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

/// Effective hard timeout for git subprocess invocations, honoring the
/// user's `git_timeout_secs` config override if set.
fn effective_git_command_timeout() -> Duration {
    let user_config = crate::config::UserConfig::load().ok().flatten();
    resolve_git_command_timeout(user_config.as_ref())
}

/// Resolve the `-c http.lowSpeedLimit=...`/`-c http.lowSpeedTime=...` args
/// from an optional user config. Disabled (empty) unless the user has
/// explicitly set `low_speed_limit`/`low_speed_time_secs` under `[network]`
/// in `~/.config/cim/config.toml` -- large repositories (e.g. full kernel
/// histories) can legitimately dip below typical low-speed thresholds
/// without being stalled, so this abort is opt-in rather than a default.
/// Split out from [`effective_git_low_speed_args`] so the resolution logic
/// is testable without touching disk.
fn resolve_git_low_speed_args(user_config: Option<&crate::config::UserConfig>) -> Vec<String> {
    let network = user_config.map(|c| &c.network);
    let mut args = Vec::new();
    if let Some(limit) = network.and_then(|n| n.low_speed_limit) {
        args.push("-c".to_string());
        args.push(format!("http.lowSpeedLimit={limit}"));
    }
    if let Some(time) = network.and_then(|n| n.low_speed_time_secs) {
        args.push("-c".to_string());
        args.push(format!("http.lowSpeedTime={time}"));
    }
    args
}

/// Effective low-speed args for git subprocess invocations, honoring the
/// user's `low_speed_limit`/`low_speed_time_secs` config overrides if set.
fn effective_git_low_speed_args() -> Vec<String> {
    let user_config = crate::config::UserConfig::load().ok().flatten();
    resolve_git_low_speed_args(user_config.as_ref())
}

/// Execute git command with consistent error handling
pub fn git_command(args: &[&str], cwd: Option<&Path>) -> Result<GitResult> {
    git_command_with_timeout(
        args,
        cwd,
        effective_git_command_timeout(),
        &effective_git_low_speed_args(),
    )
}

fn git_command_with_timeout(
    args: &[&str],
    cwd: Option<&Path>,
    hard_timeout: Duration,
    low_speed_args: &[String],
) -> Result<GitResult> {
    // Print verbose output showing the full command
    if crate::messages::is_verbose() {
        let cmd_str = format!("git {}", args.join(" "));
        if let Some(dir) = cwd {
            crate::messages::verbose(&format!("$ cd {} && {}", dir.display(), cmd_str));
        } else {
            crate::messages::verbose(&format!("$ {}", cmd_str));
        }
    }

    let mut cmd = Command::new("git");
    cmd.args(low_speed_args);
    cmd.args(args);

    // Disable interactive authentication prompts (fixes Windows /dev/tty issue)
    // This prevents git from trying to access /dev/tty which doesn't exist on Windows
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GIT_ASKPASS", "echo");

    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }

    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow!("Failed to execute git {}: {}", args.join(" "), e))?;

    let mut stdout_pipe = child.stdout.take().expect("stdout was piped");
    let mut stderr_pipe = child.stderr.take().expect("stderr was piped");
    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        buf
    });

    let start = Instant::now();
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|e| anyhow!("Failed waiting for git {}: {}", args.join(" "), e))?
        {
            break status;
        }
        if start.elapsed() > hard_timeout {
            // Kill and reap the direct child, but don't wait on the reader
            // threads: a grandchild the command spawned (e.g. a remote
            // helper) may have inherited the pipe write end and could keep
            // it open long after the direct child is gone. We're discarding
            // this command's output anyway, so let those threads finish on
            // their own time.
            let _ = child.kill();
            let _ = child.wait();
            return Err(anyhow!(
                "git {} timed out after {}s and was killed",
                args.join(" "),
                hard_timeout.as_secs()
            ));
        }
        thread::sleep(Duration::from_millis(100));
    };

    let stdout = stdout_handle
        .join()
        .map_err(|_| anyhow!("git {} stdout reader thread panicked", args.join(" ")))?;
    let stderr = stderr_handle
        .join()
        .map_err(|_| anyhow!("git {} stderr reader thread panicked", args.join(" ")))?;

    Ok(GitResult {
        success: status.success(),
        stdout: String::from_utf8_lossy(&stdout).to_string(),
        stderr: String::from_utf8_lossy(&stderr).to_string(),
    })
}

// ---------------------------------------------------------------
// Utility helpers
// ---------------------------------------------------------------

/// Convert a local filesystem path to a `file://` URL suitable for git.
///
/// On Unix the path starts with `/`, so `"file://" + path` gives the correct
/// three-slash form (`file:///path`).  On Windows `Path::display()` produces
/// `C:\...` which yields the invalid `file://C:\...`.  The correct form is
/// `file:///C:/...` with forward slashes.  The Windows extended-length prefix
/// `\\?\` produced by `std::fs::canonicalize` is also stripped beforehand.
pub fn path_to_file_url(path: &Path) -> String {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        let clean = s.strip_prefix(r"\\?\").unwrap_or(&s);
        let forward = clean.replace('\\', "/");
        format!("file:///{}", forward)
    }
    #[cfg(not(windows))]
    format!("file://{}", path.display())
}

/// Strip the Windows extended-length path prefix `\\?\`.
///
/// `std::fs::canonicalize` on Windows returns `\\?\`-prefixed paths.
/// Most tools do not accept this prefix, so we strip it back to a plain
/// absolute path before passing it to git operations.
pub fn strip_unc_prefix(path: std::path::PathBuf) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return std::path::PathBuf::from(stripped.to_string());
        }
    }
    path
}

// ---------------------------------------------------------------
// Clone operations
// ---------------------------------------------------------------

/// Clone repository to specified path
pub fn clone_repo(url: &str, path: &Path, reference: Option<&Path>) -> Result<GitResult> {
    let mut args = vec!["clone".to_string()];

    if let Some(ref_path) = reference {
        args.push("--reference".to_string());
        args.push(ref_path.to_string_lossy().to_string());
    }

    args.push(url.to_string());
    args.push(path.to_string_lossy().to_string());

    let args_str: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    git_command(&args_str, None)
}

/// Convert a shallow repository to a full clone
pub fn fetch_unshallow(repo_path: &Path) -> Result<GitResult> {
    git_command(&["fetch", "--unshallow"], Some(repo_path))
}

/// Clone repository with shallow depth
pub fn clone_repo_shallow(url: &str, path: &Path, depth: u32) -> Result<GitResult> {
    let depth_str = depth.to_string();
    let path_str = path.to_string_lossy().to_string();
    let args = vec!["clone", "--depth", &depth_str, url, &path_str];

    git_command(&args, None)
}

/// Clone repository with single branch
pub fn clone_repo_single_branch(url: &str, path: &Path, branch: &str) -> Result<GitResult> {
    let path_str = path.to_string_lossy().to_string();
    let args = vec![
        "clone",
        "--single-branch",
        "--branch",
        branch,
        url,
        &path_str,
    ];
    git_command(&args, None)
}

/// Clone repository with shallow depth and single branch
pub fn clone_repo_shallow_single_branch(
    url: &str,
    path: &Path,
    branch: &str,
    depth: u32,
) -> Result<GitResult> {
    let depth_str = depth.to_string();
    let path_str = path.to_string_lossy().to_string();
    let args = vec![
        "clone",
        "--depth",
        &depth_str,
        "--single-branch",
        "--branch",
        branch,
        url,
        &path_str,
    ];
    git_command(&args, None)
}

// ---------------------------------------------------------------
// Fetch operations
// ---------------------------------------------------------------

/// Fetch from remote
pub fn fetch(repo_path: &Path, remote: Option<&str>) -> Result<GitResult> {
    let remote = remote.unwrap_or("origin");
    git_command(&["fetch", remote], Some(repo_path))
}

/// Fetch all remotes
pub fn fetch_all(repo_path: &Path) -> Result<GitResult> {
    git_command(&["fetch", "--all"], Some(repo_path))
}

/// Fetch a specific refspec, optionally with a depth limit
pub fn fetch_ref(
    repo_path: &Path,
    remote: &str,
    refspec: &str,
    depth: Option<u32>,
) -> Result<GitResult> {
    match depth {
        Some(d) => {
            let depth_str = d.to_string();
            git_command(
                &["fetch", remote, refspec, "--depth", &depth_str],
                Some(repo_path),
            )
        }
        None => git_command(&["fetch", remote, refspec], Some(repo_path)),
    }
}

/// Fetch all remotes with tags
/// Uses aggressive fetch strategy with retry logic to ensure all branches are discovered
pub fn fetch_all_with_tags(repo_path: &Path) -> Result<GitResult> {
    // Try aggressive fetch first (--force --prune to rediscover all remote branches)
    let result = git_command(
        &["fetch", "--all", "--tags", "--force", "--prune"],
        Some(repo_path),
    );

    if let Ok(ref git_result) = result {
        if git_result.is_success() {
            return result;
        }
    }

    // If --force fails, retry without --force but keep --prune
    let result = git_command(&["fetch", "--all", "--tags", "--prune"], Some(repo_path));

    if let Ok(ref git_result) = result {
        if git_result.is_success() {
            return result;
        }
    }

    // Final fallback: basic fetch without aggressive flags
    git_command(&["fetch", "--all", "--tags"], Some(repo_path))
}

/// Fetch tags from a specific remote
pub fn fetch_tags(repo_path: &Path, remote: Option<&str>) -> Result<GitResult> {
    let remote = remote.unwrap_or("origin");
    git_command(&["fetch", remote, "--tags"], Some(repo_path))
}

// ---------------------------------------------------------------
// Checkout / branch operations
// ---------------------------------------------------------------

/// Checkout commit/branch/tag
pub fn checkout(repo_path: &Path, commit_ref: &str) -> Result<GitResult> {
    git_command(&["checkout", commit_ref], Some(repo_path))
}

/// List remote references
/// Returns `(sha, ref_name)`
pub fn ls_remote(url: &str, heads: bool, tags: bool) -> Result<Vec<(String, String)>> {
    let mut args = vec!["ls-remote"];
    if heads {
        args.push("--heads");
    }
    if tags {
        args.push("--tags");
    }
    args.push(url);

    let result = git_command(&args, None)?;
    if !result.success {
        return Err(anyhow!("git ls-remote failed: {}", result.stderr));
    }

    let refs = result
        .stdout
        .lines()
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            let sha = cols.next()?.to_string();
            let refname = cols.next()?.to_string();
            Some((sha, refname))
        })
        .collect();

    Ok(refs)
}

/// Check if a git object exists in a repository
pub fn cat_file(repo_path: &Path, object: &str) -> bool {
    git_command(&["cat-file", "-e", object], Some(repo_path)).is_ok_and(|r| r.success)
}

/// List all tags from a local git repository
pub fn list_local_tags(repo_path: &Path) -> Result<Vec<String>> {
    let result = git_command(&["tag", "--list"], Some(repo_path))?;
    if !result.success {
        return Err(anyhow!("git tag --list failed: {}", result.stderr));
    }

    let tags: Vec<String> = result
        .stdout
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();

    Ok(tags)
}

/// List all local branches from a local git repository
pub fn list_local_branches(repo_path: &Path) -> Result<Vec<String>> {
    let result = git_command(&["branch", "--list"], Some(repo_path))?;
    if !result.success {
        return Err(anyhow!("git branch --list failed: {}", result.stderr));
    }

    let branches: Vec<String> = result
        .stdout
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .map(|line| {
            // Remove the '*' marker for current branch and trim whitespace
            if let Some(stripped) = line.strip_prefix("* ") {
                stripped.trim().to_string()
            } else {
                line.trim().to_string()
            }
        })
        .filter(|line| !line.is_empty())
        .collect();

    Ok(branches)
}

/// Check if reference is a branch
pub fn is_branch_reference(repo_path: &Path, commit_ref: &str) -> bool {
    // Check remote branch
    let remote_ref = format!("refs/remotes/origin/{}", commit_ref);
    if git_command(&["show-ref", "--verify", &remote_ref], Some(repo_path)).is_ok_and(|r| r.success)
    {
        return true;
    }

    // Check local branch
    let local_ref = format!("refs/heads/{}", commit_ref);
    git_command(&["show-ref", "--verify", &local_ref], Some(repo_path)).is_ok_and(|r| r.success)
}

/// Get latest commit hash for branch
pub fn get_latest_commit_for_branch(repo_path: &Path, branch_name: &str) -> Option<String> {
    get_latest_commit_for_branch_with_remote(repo_path, branch_name, None)
}

/// Get latest commit hash for branch, checking `preferred_remote` first.
/// Pass `Some("mirror")` when the workspace fetched from a local mirror so that
/// the freshly-updated `mirror/<branch>` tracking ref is used instead of the
/// stale `origin/<branch>` ref (which is never fetched in the mirror path).
pub fn get_latest_commit_for_branch_with_remote(
    repo_path: &Path,
    branch_name: &str,
    preferred_remote: Option<&str>,
) -> Option<String> {
    // Try preferred remote first (e.g. "mirror/platform-sdk")
    if let Some(remote) = preferred_remote {
        let remote_branch = format!("{}/{}", remote, branch_name);
        if let Ok(result) = git_command(&["rev-parse", &remote_branch], Some(repo_path)) {
            if result.success {
                return Some(result.stdout.trim().to_string());
            }
        }
    }

    // Try origin/
    let remote_branch = format!("origin/{}", branch_name);
    if let Ok(result) = git_command(&["rev-parse", &remote_branch], Some(repo_path)) {
        if result.success {
            return Some(result.stdout.trim().to_string());
        }
    }

    // Fallback to local branch
    if let Ok(result) = git_command(&["rev-parse", branch_name], Some(repo_path)) {
        if result.success {
            return Some(result.stdout.trim().to_string());
        }
    }

    None
}

// ---------------------------------------------------------------
// Refspec resolution
// ---------------------------------------------------------------

/// Determine the fetch refspec, update-ref target, and resolved SHA from ls-remote pairs.
///
/// Returns `(fetch_refspec, update_ref_name, sha)`, in order of precedence:
/// - Tag `v1.0`    : `(refs/tags/v1.0, refs/tags/v1.0, Some(sha))`
/// - Branch `foo`  : `(refs/heads/foo, refs/heads/foo, Some(sha))`
/// - Commit SHA    : `(sha, refs/heads/trunk, None)`
pub fn resolve_fetch_refspec(
    refs: &[(String, String)],
    ref_name: &str,
) -> (String, String, Option<String>) {
    // Explicit reference
    if ref_name.starts_with("refs/heads/") || ref_name.starts_with("refs/tags/") {
        let sha = refs
            .iter()
            .find(|(_, r)| r == ref_name)
            .map(|(s, _)| s.clone());
        return (ref_name.to_string(), ref_name.to_string(), sha);
    }
    // Iterate in reverse so tags take precedence over a same-named branch.
    for (sha, full_ref) in refs.iter().rev() {
        if full_ref == &format!("refs/tags/{}", ref_name) {
            return (
                format!("refs/tags/{}", ref_name),
                format!("refs/tags/{}", ref_name),
                Some(sha.clone()),
            );
        }
        if full_ref == &format!("refs/heads/{}", ref_name) {
            return (
                format!("refs/heads/{}", ref_name),
                format!("refs/heads/{}", ref_name),
                Some(sha.clone()),
            );
        }
    }
    // Commit hash — fetch directly, anchor under trunk
    (ref_name.to_string(), "refs/heads/trunk".to_string(), None)
}

// ---------------------------------------------------------------
// Repository state
// ---------------------------------------------------------------

/// Get current commit hash
pub fn get_current_commit(repo_path: &Path) -> Result<String> {
    let result = git_command(&["rev-parse", "HEAD"], Some(repo_path))?;
    if !result.success {
        return Err(anyhow!("Failed to get current commit: {}", result.stderr));
    }
    Ok(result.stdout.trim().to_string())
}

/// Check if repository is dirty (has uncommitted changes)
pub fn is_repo_dirty(repo_path: &Path) -> Result<bool> {
    let result = git_command(&["status", "--porcelain"], Some(repo_path))?;
    if !result.success {
        return Err(anyhow!(
            "Failed to check repository status: {}",
            result.stderr
        ));
    }
    Ok(!result.stdout.trim().is_empty())
}

// ---------------------------------------------------------------
// Ref / branch management
// ---------------------------------------------------------------

/// Update reference (for mirrors)
pub fn update_ref(repo_path: &Path, ref_name: &str, commit_hash: &str) -> Result<GitResult> {
    git_command(&["update-ref", ref_name, commit_hash], Some(repo_path))
}

/// Create branch
pub fn create_branch(
    repo_path: &Path,
    branch_name: &str,
    commit_ref: Option<&str>,
) -> Result<GitResult> {
    let mut args = vec!["branch", branch_name];
    if let Some(commit) = commit_ref {
        args.push(commit);
    }
    git_command(&args, Some(repo_path))
}

/// Create branch with force flag
pub fn create_branch_force(
    repo_path: &Path,
    branch_name: &str,
    commit_ref: &str,
) -> Result<GitResult> {
    git_command(&["branch", "-f", branch_name, commit_ref], Some(repo_path))
}

// ---------------------------------------------------------------
// Clone variants (bare / mirror)
// ---------------------------------------------------------------

/// Clone repository as bare (for mirrors)
pub fn clone_bare(url: &str, path: &Path) -> Result<GitResult> {
    let path_str = path.to_string_lossy().to_string();
    let args = vec!["clone", "--bare", url, &path_str];
    git_command(&args, None)
}

/// Clone repository as mirror (for mirroring)
pub fn clone_mirror(url: &str, path: &Path) -> Result<GitResult> {
    // Ensure parent directory exists
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| anyhow!("Failed to create parent directory: {}", e))?;
    }

    let path_str = path.to_string_lossy().to_string();
    let args = vec!["clone", "--mirror", url, &path_str];
    git_command(&args, None)
}

// ---------------------------------------------------------------
// Remote management
// ---------------------------------------------------------------

/// Get the URL of a remote
pub fn get_remote_url(repo_path: &Path, remote_name: &str) -> Result<String> {
    let result = git_command(&["remote", "get-url", remote_name], Some(repo_path))?;
    if result.is_success() {
        Ok(result.stdout.trim().to_string())
    } else {
        Err(anyhow!("Failed to get URL for remote '{}'", remote_name))
    }
}

/// Set remote URL
pub fn remote_set_url(repo_path: &Path, remote_name: &str, url: &str) -> Result<GitResult> {
    git_command(&["remote", "set-url", remote_name, url], Some(repo_path))
}

/// Add remote
pub fn remote_add(repo_path: &Path, remote_name: &str, url: &str) -> Result<GitResult> {
    git_command(&["remote", "add", remote_name, url], Some(repo_path))
}

// ---------------------------------------------------------------
// URL utilities
// ---------------------------------------------------------------

/// Normalize a git URL for comparison purposes.
///
/// Lowercases, collapses repeated `/` in the path, then strips trailing `/`
/// and `.git`. The `://` after a scheme is kept, and so is the single `/`
/// that starts an absolute path: `file:///srv//repo` gives `file:///srv/repo`.
/// A scheme-less path keeps a leading `//` (a UNC-style `//server/share`).
pub fn normalize_git_url(url: &str) -> String {
    let lowered = url.trim().to_lowercase();
    let (prefix, rest) = match lowered.find("://") {
        Some(i) => lowered.split_at(i + 3),
        None if lowered.starts_with("//") => lowered.split_at(2),
        None => ("", lowered.as_str()),
    };
    let mut s = String::with_capacity(lowered.len());
    s.push_str(prefix);
    for c in rest.chars() {
        if c == '/' && s.ends_with('/') && s.len() > prefix.len() {
            continue;
        }
        s.push(c);
    }
    // Strip trailing slashes
    while s.ends_with('/') {
        s.pop();
    }
    // Strip trailing .git
    if let Some(stripped) = s.strip_suffix(".git") {
        s = stripped.to_string();
    }
    s
}

/// Generate a truncated hash of a URL for mirror disambiguation.
/// Returns the first 8 characters of the SHA-256 hash.
pub fn hash_url(url: &str) -> String {
    let normalized = normalize_git_url(url);
    let mut hasher = Sha256::new();
    hasher.update(normalized.as_bytes());
    let result = hasher.finalize();
    hex::encode(result)[..8].to_string()
}

/// Extract `org-repo` slug from a git URL for disambiguation.
/// E.g., `https://github.com/analogdevicesinc/u-boot-xlnx.git` -> `analogdevicesinc-u-boot-xlnx`
pub fn extract_org_and_repo(url: &str) -> String {
    let normalized = normalize_git_url(url);
    // Handle ssh-style URLs like git@github.com:org/repo
    let path_part = if let Some((_host, path)) = normalized.split_once(':') {
        if !normalized.contains("://") {
            path.to_string()
        } else {
            normalized.clone()
        }
    } else {
        normalized.clone()
    };
    let segments: Vec<&str> = path_part.rsplit('/').take(2).collect();
    match segments.len() {
        2 => format!("{}-{}", segments[1], segments[0]),
        1 => segments[0].to_string(),
        _ => normalized,
    }
}

// ---------------------------------------------------------------
// Repository initialization and commit operations
// ---------------------------------------------------------------

/// Initialize git repository
pub fn init_repo(path: &Path, bare: bool) -> Result<GitResult> {
    let path_str = path.to_string_lossy().to_string();
    let mut args = vec!["init"];
    if bare {
        args.push("--bare");
    }
    // Set default branch to 'main' for consistency across different git configurations
    args.push("-b");
    args.push("main");
    args.push(&path_str);
    git_command(&args, None)
}

/// Add files to staging
pub fn add_files(repo_path: &Path, files: &[&str]) -> Result<GitResult> {
    let mut args = vec!["add"];
    args.extend(files);
    git_command(&args, Some(repo_path))
}

/// Add all files to staging
pub fn add_all(repo_path: &Path) -> Result<GitResult> {
    git_command(&["add", "."], Some(repo_path))
}

/// Commit changes
pub fn commit(repo_path: &Path, message: &str) -> Result<GitResult> {
    git_command(&["commit", "-m", message], Some(repo_path))
}

/// Push changes
pub fn push(repo_path: &Path, remote: Option<&str>, branch: Option<&str>) -> Result<GitResult> {
    let mut args = vec!["push"];
    if let Some(r) = remote {
        args.push(r);
    }
    if let Some(b) = branch {
        args.push(b);
    }
    git_command(&args, Some(repo_path))
}

/// Push all branches
pub fn push_all(repo_path: &Path, remote: &str) -> Result<GitResult> {
    git_command(&["push", remote, "--all"], Some(repo_path))
}

/// Push all tags
pub fn push_tags(repo_path: &Path, remote: &str) -> Result<GitResult> {
    git_command(&["push", remote, "--tags"], Some(repo_path))
}

/// Create tag
pub fn create_tag(repo_path: &Path, tag_name: &str) -> Result<GitResult> {
    git_command(&["tag", tag_name], Some(repo_path))
}

/// Create tag with force flag, overwriting an existing one
pub fn create_tag_force(repo_path: &Path, tag_name: &str) -> Result<GitResult> {
    git_command(&["tag", "-f", tag_name], Some(repo_path))
}

/// List tags
pub fn list_tags(repo_path: &Path, pattern: Option<&str>) -> Result<Vec<String>> {
    let mut args = vec!["tag", "-l"];
    if let Some(p) = pattern {
        args.push(p);
    }

    let result = git_command(&args, Some(repo_path))?;
    if !result.success {
        return Err(anyhow!("git tag -l failed: {}", result.stderr));
    }

    let tags: Vec<String> = result
        .stdout
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();

    Ok(tags)
}

/// Configure git setting
pub fn config(repo_path: &Path, key: &str, value: &str) -> Result<GitResult> {
    git_command(&["config", key, value], Some(repo_path))
}

// ---------------------------------------------------------------
// Error formatting
// ---------------------------------------------------------------

/// Enhanced error message for git failures
pub fn enhanced_git_error(operation: &str, result: &GitResult, context: Option<&str>) -> String {
    let context_str = context.map_or(String::new(), |c| format!(" ({})", c));
    format!(
        "Git {} failed{}: {}\nCommand output: {}",
        operation,
        context_str,
        result.stderr.trim(),
        result.stdout.trim()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_git_command_success() {
        let result = git_command(&["--version"], None).unwrap();
        assert!(result.is_success());
        assert!(result.stdout.contains("git version"));
    }

    #[test]
    fn test_git_command_failure() {
        let result = git_command(&["invalid-command"], None).unwrap();
        assert!(!result.is_success());
        assert!(!result.stderr.is_empty());
    }

    #[test]
    fn test_git_command_hard_timeout_kills_hung_process() {
        // git's `ext::` remote helper transport runs an arbitrary command as
        // the "transport" -- `sleep 5` blocks for 5s with zero network I/O,
        // giving a deterministic hang to test the kill path against.
        let start = Instant::now();
        let result = git_command_with_timeout(
            &[
                "-c",
                "protocol.ext.allow=always",
                "ls-remote",
                "ext::sleep 5",
            ],
            None,
            Duration::from_millis(300),
            &[],
        );

        assert!(start.elapsed() < Duration::from_secs(2));
        let err = result.unwrap_err();
        assert!(err.to_string().contains("timed out"));
    }

    #[test]
    fn test_resolve_git_command_timeout_default() {
        assert_eq!(
            resolve_git_command_timeout(None),
            Duration::from_secs(DEFAULT_GIT_COMMAND_HARD_TIMEOUT_SECS)
        );
    }

    #[test]
    fn test_resolve_git_low_speed_args_disabled_by_default() {
        // No user config at all, and a user config with the [network]
        // table but neither low-speed field set, must both produce no args:
        // low-speed detection is opt-in.
        assert!(resolve_git_low_speed_args(None).is_empty());

        let user_config = crate::config::UserConfig::default();
        assert!(resolve_git_low_speed_args(Some(&user_config)).is_empty());
    }

    #[test]
    fn test_resolve_git_low_speed_args_config_override() {
        let user_config = crate::config::UserConfig {
            network: crate::config::NetworkConfig {
                low_speed_limit: Some(1000),
                low_speed_time_secs: Some(30),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            resolve_git_low_speed_args(Some(&user_config)),
            vec![
                "-c".to_string(),
                "http.lowSpeedLimit=1000".to_string(),
                "-c".to_string(),
                "http.lowSpeedTime=30".to_string(),
            ]
        );
    }

    #[test]
    fn test_resolve_git_low_speed_args_partial_config() {
        // Only one of the two values set: only the corresponding -c flag is
        // emitted, letting git fall back to its own default for the other.
        let user_config = crate::config::UserConfig {
            network: crate::config::NetworkConfig {
                low_speed_limit: Some(500),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            resolve_git_low_speed_args(Some(&user_config)),
            vec!["-c".to_string(), "http.lowSpeedLimit=500".to_string()]
        );
    }

    #[test]
    fn test_resolve_git_command_timeout_config_override() {
        let user_config = crate::config::UserConfig {
            network: crate::config::NetworkConfig {
                git_timeout_secs: Some(120),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            resolve_git_command_timeout(Some(&user_config)),
            Duration::from_secs(120)
        );
    }

    #[test]
    fn test_enhanced_git_error() {
        let result = GitResult {
            success: false,
            stdout: "some output".to_string(),
            stderr: "error message".to_string(),
        };

        let error_msg = enhanced_git_error("clone", &result, Some("test context"));
        assert!(error_msg.contains("Git clone failed"));
        assert!(error_msg.contains("test context"));
        assert!(error_msg.contains("error message"));
    }

    #[test]
    fn test_normalize_git_url() {
        assert_eq!(
            normalize_git_url("https://github.com/u-boot/u-boot.git"),
            "https://github.com/u-boot/u-boot"
        );
        assert_eq!(
            normalize_git_url("https://github.com/u-boot/u-boot.git/"),
            "https://github.com/u-boot/u-boot"
        );
        assert_eq!(
            normalize_git_url("https://GitHub.com/U-Boot/U-Boot.GIT"),
            "https://github.com/u-boot/u-boot"
        );
        assert_eq!(
            normalize_git_url("git@github.com:org/repo.git"),
            "git@github.com:org/repo"
        );
        assert_eq!(
            normalize_git_url("  https://example.com/repo  "),
            "https://example.com/repo"
        );
    }

    #[test]
    fn test_normalize_git_url_collapses_repeated_slashes() {
        let cases = [
            // Path slashes collapse, the scheme's :// is kept.
            (
                "https://github.com/org//repo",
                "https://github.com/org/repo",
            ),
            (
                "https://github.com//org///repo.git//",
                "https://github.com/org/repo",
            ),
            (
                "ssh://git@host:22//org//repo.git",
                "ssh://git@host:22/org/repo",
            ),
            // file:// + absolute path: the path's leading / stays single.
            ("file:///abs/path/repo", "file:///abs/path/repo"),
            ("file:///abs//path/repo.git", "file:///abs/path/repo"),
            ("file:////abs/path/repo", "file:///abs/path/repo"),
            // scp-style
            ("git@github.com:org//repo.git", "git@github.com:org/repo"),
            ("git@host:/abs//repo", "git@host:/abs/repo"),
            // Plain paths, with a UNC-style // prefix preserved.
            ("/abs//path/repo.git", "/abs/path/repo"),
            ("//server/share//repo", "//server/share/repo"),
        ];
        for (input, expected) in cases {
            assert_eq!(normalize_git_url(input), expected, "input: {}", input);
        }
        // A file:// URL with an absolute path is not the host-relative
        // file://abs/... form.
        assert_ne!(
            normalize_git_url("file:///abs/repo"),
            normalize_git_url("file://abs/repo")
        );
    }

    #[test]
    fn test_hash_url() {
        let hash1 = hash_url("https://github.com/u-boot/u-boot.git");
        assert_eq!(hash1.len(), 8);
        // Same URL should produce same hash
        assert_eq!(hash1, hash_url("https://github.com/u-boot/u-boot.git"));
        // Different URL should produce different hash
        let hash2 = hash_url("https://github.com/analogdevicesinc/u-boot-xlnx.git");
        assert_ne!(hash1, hash2);
        // URLs that normalize to same should produce same hash
        assert_eq!(
            hash_url("https://github.com/u-boot/u-boot.git"),
            hash_url("https://github.com/u-boot/u-boot.git/")
        );
        // A doubled slash, e.g. from `${{ BASE }}/repo` with a BASE ending
        // in `/`, must not give a separate mirror.
        assert_eq!(
            hash_url("https://github.com/u-boot/u-boot.git"),
            hash_url("https://github.com/u-boot//u-boot.git")
        );
        assert_eq!(
            hash_url("git@github.com:org/repo.git"),
            hash_url("git@github.com:org//repo")
        );
        assert_eq!(
            hash_url("file:///srv/git/repo"),
            hash_url("file:///srv//git/repo.git")
        );
        // Unchanged for an already-normal URL, so existing mirrors keep
        // their hash.
        assert_eq!(hash_url("https://github.com/u-boot/u-boot"), "d92ef881");
        // Test specific URLs from test cases
        let hash_analog = hash_url("https://github.com/analogdevicesinc/u-boot-xlnx.git");
        let hash_someorg = hash_url("https://github.com/someorg/u-boot-xlnx.git");
        assert_ne!(
            hash_analog, hash_someorg,
            "Different orgs should have different hashes"
        );
    }

    #[test]
    fn test_extract_org_and_repo() {
        assert_eq!(
            extract_org_and_repo("https://github.com/u-boot/u-boot.git"),
            "u-boot-u-boot"
        );
        assert_eq!(
            extract_org_and_repo("https://github.com/analogdevicesinc/u-boot-xlnx.git"),
            "analogdevicesinc-u-boot-xlnx"
        );
        assert_eq!(
            extract_org_and_repo("git@github.com:org/repo.git"),
            "org-repo"
        );
    }

    #[test]
    fn test_resolve_fetch_refspec_explicit_refs_heads() {
        let refs = vec![
            ("abc123".to_string(), "refs/heads/main".to_string()),
            ("def456".to_string(), "refs/tags/v1.0.0".to_string()),
        ];

        // Explicit refs/heads/ — SHA resolved from ls-remote
        let (fetch, update, sha) = resolve_fetch_refspec(&refs, "refs/heads/main");
        assert_eq!(fetch, "refs/heads/main");
        assert_eq!(update, "refs/heads/main");
        assert_eq!(sha, Some("abc123".to_string()));

        // Explicit refs/heads/ not in ls-remote — SHA is None
        let (fetch, update, sha) = resolve_fetch_refspec(&refs, "refs/heads/missing");
        assert_eq!(fetch, "refs/heads/missing");
        assert_eq!(update, "refs/heads/missing");
        assert_eq!(sha, None);
    }

    #[test]
    fn test_resolve_fetch_refspec_explicit_refs_tags() {
        let refs = vec![
            ("abc123".to_string(), "refs/heads/main".to_string()),
            ("def456".to_string(), "refs/tags/v1.0.0".to_string()),
        ];

        let (fetch, update, sha) = resolve_fetch_refspec(&refs, "refs/tags/v1.0.0");
        assert_eq!(fetch, "refs/tags/v1.0.0");
        assert_eq!(update, "refs/tags/v1.0.0");
        assert_eq!(sha, Some("def456".to_string()));

        let (fetch, update, sha) = resolve_fetch_refspec(&refs, "refs/tags/missing");
        assert_eq!(fetch, "refs/tags/missing");
        assert_eq!(update, "refs/tags/missing");
        assert_eq!(sha, None);
    }

    #[test]
    fn test_resolve_fetch_refspec_short_names() {
        let refs = vec![
            ("abc123".to_string(), "refs/heads/main".to_string()),
            ("def456".to_string(), "refs/tags/v1.0.0".to_string()),
        ];

        // Short branch name
        let (fetch, update, sha) = resolve_fetch_refspec(&refs, "main");
        assert_eq!(fetch, "refs/heads/main");
        assert_eq!(update, "refs/heads/main");
        assert_eq!(sha, Some("abc123".to_string()));

        // Short tag name
        let (fetch, update, sha) = resolve_fetch_refspec(&refs, "v1.0.0");
        assert_eq!(fetch, "refs/tags/v1.0.0");
        assert_eq!(update, "refs/tags/v1.0.0");
        assert_eq!(sha, Some("def456".to_string()));

        // Commit SHA fallthrough
        let (fetch, update, sha) = resolve_fetch_refspec(&refs, "deadbeef");
        assert_eq!(fetch, "deadbeef");
        assert_eq!(update, "refs/heads/trunk");
        assert_eq!(sha, None);
    }

    #[test]
    fn test_ls_remote_format() {
        // Test with a known public repository
        if let Ok(refs) = ls_remote("https://github.com/git/git.git", true, false) {
            assert!(!refs.is_empty());
            // Check that we get proper ref format
            assert!(refs.iter().any(|(_, r)| r.starts_with("refs/heads/")));
        }
    }

    #[test]
    fn test_fetch_tags_functionality() {
        use std::fs;
        use tempfile::tempdir;

        let temp_dir = tempdir().unwrap();
        let upstream_dir = temp_dir.path().join("upstream");
        let mirror_dir = temp_dir.path().join("mirror");

        // Create upstream repository with a tag
        fs::create_dir_all(&upstream_dir).unwrap();
        init_repo(&upstream_dir, false).unwrap();

        config(&upstream_dir, "user.name", "Test User").unwrap();
        config(&upstream_dir, "user.email", "test@example.com").unwrap();

        fs::write(upstream_dir.join("file.txt"), "test content\n").unwrap();
        add_all(&upstream_dir).unwrap();
        commit(&upstream_dir, "Initial commit").unwrap();
        create_tag(&upstream_dir, "v1.0.0").unwrap();

        // Create bare clone (mirror)
        clone_bare(&path_to_file_url(&upstream_dir), &mirror_dir).unwrap();

        // Verify tag was cloned
        let tags = list_local_tags(&mirror_dir).unwrap();
        assert!(
            tags.contains(&"v1.0.0".to_string()),
            "Tag v1.0.0 should be present after clone --bare"
        );

        // Add another tag to upstream
        fs::write(upstream_dir.join("file2.txt"), "more content\n").unwrap();
        add_all(&upstream_dir).unwrap();
        commit(&upstream_dir, "Second commit").unwrap();
        create_tag(&upstream_dir, "v2.0.0").unwrap();

        // Test fetch_all_with_tags
        let result = fetch_all_with_tags(&mirror_dir).unwrap();
        assert!(result.is_success(), "fetch_all_with_tags should succeed");

        // Verify new tag was fetched
        let updated_tags = list_local_tags(&mirror_dir).unwrap();
        assert!(
            updated_tags.contains(&"v1.0.0".to_string()),
            "Original tag should still be present"
        );
        assert!(
            updated_tags.contains(&"v2.0.0".to_string()),
            "New tag should be fetched"
        );

        // Test fetch_tags specifically
        fs::write(upstream_dir.join("file3.txt"), "even more content\n").unwrap();
        add_all(&upstream_dir).unwrap();
        commit(&upstream_dir, "Third commit").unwrap();
        create_tag(&upstream_dir, "v3.0.0").unwrap();

        let tags_result = fetch_tags(&mirror_dir, Some("origin")).unwrap();
        assert!(tags_result.is_success(), "fetch_tags should succeed");

        let final_tags = list_local_tags(&mirror_dir).unwrap();
        assert!(
            final_tags.contains(&"v3.0.0".to_string()),
            "Latest tag should be fetched via fetch_tags"
        );
        assert_eq!(final_tags.len(), 3, "Should have all three tags");
    }
}
