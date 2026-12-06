//! Whether one agent's work is in another agent's checkout, asked of git
//! rather than of either agent.

use std::path::Path;
use std::process::Command;

use crate::extension::AgentInfo;

/// The commit `into` has checked out, if it contains everything `agent`
/// has committed: the HEAD of its worktree and the tip of its branch, which
/// differ when the worktree is on something else. Otherwise why not.
pub fn merged_into(agent: &AgentInfo, into: &AgentInfo) -> Result<String, String> {
    if agent.id == into.id {
        return Err("that is this agent".into());
    }
    if agent.project_path != into.project_path {
        return Err(format!(
            "{} is in project {}, not in this agent's {}",
            into.name, into.project, agent.project
        ));
    }
    let branch = match &agent.branch {
        Some(branch) if agent.workdir != agent.project_path => branch,
        _ => {
            return Err(
                "this agent works in the repository's own checkout, not on a branch \
                        of its own, so it has nothing to be merged"
                    .into(),
            )
        }
    };
    if agent.workdir == into.workdir {
        return Err(format!("{} works in this agent's own checkout", into.name));
    }
    let target = rev_parse(&into.workdir, "HEAD")
        .map_err(|error| format!("cannot read {}'s checkout: {error}", into.name))?;
    let own = [
        (
            "this agent's HEAD".to_string(),
            rev_parse(&agent.workdir, "HEAD")?,
        ),
        (
            format!("branch {branch}"),
            rev_parse(&agent.workdir, &format!("refs/heads/{branch}"))?,
        ),
    ];
    for (what, commit) in own {
        if !is_ancestor(&agent.workdir, &commit, &target)? {
            return Err(format!(
                "{what} ({}) is not merged into {}: its checkout ({}{}) does not contain it",
                short(&commit),
                into.name,
                into.branch
                    .as_deref()
                    .map(|b| format!("{b} at "))
                    .unwrap_or_default(),
                short(&target),
            ));
        }
    }
    Ok(target)
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(12)]
}

fn git(dir: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|error| format!("cannot run git: {error}"))
}

fn rev_parse(dir: &Path, what: &str) -> Result<String, String> {
    let out = git(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{what}^{{commit}}"),
        ],
    )?;
    if !out.status.success() {
        return Err(format!("git finds no {what} in {}", dir.display()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn is_ancestor(dir: &Path, commit: &str, of: &str) -> Result<bool, String> {
    let out = git(dir, &["merge-base", "--is-ancestor", commit, of])?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(format!(
            "git merge-base failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}
