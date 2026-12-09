//! Whether one agent's work is in another agent's checkout, asked of git
//! rather than of either agent — and, of GitHub, whether its branch still
//! has a pull request waiting to be merged.

use std::path::Path;
use std::process::Command;

use crate::extension::AgentInfo;

/// The commit `into` has checked out, if it contains everything `agent`
/// has committed: the HEAD of its worktree and the tip of its branch, which
/// differ when the worktree is on something else — and if its branch has no
/// open pull request, whose merge would otherwise still be to come.
/// Otherwise why not.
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
    open_pull_request(&agent.workdir, branch)?;
    Ok(target)
}

/// An error naming the open pull request of `branch`, if it has one. Without
/// `gh` or a GitHub remote there is no pull request to wait for; when `gh`
/// cannot tell otherwise, nothing is assumed.
fn open_pull_request(dir: &Path, branch: &str) -> Result<(), String> {
    // Asked of git first: `gh` wants to be logged in before it looks at the
    // remotes at all, and a repository GitHub doesn't host needs no login.
    if !has_github_remote(dir)? {
        return Ok(());
    }
    let out = match Command::new("gh")
        .args(["pr", "list", "--state", "open", "--head", branch])
        .args([
            "--json",
            "number,url",
            "--jq",
            ".[] | \"#\\(.number) \\(.url)\"",
        ])
        .current_dir(dir)
        .output()
    {
        Ok(out) => out,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("cannot run gh: {error}")),
    };
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        if stderr.contains("none of the git remotes") || stderr.contains("no git remotes") {
            return Ok(());
        }
        return Err(format!(
            "cannot tell whether branch {branch} has an open pull request: {}",
            stderr.trim()
        ));
    }
    let prs = String::from_utf8_lossy(&out.stdout);
    let prs: Vec<&str> = prs
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if prs.is_empty() {
        return Ok(());
    }
    Err(format!(
        "branch {branch} has an open pull request ({}): it is to be merged there, not closed",
        prs.join(", ")
    ))
}

/// Whether a remote of the repository at `dir` is on github.com, or on the
/// host `GH_HOST` names for GitHub Enterprise.
fn has_github_remote(dir: &Path) -> Result<bool, String> {
    let out = git(dir, &["config", "--get-regexp", r"^remote\..*\.url$"])?;
    // Exit code 1: no remote at all.
    if !out.status.success() {
        return Ok(false);
    }
    let hosts: Vec<String> = std::iter::once("github.com".to_string())
        .chain(std::env::var("GH_HOST").ok().filter(|h| !h.is_empty()))
        .collect();
    let urls = String::from_utf8_lossy(&out.stdout);
    Ok(urls
        .lines()
        .filter_map(|line| line.split_once(' ').map(|(_, url)| url))
        .any(|url| hosts.iter().any(|host| url_host_is(url, host))))
}

/// Whether `url` — `https://host/…`, `ssh://user@host:port/…` or scp-like
/// `user@host:…` — is on `host`.
fn url_host_is(url: &str, host: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', ':']).next().unwrap_or_default();
    let name = authority.rsplit('@').next().unwrap_or_default();
    name.eq_ignore_ascii_case(host)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_github_remote_there_is_no_pull_request_to_wait_for() {
        let dir = crate::state::data_dir().join(format!("pr-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]).unwrap();
        assert_eq!(open_pull_request(&dir, "feature"), Ok(()));
        git(&dir, &["remote", "add", "origin", "/nowhere/at/all"]).unwrap();
        assert_eq!(open_pull_request(&dir, "feature"), Ok(()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_remote_is_on_github_by_its_host_only() {
        for url in [
            "https://github.com/o/r.git",
            "git@github.com:o/r.git",
            "ssh://git@github.com:22/o/r.git",
            "https://user@GitHub.com/o/r",
        ] {
            assert!(url_host_is(url, "github.com"), "{url}");
        }
        for url in [
            "/nowhere/at/all",
            "https://gitlab.com/github.com/r.git",
            "git@notgithub.com:o/r.git",
            "https://github.com.evil.example/o/r",
        ] {
            assert!(!url_host_is(url, "github.com"), "{url}");
        }
    }
}
