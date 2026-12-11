//! What a review asks of git (and of `gh` for a pull request's base).
//! Blocking: run it off the UI thread.
//!
//! Read through libgit2, so nothing is parsed out of a command's output.
//! Fetching is the exception: it is the git command's, which has the
//! user's credentials and configuration.

use std::path::Path;
use std::process::Command;

use anyhow::{anyhow, bail, Context as _, Result};
use git2::Repository;
use serde::{Deserialize, Serialize};

/// A commit the agent's changes can be measured against.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "kind", content = "ref")]
pub enum Base {
    /// The base branch of the branch's pull request.
    #[default]
    PullRequest,
    /// The project's default branch.
    DefaultBranch,
    /// The last commit: uncommitted changes only.
    Head,
    /// The branch the checked-out branch tracks.
    Upstream,
    /// Anything `git rev-parse` understands.
    Ref(String),
}

impl Base {
    /// Whether it is measured from the latest commit the branch shares
    /// with it unless the user says otherwise: the bases a branch is
    /// usually merged into.
    pub fn common_by_default(&self) -> bool {
        matches!(self, Base::PullRequest | Base::DefaultBranch)
    }
}

/// A [`Base`], found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedBase {
    pub commit: String,
    /// The base as people say it: `origin/main`, `HEAD`, a ref as typed.
    pub label: String,
    /// Something the user should know about how it was found.
    pub note: Option<String>,
}

/// Find `base` for the branch checked out in `workdir`. With `common`, a
/// branch is measured from where it forked, so commits made on the other
/// side since are not counted as its own; without, from the base as it is.
/// With `fetch`, `origin`'s copy is brought up to date first.
/// `pull_request` is what [`pull_request_base`] found.
pub fn resolve_base(
    workdir: &Path,
    base: &Base,
    common: bool,
    default_branch: &str,
    pull_request: &Result<String>,
    fetch: bool,
) -> Result<ResolvedBase> {
    let repo = open(workdir)?;
    let branch = match base {
        Base::Head => {
            return Ok(ResolvedBase {
                commit: commit_of(&repo, "HEAD")?.to_string(),
                label: "HEAD".into(),
                note: None,
            })
        }
        Base::Ref(reference) => {
            let commit = commit_of(&repo, reference)
                .with_context(|| format!("`{reference}` is not a commit here"))?;
            return Ok(ResolvedBase {
                commit: measured(&repo, commit, common)?.to_string(),
                label: reference.clone(),
                note: None,
            });
        }
        Base::Upstream => return forked_from_upstream(workdir, common, fetch),
        Base::DefaultBranch => default_branch.to_string(),
        Base::PullRequest => match pull_request {
            Ok(branch) => return newest_fork(workdir, branch, common, fetch),
            Err(error) => {
                let mut found = forked_from(workdir, default_branch, common, fetch)?;
                let instead = format!("{error:#}; comparing against {default_branch} instead");
                found.note = Some(match found.note {
                    Some(more) => format!("{instead}. Also, {more}"),
                    None => instead,
                });
                return Ok(found);
            }
        },
    };
    forked_from(workdir, &branch, common, fetch)
}

/// Where the branch forked from `branch`: the local branch of that name,
/// or without one `origin`'s copy, brought up to date first with `fetch`.
fn forked_from(workdir: &Path, branch: &str, common: bool, fetch: bool) -> Result<ResolvedBase> {
    // The branch as it is here: what the user means by `main`, whatever
    // origin has since.
    let repo = open(workdir)?;
    if commit_of(&repo, &format!("refs/heads/{branch}")).is_ok() {
        let tip = commit_of(&repo, &format!("refs/heads/{branch}"))?;
        let commit = measured(&repo, tip, common)?;
        return Ok(ResolvedBase {
            commit: commit.to_string(),
            label: branch.to_string(),
            note: None,
        });
    }
    // Without one, origin's copy, brought up to date first.
    let mut note = None;
    if fetch && repo.find_remote("origin").is_ok() {
        if let Err(error) = git(workdir, &["fetch", "--quiet", "origin", branch]) {
            note = Some(format!(
                "could not fetch {branch} from origin, so this compares against the copy from \
                 the last fetch: {error:#}"
            ));
        }
    }
    // Opened again: the fetch has just moved refs under the last one.
    let repo = open(workdir)?;
    let remote = format!("origin/{branch}");
    let commit = commit_of(&repo, &remote)
        .with_context(|| format!("there is no branch {branch} here or on origin"))?;
    Ok(ResolvedBase {
        commit: measured(&repo, commit, common)?.to_string(),
        label: remote,
        note,
    })
}

/// The newest commit the branch shares with `branch`, here or on
/// `origin` (fetched first with `fetch`): the pull request's changes alone,
/// whichever copy of its base the branch was last brought up to date with.
/// Without `common`, the newer of the two copies as they are.
fn newest_fork(workdir: &Path, branch: &str, common: bool, fetch: bool) -> Result<ResolvedBase> {
    let mut note = None;
    if fetch && open(workdir)?.find_remote("origin").is_ok() {
        if let Err(error) = git(workdir, &["fetch", "--quiet", "origin", branch]) {
            note = Some(format!(
                "could not fetch {branch} from origin, so this compares against the copy from \
                 the last fetch: {error:#}"
            ));
        }
    }
    // Opened after the fetch, which has just moved refs.
    let repo = open(workdir)?;
    let remote = format!("origin/{branch}");
    let forks = [
        (format!("refs/heads/{branch}"), branch.to_string()),
        (format!("refs/remotes/{remote}"), remote),
    ]
    .into_iter()
    .filter_map(|(full, label)| {
        let fork = measured(&repo, commit_of(&repo, &full).ok()?, common).ok()?;
        Some((fork, label))
    });
    let mut newest: Option<(git2::Oid, String)> = None;
    for (fork, label) in forks {
        newest = Some(match newest {
            // On a tie, the copy here: the one listed first.
            Some(found) if !newer(&repo, fork, found.0)? => found,
            _ => (fork, label),
        });
    }
    let (fork, label) =
        newest.with_context(|| format!("there is no branch {branch} here or on origin"))?;
    Ok(ResolvedBase {
        commit: fork.to_string(),
        label,
        note,
    })
}

/// Whether `commit` comes after `than`: descends from it, or, on sides
/// apart, was committed later.
fn newer(repo: &Repository, commit: git2::Oid, than: git2::Oid) -> Result<bool> {
    if commit == than {
        return Ok(false);
    }
    if repo.graph_descendant_of(commit, than)? {
        return Ok(true);
    }
    if repo.graph_descendant_of(than, commit)? {
        return Ok(false);
    }
    let time = |oid| -> Result<i64> { Ok(repo.find_commit(oid)?.time().seconds()) };
    Ok(time(commit)? > time(than)?)
}

/// The branch the branch checked out in `workdir` tracks, as people say
/// it: `origin/main`, or `main` for a local one. None without one.
pub fn upstream(workdir: &Path) -> Option<String> {
    upstream_ref(&open(workdir).ok()?)
        .ok()
        .map(|(_, name)| name)
}

/// The full name of the branch `HEAD`'s branch tracks, and its short one.
fn upstream_ref(repo: &Repository) -> Result<(String, String)> {
    let head = repo.head().context("reading HEAD")?;
    if !head.is_branch() {
        bail!("HEAD is not on a branch, so it has no upstream");
    }
    let branch = head.name().context("the branch's name is not UTF-8")?;
    let full = repo
        .branch_upstream_name(branch)
        .with_context(|| format!("{} has no upstream", head.shorthand().unwrap_or(branch)))?;
    let full = full
        .as_str()
        .context("the upstream's name is not UTF-8")?
        .to_string();
    let short = repo
        .find_reference(&full)
        .ok()
        .and_then(|found| found.shorthand().map(str::to_string))
        .unwrap_or_else(|| {
            full.trim_start_matches("refs/remotes/")
                .trim_start_matches("refs/heads/")
                .to_string()
        });
    Ok((full, short))
}

/// Where the branch forked from the branch it tracks, or without `common`
/// that branch as it is; brought up to date first with `fetch` when it is
/// a remote's.
fn forked_from_upstream(workdir: &Path, common: bool, fetch: bool) -> Result<ResolvedBase> {
    let repo = open(workdir)?;
    let (full, short) = upstream_ref(&repo)?;
    let mut note = None;
    if fetch && full.starts_with("refs/remotes/") {
        let head = repo.head()?;
        let branch = head.name().context("the branch's name is not UTF-8")?;
        let remote = repo.branch_upstream_remote(branch)?;
        let merge = repo.branch_upstream_merge(branch)?;
        if let (Some(remote), Some(merge)) = (remote.as_str(), merge.as_str()) {
            if let Err(error) = git(workdir, &["fetch", "--quiet", remote, merge]) {
                note = Some(format!(
                    "could not fetch {short}, so this compares against the copy from the last \
                     fetch: {error:#}"
                ));
            }
        }
    }
    // Opened again: the fetch has just moved refs under the last one.
    let repo = open(workdir)?;
    let commit = commit_of(&repo, &full)
        .with_context(|| format!("the upstream {short} is not here; fetch it first"))?;
    Ok(ResolvedBase {
        commit: measured(&repo, commit, common)?.to_string(),
        label: short,
        note,
    })
}

/// The branches here, local ones first, then the remotes' (`origin/main`),
/// each sorted; a remote's `HEAD` is left out.
pub fn branches(workdir: &Path) -> Vec<String> {
    let Ok(repo) = open(workdir) else {
        return Vec::new();
    };
    let names = |kind| -> Vec<String> {
        let Ok(found) = repo.branches(Some(kind)) else {
            return Vec::new();
        };
        let mut names: Vec<String> = found
            .filter_map(|branch| branch.ok()?.0.name().ok()?.map(str::to_string))
            .filter(|name| !name.ends_with("/HEAD"))
            .collect();
        names.sort();
        names
    };
    let mut all = names(git2::BranchType::Local);
    all.extend(names(git2::BranchType::Remote));
    all
}

/// The base branch of the pull request for the branch checked out.
pub fn pull_request_base(workdir: &Path) -> Result<String> {
    let out = Command::new("gh")
        .args(["pr", "view", "--json", "baseRefName"])
        .current_dir(workdir)
        .output()
        .context("running gh")?;
    if !out.status.success() {
        bail!(
            "no pull request found for this branch: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let view: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    view["baseRefName"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("gh did not say what the pull request's base is"))
}

/// The repository whose worktree is `workdir`.
pub(super) fn open(workdir: &Path) -> Result<Repository> {
    Repository::open(workdir)
        .with_context(|| format!("opening the repository at {}", workdir.display()))
}

/// The commit `reference` names: anything `git rev-parse` understands.
pub(super) fn commit_of(repo: &Repository, reference: &str) -> Result<git2::Oid> {
    Ok(repo.revparse_single(reference)?.peel_to_commit()?.id())
}

/// `commit`, or with `common` where `HEAD` and it part.
fn measured(repo: &Repository, commit: git2::Oid, common: bool) -> Result<git2::Oid> {
    if common {
        merge_base(repo, commit)
    } else {
        Ok(commit)
    }
}

/// Where `HEAD` and `commit` part.
fn merge_base(repo: &Repository, commit: git2::Oid) -> Result<git2::Oid> {
    let head = commit_of(repo, "HEAD")?;
    repo.merge_base(commit, head)
        .context("the base has no history in common with this branch")
}

/// Who is reviewing, as the agent is told: the git `user.name`, and the
/// GitHub login when `gh` knows it.
pub fn reviewer(workdir: &Path) -> String {
    let name = open(workdir)
        .and_then(|repo| Ok(repo.config()?.get_string("user.name")?))
        .map(|name| name.trim().to_string())
        .ok()
        .filter(|name| !name.is_empty());
    let login = Command::new("gh")
        .args(["api", "user", "--jq", ".login"])
        .current_dir(workdir)
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|login| !login.is_empty());
    match (name, login) {
        (Some(name), Some(login)) => format!("{name} (@{login})"),
        (Some(name), None) => name,
        (None, Some(login)) => format!("@{login}"),
        (None, None) => "the user".into(),
    }
}

/// Run the git command in `workdir`, never taking a lock it can do
/// without: the agent may be using the repository at the same time.
pub(super) fn git(workdir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(workdir)
        .args(args)
        .output()
        .with_context(|| format!("running git {args:?} in {}", workdir.display()))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A scratch directory, gone with the test.
    pub struct Dir(pub PathBuf);

    impl Dir {
        pub fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "harmonium-review-git-{}",
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&path).unwrap();
            // As git names it: macOS's temporary directory is a symlink.
            Self(path.canonicalize().unwrap())
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            // Kept copies are read-only; their directories are not.
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub fn run(dir: &Path, args: &[&str]) -> String {
        git(dir, args).unwrap()
    }

    pub fn write(dir: &Path, path: &str, text: &str) {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    pub fn commit_all(dir: &Path, message: &str) {
        run(dir, &["add", "--all"]);
        run(dir, &["commit", "--quiet", "-m", message]);
    }

    /// The repositories a test works in, gone with it.
    pub struct Repos {
        _dir: Dir,
        /// Where upstream work is made and pushed from.
        pub seed: PathBuf,
        /// A bare repository both push to and fetch from.
        pub origin: PathBuf,
        /// The agent's clone, on `feature`.
        pub clone: PathBuf,
    }

    impl Repos {
        /// `origin`, whose `main` has one commit, and a clone working on
        /// `feature`.
        pub fn new() -> Self {
            let dir = Dir::new();
            let seed = dir.0.join("seed");
            let origin = dir.0.join("origin.git");
            let clone = dir.0.join("clone");
            std::fs::create_dir_all(&seed).unwrap();
            run(&seed, &["init", "--quiet", "--initial-branch=main"]);
            identify(&seed);
            write(&seed, "lib.rs", "one\ntwo\nthree\n");
            write(&seed, ".gitignore", "target/\n");
            commit_all(&seed, "start");
            let path = |p: &Path| p.to_str().unwrap().to_string();
            run(
                &dir.0,
                &["clone", "--quiet", "--bare", &path(&seed), &path(&origin)],
            );
            quiet(&origin);
            run(&origin, &["config", "receive.autogc", "false"]);
            run(&dir.0, &["clone", "--quiet", &path(&origin), &path(&clone)]);
            identify(&clone);
            run(&clone, &["checkout", "--quiet", "-b", "feature"]);
            Self {
                _dir: dir,
                seed,
                origin,
                clone,
            }
        }

        /// A commit on `main` upstream, pushed to `origin`.
        pub fn upstream(&self, path: &str, text: &str) {
            write(&self.seed, path, text);
            commit_all(&self.seed, path);
            run(
                &self.seed,
                &["push", "--quiet", self.origin.to_str().unwrap(), "main"],
            );
        }
    }

    fn identify(dir: &Path) {
        run(dir, &["config", "user.name", "Tester"]);
        run(dir, &["config", "user.email", "tester@localhost"]);
        quiet(dir);
    }

    /// No housekeeping behind the test's back: since git 2.47 a commit
    /// starts `git maintenance` detached, which outlives the test and, where
    /// nothing reaps orphans (a sandbox whose first process is not an init),
    /// stays behind as a zombie holding a process slot.
    fn quiet(dir: &Path) {
        run(dir, &["config", "maintenance.auto", "false"]);
        run(dir, &["config", "gc.auto", "0"]);
    }

    /// What gh says on a branch without a pull request, or without gh.
    pub fn no_pull_request() -> Result<String> {
        Err(anyhow!("no pull request found for this branch"))
    }

    fn resolve(clone: &Path, base: &Base, fetch: bool) -> ResolvedBase {
        resolve_base(clone, base, true, "main", &no_pull_request(), fetch).unwrap()
    }

    #[test]
    fn the_upstream_is_fetched_and_measured_from_where_the_branch_forked() {
        let repos = Repos::new();
        assert_eq!(upstream(&repos.clone), None, "feature tracks nothing yet");
        let err = resolve_base(
            &repos.clone,
            &Base::Upstream,
            true,
            "main",
            &no_pull_request(),
            false,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("no upstream"), "{err:#}");

        run(&repos.clone, &["branch", "--quiet", "-u", "origin/main"]);
        assert_eq!(upstream(&repos.clone).as_deref(), Some("origin/main"));
        // The agent pulls upstream's new commit, while the clone's copy of
        // origin/main is left behind: fetched, it is not the agent's.
        repos.upstream("theirs.rs", "theirs\n");
        run(&repos.clone, &["pull", "--quiet", "--rebase"]);
        let pulled = run(&repos.clone, &["rev-parse", "HEAD"]).trim().to_string();
        run(
            &repos.clone,
            &["update-ref", "refs/remotes/origin/main", "HEAD~1"],
        );
        write(&repos.clone, "mine.rs", "mine\n");
        commit_all(&repos.clone, "mine");

        let found = resolve(&repos.clone, &Base::Upstream, true);
        assert_eq!(found.label, "origin/main");
        assert_eq!(found.note, None);
        assert_eq!(found.commit, pulled);
    }

    #[test]
    fn branches_list_local_ones_then_the_remotes() {
        let repos = Repos::new();
        run(&repos.clone, &["branch", "--quiet", "alpha"]);
        assert_eq!(
            branches(&repos.clone),
            ["alpha", "feature", "main", "origin/main"]
        );
    }

    #[test]
    fn a_local_upstream_is_named_as_the_branch() {
        let repos = Repos::new();
        run(&repos.clone, &["branch", "--quiet", "-u", "main"]);
        assert_eq!(upstream(&repos.clone).as_deref(), Some("main"));
        let forked = run(&repos.clone, &["rev-parse", "HEAD"]).trim().to_string();
        write(&repos.clone, "mine.rs", "mine\n");
        commit_all(&repos.clone, "mine");
        let found = resolve(&repos.clone, &Base::Upstream, true);
        assert_eq!((found.label.as_str(), found.commit), ("main", forked));
    }

    #[test]
    fn a_branch_is_measured_from_where_it_forked_not_from_where_upstream_is() {
        let repos = Repos::new();
        let forked = run(&repos.clone, &["rev-parse", "HEAD"]).trim().to_string();
        write(&repos.clone, "mine.rs", "mine\n");
        commit_all(&repos.clone, "mine");
        repos.upstream("theirs.rs", "theirs\n");

        run(&repos.clone, &["fetch", "--quiet", "origin"]);
        assert_ne!(
            run(&repos.clone, &["rev-parse", "origin/main"]).trim(),
            forked,
            "upstream did not move, so this proves nothing"
        );
        let found = resolve(&repos.clone, &Base::DefaultBranch, true);
        assert_eq!(found.label, "main", "the branch here, not origin's");
        assert_eq!(found.note, None);
        assert_eq!(found.commit, forked);
    }

    #[test]
    fn without_the_branch_here_origins_copy_is_fetched_and_used() {
        let repos = Repos::new();
        run(&repos.clone, &["branch", "--quiet", "-D", "main"]);
        repos.upstream("theirs.rs", "theirs\n");
        // The agent pulls the new main into its branch behind our back…
        run(
            &repos.clone,
            &["pull", "--quiet", "--rebase", "origin", "main"],
        );
        let rebased_on = run(&repos.clone, &["rev-parse", "HEAD"]).trim().to_string();
        // …while the review's copy of origin/main is stale: as far as it
        // knows, theirs.rs is the agent's. A fetch puts that right.
        run(
            &repos.clone,
            &["update-ref", "refs/remotes/origin/main", "HEAD~1"],
        );
        assert_ne!(
            resolve(&repos.clone, &Base::DefaultBranch, false).commit,
            rebased_on
        );
        assert_eq!(
            resolve(&repos.clone, &Base::DefaultBranch, true).commit,
            rebased_on
        );
    }

    #[test]
    fn a_fetch_that_fails_says_so_and_resolves_anyway() {
        let repos = Repos::new();
        run(&repos.clone, &["branch", "--quiet", "-D", "main"]);
        run(
            &repos.clone,
            &["remote", "set-url", "origin", "/nowhere/at/all"],
        );
        let found = resolve(&repos.clone, &Base::DefaultBranch, true);
        assert!(found.note.unwrap().contains("could not fetch main"));
        assert_eq!(found.label, "origin/main");
    }

    #[test]
    fn a_pull_request_is_measured_from_the_newest_commit_its_base_shares() {
        let repos = Repos::new();
        let pull_request = Ok("main".to_string());
        let pr_base = |fetch| {
            resolve_base(
                &repos.clone,
                &Base::PullRequest,
                true,
                "main",
                &pull_request,
                fetch,
            )
            .unwrap()
        };
        // main here is left behind while the branch takes in origin's.
        repos.upstream("theirs.rs", "theirs\n");
        run(
            &repos.clone,
            &["pull", "--quiet", "--rebase", "origin", "main"],
        );
        let pulled = run(&repos.clone, &["rev-parse", "HEAD"]).trim().to_string();
        write(&repos.clone, "mine.rs", "mine\n");
        commit_all(&repos.clone, "mine");
        let found = pr_base(true);
        assert_eq!(
            (found.label.as_str(), found.commit),
            ("origin/main", pulled)
        );

        // Then main here moves on past origin's, and the branch with it.
        run(&repos.clone, &["checkout", "--quiet", "main"]);
        run(
            &repos.clone,
            &["merge", "--quiet", "--ff-only", "origin/main"],
        );
        write(&repos.clone, "local.rs", "local\n");
        commit_all(&repos.clone, "local");
        let local = run(&repos.clone, &["rev-parse", "HEAD"]).trim().to_string();
        run(&repos.clone, &["checkout", "--quiet", "feature"]);
        run(&repos.clone, &["rebase", "--quiet", "main"]);
        let found = pr_base(false);
        assert_eq!((found.label.as_str(), found.commit), ("main", local));
    }

    #[test]
    fn without_the_latest_common_commit_a_base_is_taken_as_it_is() {
        let repos = Repos::new();
        let forked = run(&repos.clone, &["rev-parse", "HEAD"]).trim().to_string();
        write(&repos.clone, "mine.rs", "mine\n");
        commit_all(&repos.clone, "mine");
        repos.upstream("theirs.rs", "theirs\n");
        run(&repos.clone, &["fetch", "--quiet", "origin"]);
        let theirs = run(&repos.clone, &["rev-parse", "origin/main"])
            .trim()
            .to_string();
        let found = |base: &Base, common| {
            resolve_base(
                &repos.clone,
                base,
                common,
                "main",
                &Ok("main".to_string()),
                false,
            )
            .unwrap()
        };
        let branch = Base::Ref("origin/main".into());
        assert_eq!(found(&branch, true).commit, forked);
        assert_eq!(found(&branch, false).commit, theirs);
        // The pull request's base as it is: the newer copy, origin's.
        let pr = found(&Base::PullRequest, false);
        assert_eq!((pr.label.as_str(), pr.commit), ("origin/main", theirs));
        assert_eq!(found(&Base::PullRequest, true).commit, forked);
    }

    #[test]
    fn without_a_pull_request_the_default_branch_is_used_and_said() {
        let repos = Repos::new();
        let found = resolve(&repos.clone, &Base::PullRequest, false);
        assert_eq!(found.label, "main");
        assert!(
            found
                .note
                .as_deref()
                .unwrap_or_default()
                .contains("comparing against main instead"),
            "{found:?}"
        );
    }

    #[test]
    fn head_is_the_last_commit_and_a_ref_is_measured_from_where_it_forks() {
        let repos = Repos::new();
        let clone = &repos.clone;
        write(clone, "a.rs", "a\n");
        commit_all(clone, "a");
        run(clone, &["branch", "marker"]);
        let marker = run(clone, &["rev-parse", "marker"]).trim().to_string();
        write(clone, "b.rs", "b\n");
        commit_all(clone, "b");
        let head = resolve(clone, &Base::Head, false);
        assert_eq!(head.commit, run(clone, &["rev-parse", "HEAD"]).trim());
        assert_eq!(head.label, "HEAD");
        let from_marker = resolve(clone, &Base::Ref("marker".into()), false);
        assert_eq!(
            (from_marker.commit, from_marker.label),
            (marker, "marker".into())
        );
        let error = resolve_base(
            clone,
            &Base::Ref("no-such-thing".into()),
            true,
            "main",
            &no_pull_request(),
            false,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("no-such-thing"));
    }

    #[test]
    fn a_base_is_stored_as_the_kind_and_what_was_typed() {
        let stored = serde_json::to_value(Base::Ref("v1.2".into())).unwrap();
        assert_eq!(stored, serde_json::json!({"kind": "ref", "ref": "v1.2"}));
        let stored = serde_json::to_value(Base::PullRequest).unwrap();
        assert_eq!(stored, serde_json::json!({"kind": "pull_request"}));
    }
}
