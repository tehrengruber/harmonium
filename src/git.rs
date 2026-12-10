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
    let hash = repo
        .as_os_str()
        .as_encoded_bytes()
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

/// Why harmonium locks an agent's worktree, as `git worktree list` shows it.
pub(crate) fn lock_reason(agent: &str) -> String {
    format!("harmonium agent {agent}")
}

/// Lock the worktree at `workdir`, so no `git worktree prune` deletes its
/// record — `git gc --auto` runs one after commits, fetches and merges.
/// An agent's sandbox mounts the shared `.git` but only its own worktree,
/// so to it every other agent's worktree looks gone, and an unlocked one
/// would be pruned from under its agent. Already locked counts as done.
pub(crate) fn lock_worktree(repo: &Path, workdir: &Path, reason: &str) -> Result<()> {
    let path = workdir.to_string_lossy();
    match git(repo, &["worktree", "lock", "--reason", reason, &path]) {
        Err(error) if !format!("{error:#}").contains("already locked") => Err(error),
        _ => Ok(()),
    }
}

/// Lock the worktrees of agents created before harmonium locked them, in
/// the background: one `git` per agent is not worth delaying the window for.
/// Agents in the repository's own checkout have no worktree to lock.
pub fn lock_agent_worktrees(state: &crate::state::AppState) {
    let worktrees: Vec<_> = state
        .projects
        .iter()
        .flat_map(|project| {
            project
                .agents
                .iter()
                .filter(|agent| agent.branch.is_some() && agent.workdir != project.path)
                .map(|agent| {
                    (
                        project.path.clone(),
                        agent.workdir.clone(),
                        agent.name.clone(),
                    )
                })
        })
        .collect();
    std::thread::spawn(move || {
        for (repo, workdir, name) in worktrees {
            if !workdir.is_dir() || worktree_lock(&repo, &workdir).is_some() {
                continue;
            }
            match lock_worktree(&repo, &workdir, &lock_reason(&name)) {
                Ok(()) => crate::log::info(format!("agent {name}: worktree locked")),
                Err(error) => crate::log::info(format!(
                    "agent {name}: cannot lock worktree {}: {error:#}",
                    workdir.display()
                )),
            }
        }
    });
}

/// The reason `workdir` is locked with, if it is.
pub(crate) fn worktree_lock(repo: &Path, workdir: &Path) -> Option<String> {
    let out = git(repo, &["worktree", "list", "--porcelain"]).ok()?;
    let target = crate::platform::real_path(workdir.to_path_buf());
    let mut here = false;
    for line in out.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            here = crate::platform::real_path(PathBuf::from(p)) == target;
        } else if here && (line == "locked" || line.starts_with("locked ")) {
            return Some(line["locked".len()..].trim().to_string());
        }
    }
    None
}

/// Delete the worktree at `workdir`, both its directory and the metadata
/// `repo` keeps for it. The **branch is left alone**: its commits are what the
/// work actually is, and they stay reachable once the checkout is gone.
///
/// Unlocks it first, since git refuses to remove a locked worktree, and
/// locks it again if git refuses anyway (uncommitted changes), so a refused
/// removal leaves it protected as before.
pub fn remove_worktree(repo: &Path, workdir: &Path) -> Result<()> {
    let path = workdir.to_string_lossy();
    let lock = worktree_lock(repo, workdir);
    if lock.is_some() {
        git(repo, &["worktree", "unlock", &path])?;
    }
    let removed = git(repo, &["worktree", "remove", &path]);
    if let (Err(_), Some(reason)) = (&removed, &lock) {
        let _ = lock_worktree(repo, workdir, reason);
    }
    removed.map(drop)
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

/// The repository's configured remotes, in the order git lists them.
pub fn remotes(repo: &Path) -> Vec<String> {
    git(repo, &["remote"])
        .map(|s| {
            s.lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// The remote a new task fetches and measures its base against unless told
/// otherwise: `origin` when there is one, else the first configured.
pub fn default_remote(remotes: &[String]) -> Option<&str> {
    remotes
        .iter()
        .find(|remote| *remote == "origin")
        .or(remotes.first())
        .map(String::as_str)
}

/// Bring `remote` up to date, so what the base branch is measured against
/// is current rather than whenever it was last fetched.
pub fn fetch_remote(repo: &Path, remote: &str) -> Result<()> {
    git(repo, &["fetch", "--quiet", remote])
        .map(|_| ())
        .with_context(|| format!("fetching {remote}"))
}

/// How many commits `<remote>/<branch>` has that `branch` does not.
///
/// `None` when there is nothing to compare against — no such remote branch,
/// or no such remote at all. Zero and `None` are deliberately different: one
/// means up to date, the other means unknowable, and only the first is
/// something to report as fine.
pub fn commits_behind_remote(repo: &Path, remote: &str, branch: &str) -> Option<usize> {
    let tracking = format!("refs/remotes/{remote}/{branch}");
    git(repo, &["rev-parse", "--verify", "--quiet", &tracking]).ok()?;
    let range = format!("{branch}..{remote}/{branch}");
    git(repo, &["rev-list", "--count", &range])
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Fast-forward `branch` to `<remote>/<branch>`, refusing anything that is
/// not a fast-forward. Where the branch is checked out, its worktree moves
/// along with it, uncommitted changes carried as `git merge --ff-only`
/// carries them, or refused when they would be overwritten.
pub fn fast_forward_branch(repo: &Path, remote: &str, branch: &str) -> Result<()> {
    let upstream = format!("refs/remotes/{remote}/{branch}");
    match existing_worktree_for_branch(repo, branch) {
        Some(workdir) => git(&workdir, &["merge", "--ff-only", "--quiet", &upstream]),
        None => git(
            repo,
            &[
                "fetch",
                "--quiet",
                ".",
                &format!("{upstream}:refs/heads/{branch}"),
            ],
        ),
    }
    .map(|_| ())
    .with_context(|| format!("fast-forwarding {branch} to {remote}/{branch}"))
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
