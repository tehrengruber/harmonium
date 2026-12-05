//! The git operations harmonium needs: what a repository's branches are,
//! and creating, checking and removing the worktrees agents work in.
//!
//! Everything goes through the `git` CLI, so what harmonium does is what a
//! person could have typed, and works with whatever git the user has.

use anyhow::{anyhow, bail, Context as _, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::state::data_dir;

pub(crate) fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .with_context(|| format!("running git {args:?} in {}", repo.display()))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn is_git_repo(path: &Path) -> bool {
    git(path, &["rev-parse", "--git-dir"]).is_ok()
}

pub(crate) fn local_branches(repo: &Path) -> Vec<String> {
    git(repo, &["branch", "--format=%(refname:short)"])
        .map(|s| s.lines().map(|l| l.trim().to_string()).collect())
        .unwrap_or_default()
}

pub(crate) fn remote_branches(repo: &Path) -> Vec<String> {
    git(repo, &["branch", "-r", "--format=%(refname:short)"])
        .map(|s| {
            s.lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.contains("HEAD"))
                .collect()
        })
        .unwrap_or_default()
}

pub fn default_branch(repo: &Path) -> String {
    if let Ok(head) = git(repo, &["symbolic-ref", "refs/remotes/origin/HEAD"]) {
        if let Some(name) = head.trim().strip_prefix("refs/remotes/origin/") {
            return name.to_string();
        }
    }
    let locals = local_branches(repo);
    for candidate in ["main", "master"] {
        if locals.iter().any(|b| b == candidate) {
            return candidate.to_string();
        }
    }
    git(repo, &["rev-parse", "--abbrev-ref", "HEAD"])
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "main".to_string())
}

pub(crate) fn sanitize_for_path(branch: &str) -> String {
    branch
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Directory under which harmonium places worktrees for `repo`: its name,
/// and a hash of its path to keep two repositories of one name apart.
///
/// FNV-1a over the path's bytes, not `DefaultHasher`, whose algorithm is
/// left unspecified and may change with any Rust release — moving every
/// new worktree somewhere else after a toolchain update. (Existing ones are
/// found through `git worktree list`, wherever they are.)
pub(crate) fn worktrees_dir(repo: &Path) -> PathBuf {
    use std::os::unix::ffi::OsStrExt as _;
    let hash = repo
        .as_os_str()
        .as_bytes()
        .iter()
        .fold(0x811c_9dc5_u32, |hash, byte| {
            (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
        });
    let name = repo
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".into());
    data_dir()
        .join("worktrees")
        .join(format!("{name}-{hash:08x}"))
}

/// Find an existing worktree that has `branch` checked out. Git enforces one
/// worktree per branch, so if one exists we must reuse it.
pub(crate) fn existing_worktree_for_branch(repo: &Path, branch: &str) -> Option<PathBuf> {
    let out = git(repo, &["worktree", "list", "--porcelain"]).ok()?;
    let mut current_path: Option<PathBuf> = None;
    for line in out.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            current_path = Some(PathBuf::from(p));
        } else if let Some(b) = line.strip_prefix("branch ") {
            let short = b.strip_prefix("refs/heads/").unwrap_or(b);
            if short == branch {
                return current_path.clone();
            }
        }
    }
    None
}

/// Whether `workdir` has uncommitted work: staged, modified or untracked
/// files. Ignored files don't count — build output shouldn't pin a worktree
/// down. This is the same question `git worktree remove` asks before it
/// refuses, asked early so the refusal can be explained.
pub fn is_dirty(workdir: &Path) -> Result<bool> {
    Ok(!git(workdir, &["status", "--porcelain"])?.trim().is_empty())
}

/// Delete the worktree at `workdir`, both its directory and the metadata
/// `repo` keeps for it. The **branch is left alone**: its commits are what the
/// work actually is, and they stay reachable once the checkout is gone.
pub fn remove_worktree(repo: &Path, workdir: &Path) -> Result<()> {
    git(repo, &["worktree", "remove", &workdir.to_string_lossy()])?;
    Ok(())
}

pub(crate) fn branch_exists_locally(repo: &Path, branch: &str) -> bool {
    git(
        repo,
        &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
    )
    .is_ok()
}

pub(crate) fn remote_ref_for_branch(repo: &Path, branch: &str) -> Option<String> {
    let remotes = remote_branches(repo);
    remotes
        .into_iter()
        .find(|r| r.split_once('/').map(|(_, b)| b == branch).unwrap_or(false))
}

/// Bring `origin` up to date, so what the base branch is measured against
/// is current rather than whenever it was last fetched.
///
/// A repository with no `origin` is nothing to do rather than a failure —
/// a worktree off a purely local branch cannot be behind anything.
pub fn fetch_origin(repo: &Path) -> Result<()> {
    let remotes = git(repo, &["remote"]).unwrap_or_default();
    if !remotes.lines().any(|remote| remote.trim() == "origin") {
        return Ok(());
    }
    git(repo, &["fetch", "--quiet", "origin"])
        .map(|_| ())
        .context("fetching origin")
}

/// How many commits `origin/<branch>` has that `branch` does not.
///
/// `None` when there is nothing to compare against — no such remote branch,
/// or no remote at all. Zero and `None` are deliberately different: one
/// means up to date, the other means unknowable, and only the first is
/// something to report as fine.
pub fn commits_behind_origin(repo: &Path, branch: &str) -> Option<usize> {
    let remote = format!("refs/remotes/origin/{branch}");
    git(repo, &["rev-parse", "--verify", "--quiet", &remote]).ok()?;
    let range = format!("{branch}..origin/{branch}");
    git(repo, &["rev-list", "--count", &range])
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// What a new branch off `base` starts from: the local branch, or else the
/// remote one of that name (`origin/x`, or `x` found on a remote), which a
/// fetch has just brought up to date.
pub fn base_start_point(repo: &Path, base: &str) -> Result<String> {
    if branch_exists_locally(repo, base) {
        return Ok(base.to_string());
    }
    let remotes = remote_branches(repo);
    if remotes.iter().any(|remote| remote == base) {
        return Ok(base.to_string());
    }
    remote_ref_for_branch(repo, base)
        .ok_or_else(|| anyhow!("base branch `{base}` not found locally or on any remote"))
}
