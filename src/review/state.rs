//! States: versions of an agent's code a review can compare.
//!
//! A state is a git tree — HEAD's when a working tree is captured, the base
//! commit's for a base — and whatever differs from it: regular files,
//! block-cloned; symlinks, by target; deleted paths; and paths whose
//! content was not kept. Committed work costs nothing but a pin on the
//! tree, and each state stands on its own.
//!
//! On disk, beside the agent's git data, where no `git status` shows it
//! and a sandbox that can run git can read it:
//!
//! ```text
//! <git dir>/harmonium-review/states/<agent>/<id>/state.json
//! <git dir>/harmonium-review/states/<agent>/<id>/files/<path>
//! refs/harmonium/review/<agent>/<tree>
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _, Result};
use git2::{ObjectType, Oid, Repository, Status, StatusOptions};
use serde::{Deserialize, Serialize};

/// Where trees are pinned, one ref per agent and tree.
pub const REFS: &str = "refs/harmonium/review";

/// A regular file larger than this is not kept.
pub const MAX_FILE: u64 = 10 * 1024 * 1024;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(transparent)]
pub struct StateId(pub u32);

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub id: StateId,
    /// Unix seconds.
    pub taken: u64,
    /// What every path not listed below is as.
    pub tree: String,
    /// For display only; never pinned or relied on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<CommitInfo>,
    /// Regular files that differ from `tree`, copied to `files/<path>`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// Symlinks that differ from `tree`, never followed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub symlinks: Vec<Symlink>,
    /// Paths in `tree` that are gone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deleted: Vec<String>,
    /// Paths that exist but whose content was not kept.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted: Vec<Omitted>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CommitInfo {
    pub id: String,
    pub subject: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Symlink {
    pub path: String,
    pub target: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Omitted {
    pub path: String,
    pub bytes: u64,
    pub reason: OmitReason,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OmitReason {
    /// Larger than [`MAX_FILE`].
    TooLarge,
    /// A socket, a pipe, a device: nothing to compare.
    NotAFile,
}

/// What a state says a path is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    Absent,
    /// It exists, but its content was not kept.
    Unknown(OmitReason),
    File(FileSource),
    /// The link's target.
    Symlink(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileSource {
    /// The state's copy.
    Copy(PathBuf),
    /// As the state's tree has it.
    Tree { blob: String, executable: bool },
}

/// A path as a tree has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    /// `0o100644`, `0o100755`, `0o120000` for a symlink, …
    pub mode: i32,
    pub object: Oid,
}

/// Where an agent's states are: in the git directory of the worktree,
/// its own for a linked worktree.
pub fn states_dir(repo: &Repository, agent: &str) -> PathBuf {
    repo.path()
        .join("harmonium-review")
        .join("states")
        .join(agent)
}

impl State {
    /// Where the state's own files are.
    pub fn dir(&self, states: &Path) -> PathBuf {
        states.join(self.id.0.to_string())
    }

    /// What the state says about `path` without asking its tree: `None`
    /// when the tree has to be asked.
    pub fn overlay(&self, states: &Path, path: &str) -> Option<Entry> {
        if self
            .deleted
            .binary_search_by(|p| p.as_str().cmp(path))
            .is_ok()
        {
            return Some(Entry::Absent);
        }
        if self
            .files
            .binary_search_by(|p| p.as_str().cmp(path))
            .is_ok()
        {
            return Some(Entry::File(FileSource::Copy(
                self.dir(states).join("files").join(path),
            )));
        }
        if let Some(link) = self.symlinks.iter().find(|link| link.path == path) {
            return Some(Entry::Symlink(link.target.clone()));
        }
        if let Some(omitted) = self.omitted.iter().find(|omitted| omitted.path == path) {
            return Some(Entry::Unknown(omitted.reason));
        }
        None
    }

    /// Every path the state lists, whatever it says about it.
    pub fn listed(&self) -> impl Iterator<Item = &str> {
        self.files
            .iter()
            .map(String::as_str)
            .chain(self.symlinks.iter().map(|link| link.path.as_str()))
            .chain(self.deleted.iter().map(String::as_str))
            .chain(self.omitted.iter().map(|omitted| omitted.path.as_str()))
    }

    /// The same code as `other`, ids and times aside, this one's files
    /// being in `own_dir` and the other's where they are stored.
    fn same_as(&self, own_dir: &Path, other: &State, states: &Path) -> bool {
        let other_dir = other.dir(states);
        self.tree == other.tree
            && self.files == other.files
            && self.symlinks == other.symlinks
            && self.deleted == other.deleted
            && self.omitted == other.omitted
            && self.files.iter().all(|path| {
                let read = |dir: &Path| std::fs::read(dir.join("files").join(path));
                matches!((read(own_dir), read(&other_dir)), (Ok(a), Ok(b)) if a == b)
            })
    }
}

/// What `path` is in `state`, `tree` being what its tree has there.
pub fn entry(
    repo: &Repository,
    state: &State,
    states: &Path,
    tree: Option<&TreeEntry>,
    path: &str,
) -> Result<Entry> {
    if let Some(entry) = state.overlay(states, path) {
        return Ok(entry);
    }
    let Some(tree) = tree else {
        return Ok(Entry::Absent);
    };
    Ok(match tree.mode {
        0o120000 => {
            let target = repo.find_blob(tree.object)?;
            Entry::Symlink(String::from_utf8_lossy(target.content()).into_owned())
        }
        0o100755 => Entry::File(FileSource::Tree {
            blob: tree.object.to_string(),
            executable: true,
        }),
        0o100644 => Entry::File(FileSource::Tree {
            blob: tree.object.to_string(),
            executable: false,
        }),
        // A submodule's commit, or a directory where a file was asked for:
        // nothing to compare as a file.
        _ => Entry::Absent,
    })
}

/// What `tree` has at each of `paths` that it has.
pub fn tree_entries(
    repo: &Repository,
    tree: &str,
    paths: &[&str],
) -> Result<BTreeMap<String, TreeEntry>> {
    let mut found = BTreeMap::new();
    // The empty tree of a repository before its first commit need not be
    // stored anywhere: it has nothing.
    let Ok(tree) = repo.find_tree(Oid::from_str(tree)?) else {
        return Ok(found);
    };
    for path in paths {
        if let Ok(entry) = tree.get_path(Path::new(path)) {
            found.insert(
                path.to_string(),
                TreeEntry {
                    mode: entry.filemode(),
                    object: entry.id(),
                },
            );
        }
    }
    Ok(found)
}

/// Every path `state` has a file or a link at, sorted: its tree's, less
/// those deleted, and those it lists itself.
pub fn paths(repo: &Repository, state: &State) -> Result<Vec<String>> {
    let mut paths = BTreeSet::new();
    if let Ok(tree) = repo.find_tree(Oid::from_str(&state.tree)?) {
        tree.walk(git2::TreeWalkMode::PreOrder, |dir, entry| {
            if entry.kind() == Some(ObjectType::Blob) {
                paths.insert(format!("{dir}{}", entry.name().unwrap_or_default()));
            }
            git2::TreeWalkResult::Ok
        })?;
    }
    for deleted in &state.deleted {
        paths.remove(deleted);
    }
    paths.extend(
        state
            .listed()
            .filter(|path| {
                state
                    .deleted
                    .binary_search_by(|p| p.as_str().cmp(path))
                    .is_err()
            })
            .map(str::to_string),
    );
    Ok(paths.into_iter().collect())
}

/// The tree of `commit`, or the empty tree when there is no such commit —
/// a repository before its first.
fn tree_of(repo: &Repository, commit: &str) -> Result<String> {
    match repo
        .revparse_single(commit)
        .and_then(|object| object.peel_to_tree())
    {
        Ok(tree) => Ok(tree.id().to_string()),
        Err(_) => Ok(Oid::hash_object(ObjectType::Tree, b"")?.to_string()),
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A base: `commit`'s tree and nothing else, stored as state `id`.
pub fn base(repo: &Repository, agent: &str, id: StateId, commit: &str) -> Result<State> {
    let state = State {
        id,
        taken: now(),
        tree: tree_of(repo, commit)?,
        commit: commit_info(repo, commit),
        files: Vec::new(),
        symlinks: Vec::new(),
        deleted: Vec::new(),
        omitted: Vec::new(),
    };
    let states = states_dir(repo, agent);
    let partial = states.join(format!("{}.partial", id.0));
    reset_dir(&partial)?;
    store(repo, &state, &partial, &states, agent)?;
    Ok(state)
}

fn commit_info(repo: &Repository, commit: &str) -> Option<CommitInfo> {
    let commit = repo.revparse_single(commit).ok()?.peel_to_commit().ok()?;
    Some(CommitInfo {
        id: commit.id().to_string(),
        subject: commit.summary().unwrap_or_default().to_string(),
    })
}

/// Capture the working tree at `workdir` as state `id`: HEAD's tree and
/// what differs from it, ignored files left out. The agent's index is only
/// read. When nothing differs from `previous`, `previous` is handed back and
/// nothing is kept.
pub fn capture(
    repo: &Repository,
    agent: &str,
    id: StateId,
    previous: Option<&State>,
) -> Result<State> {
    let workdir = repo
        .workdir()
        .context("a repository without a working tree")?;
    let tree = tree_of(repo, "HEAD")?;
    let states = states_dir(repo, agent);
    let partial = states.join(format!("{}.partial", id.0));
    reset_dir(&partial)?;
    let copies = partial.join("files");

    let mut state = State {
        id,
        taken: now(),
        tree: tree.clone(),
        commit: commit_info(repo, "HEAD"),
        files: Vec::new(),
        symlinks: Vec::new(),
        deleted: Vec::new(),
        omitted: Vec::new(),
    };
    // By path: one can be reported twice, deleted from the index and
    // untracked on disk.
    let mut candidates = BTreeMap::new();
    for (path, in_head) in changes(repo, &tree)? {
        *candidates.entry(path).or_insert(false) |= in_head;
    }

    for (path, in_head) in candidates {
        let from = workdir.join(&path);
        let Ok(metadata) = std::fs::symlink_metadata(&from) else {
            // What is not there is deleted — if there was anything to
            // delete: a file added and removed again never was.
            if in_head {
                state.deleted.push(path);
            }
            continue;
        };
        if metadata.file_type().is_symlink() {
            let target = std::fs::read_link(&from)?;
            state.symlinks.push(Symlink {
                path,
                target: target.to_string_lossy().into_owned(),
            });
        } else if !metadata.is_file() {
            state.omitted.push(Omitted {
                path,
                bytes: 0,
                reason: OmitReason::NotAFile,
            });
        } else if metadata.len() > MAX_FILE {
            state.omitted.push(Omitted {
                path,
                bytes: metadata.len(),
                reason: OmitReason::TooLarge,
            });
        } else {
            keep(&from, &copies.join(&path), &metadata)?;
            state.files.push(path);
        }
    }
    state.deleted.sort();

    if let Some(previous) = previous {
        if state.same_as(&partial, previous, &states) {
            remove_dir(&partial)?;
            return Ok(previous.clone());
        }
    }
    store(repo, &state, &partial, &states, agent)?;
    Ok(state)
}

/// Every path that may differ from HEAD, whose tree is `head`, and
/// whether HEAD has it — ignored files left out.
///
/// Status compares against the index's stat data, so only files whose stat
/// data changed are read, and refreshes it in memory only: the agent's
/// index is never written.
fn changes(repo: &Repository, head: &str) -> Result<Vec<(String, bool)>> {
    let mut options = StatusOptions::new();
    options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false)
        .exclude_submodules(true)
        .renames_head_to_index(false)
        .renames_index_to_workdir(false)
        .update_index(false);
    let head = repo.find_tree(Oid::from_str(head)?).ok();
    let mut changes = Vec::new();
    for entry in repo.statuses(Some(&mut options))?.iter() {
        if entry.status() == Status::CURRENT || entry.status().contains(Status::IGNORED) {
            continue;
        }
        // Not a path this review can name: git keeps paths as bytes, and a
        // review's are text.
        let Some(path) = entry.path() else {
            continue;
        };
        let in_head = head
            .as_ref()
            .is_some_and(|tree| tree.get_path(Path::new(path)).is_ok());
        changes.push((path.to_string(), in_head));
    }
    Ok(changes)
}

/// Copy a regular file, a block clone where the filesystem can: read-only,
/// its execute bits kept.
fn keep(from: &Path, to: &Path, metadata: &std::fs::Metadata) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::create_dir_all(to.parent().expect("joined onto a directory"))?;
    // `copy_file_range` underneath, as `cp --reflink=auto` falls back to:
    // on ZFS, btrfs or XFS the copy shares the original's blocks.
    std::fs::copy(from, to).with_context(|| format!("copying {}", from.display()))?;
    let mode = metadata.permissions().mode() & 0o555;
    std::fs::set_permissions(to, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// Write `state.json` into `partial`, move it into place, and pin the tree.
fn store(
    repo: &Repository,
    state: &State,
    partial: &Path,
    states: &Path,
    agent: &str,
) -> Result<()> {
    std::fs::write(
        partial.join("state.json"),
        serde_json::to_vec_pretty(state)?,
    )?;
    let dir = state.dir(states);
    if dir.exists() {
        remove_dir(&dir)?;
    }
    std::fs::rename(partial, &dir)?;
    let tree = Oid::from_str(&state.tree)?;
    // The empty tree before a first commit need not be stored: nothing to pin.
    if repo.find_tree(tree).is_ok() {
        let name = format!("{REFS}/{agent}/{}", state.tree);
        repo.reference(&name, tree, true, "harmonium review state")?;
    }
    Ok(())
}

/// A state as stored, `None` when there is none whole.
pub fn load(states: &Path, id: StateId) -> Result<Option<State>> {
    let file = states.join(id.0.to_string()).join("state.json");
    match std::fs::read(&file) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", file.display())),
    }
}

/// Remove every state of `agent` not in `kept`, and every pin no kept state
/// needs. Must not run while a state is being taken for `agent`: one not
/// stored yet is not known to be kept.
pub fn collect(repo: &Repository, agent: &str, kept: &BTreeSet<StateId>) -> Result<()> {
    let states = states_dir(repo, agent);
    let mut trees = BTreeSet::new();
    match std::fs::read_dir(&states) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                let (number, partial) = match name.strip_suffix(".partial") {
                    Some(number) => (number, true),
                    None => (name, false),
                };
                // Not a state's: left alone.
                let Ok(number) = number.parse() else {
                    continue;
                };
                let id = StateId(number);
                if !partial && kept.contains(&id) {
                    if let Some(state) = load(&states, id)? {
                        trees.insert(state.tree);
                    }
                    continue;
                }
                remove_dir(&entry.path())?;
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("reading {}", states.display())),
    }
    unpin(repo, agent, |tree| !trees.contains(tree))
}

/// Remove all of `agent`'s states and pins.
pub fn forget(repo: &Repository, agent: &str) -> Result<()> {
    let states = states_dir(repo, agent);
    if states.exists() {
        remove_dir(&states)?;
    }
    unpin(repo, agent, |_| true)
}

/// Delete `agent`'s pins on the trees `unwanted` picks.
fn unpin(repo: &Repository, agent: &str, unwanted: impl Fn(&str) -> bool) -> Result<()> {
    let prefix = format!("{REFS}/{agent}/");
    let mut doomed = Vec::new();
    for reference in repo.references_glob(&format!("{prefix}*"))? {
        let reference = reference?;
        if let Some(tree) = reference.name().and_then(|name| name.strip_prefix(&prefix)) {
            if unwanted(tree) {
                doomed.push(reference);
            }
        }
    }
    for mut reference in doomed {
        reference.delete()?;
    }
    Ok(())
}

fn reset_dir(dir: &Path) -> Result<()> {
    if dir.exists() {
        remove_dir(dir)?;
    }
    std::fs::create_dir_all(dir)?;
    Ok(())
}

/// Remove a state's directory, read-only copies and all — only ever one
/// inside a review's own.
fn remove_dir(dir: &Path) -> Result<()> {
    if !dir
        .components()
        .any(|part| part.as_os_str() == "harmonium-review")
    {
        bail!("not a review directory: {}", dir.display());
    }
    std::fs::remove_dir_all(dir).with_context(|| format!("removing {}", dir.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::repo::tests::{commit_all, run, write, Dir, Repos};
    use std::os::unix::fs::PermissionsExt as _;

    const AGENT: &str = "agent-1";

    fn repo(repos: &Repos) -> Repository {
        Repository::open(&repos.clone).unwrap()
    }

    fn capture_as(repos: &Repos, id: u32, previous: Option<&State>) -> State {
        capture(&repo(repos), AGENT, StateId(id), previous).unwrap()
    }

    fn states(repos: &Repos) -> PathBuf {
        states_dir(&repo(repos), AGENT)
    }

    #[test]
    fn a_states_paths_are_its_trees_with_its_own_changes() {
        let repos = Repos::new();
        write(&repos.clone, "src/new.rs", "fn new() {}\n");
        std::fs::remove_file(repos.clone.join("lib.rs")).unwrap();
        let state = capture_as(&repos, 1, None);
        assert_eq!(
            paths(&repo(&repos), &state).unwrap(),
            [".gitignore", "src/new.rs"]
        );
    }

    #[test]
    fn a_clean_worktree_is_its_head_tree_alone() {
        let repos = Repos::new();
        let state = capture_as(&repos, 1, None);
        assert_eq!(
            state.tree,
            run(&repos.clone, &["rev-parse", "HEAD^{tree}"]).trim()
        );
        assert_eq!(state.listed().count(), 0);
        assert_eq!(state.commit.unwrap().subject, "start");
        assert_eq!(
            load(&states(&repos), StateId(1)).unwrap().unwrap().tree,
            state.tree
        );
    }

    #[test]
    fn changed_new_staged_deleted_and_linked_paths_are_each_recorded_as_what_they_are() {
        let repos = Repos::new();
        let clone = &repos.clone;
        write(clone, "doomed.rs", "doomed\n");
        commit_all(clone, "doomed");
        write(clone, "lib.rs", "one\nTWO\nthree\n");
        write(clone, "staged.rs", "staged\n");
        run(clone, &["add", "staged.rs"]);
        write(clone, "src/untracked.rs", "fresh\n");
        write(clone, "target/built", "ignored\n");
        std::fs::remove_file(clone.join("doomed.rs")).unwrap();
        std::os::unix::fs::symlink("lib.rs", clone.join("link")).unwrap();

        let state = capture_as(&repos, 1, None);
        assert_eq!(state.files, ["lib.rs", "src/untracked.rs", "staged.rs"]);
        assert_eq!(state.deleted, ["doomed.rs"]);
        assert_eq!(
            state.symlinks,
            [Symlink {
                path: "link".into(),
                target: "lib.rs".into()
            }]
        );
        assert!(state.omitted.is_empty());
        let copy = state.dir(&states(&repos)).join("files/lib.rs");
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "one\nTWO\nthree\n");
        assert!(std::fs::metadata(&copy).unwrap().permissions().readonly());
        assert!(
            !run(clone, &["status", "--porcelain"]).contains("harmonium-review"),
            "the state shows in the agent's worktree"
        );
    }

    #[test]
    fn paths_with_spaces_and_other_awkward_names_come_through_whole() {
        let repos = Repos::new();
        let clone = &repos.clone;
        let names = [
            "with space.rs",
            "dir with space/x y.rs",
            "ünïcödé.rs",
            "tab\there.rs",
        ];
        for name in names {
            write(clone, name, "before\n");
        }
        commit_all(clone, "awkward");
        for name in names {
            write(clone, name, "after\n");
            write(clone, &format!("new {name}"), "new\n");
        }
        let state = capture_as(&repos, 1, None);
        let mut expected: Vec<String> = names
            .iter()
            .flat_map(|name| [name.to_string(), format!("new {name}")])
            .collect();
        expected.sort();
        assert_eq!(state.files, expected);
        for path in &state.files {
            assert!(
                state
                    .dir(&states(&repos))
                    .join("files")
                    .join(path)
                    .is_file(),
                "{path}"
            );
        }
    }

    #[test]
    fn a_file_added_and_removed_again_was_never_there() {
        let repos = Repos::new();
        let clone = &repos.clone;
        write(clone, "fleeting.rs", "x\n");
        run(clone, &["add", "fleeting.rs"]);
        std::fs::remove_file(clone.join("fleeting.rs")).unwrap();
        write(clone, "lib.rs", "edited\n");
        run(clone, &["rm", "--quiet", "--cached", "lib.rs"]);
        let state = capture_as(&repos, 1, None);
        assert!(state.deleted.is_empty(), "{:?}", state.deleted);
        // Untracked now but still there: the file is what it is.
        assert_eq!(state.files, ["lib.rs"]);
    }

    #[test]
    fn capturing_leaves_the_agents_index_and_object_store_alone() {
        let repos = Repos::new();
        let clone = &repos.clone;
        write(clone, "lib.rs", "edited\n");
        write(clone, "new.rs", "new\n");
        let index = clone.join(".git/index");
        // Stale stat data, which a refresh would rewrite.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        filetime_touch(&clone.join(".gitignore"));
        let before = (
            std::fs::read(&index).unwrap(),
            std::fs::metadata(&index).unwrap().modified().unwrap(),
        );
        let objects = stored_objects(clone);
        capture_as(&repos, 1, None);
        let after = (
            std::fs::read(&index).unwrap(),
            std::fs::metadata(&index).unwrap().modified().unwrap(),
        );
        assert!(before == after, "capturing wrote the agent's index");
        assert_eq!(stored_objects(clone), objects, "capturing wrote objects");
    }

    /// Every file in the object store, by path: what writing an object
    /// changes. Not `count-objects`, whose sizes follow the filesystem's
    /// block allocation, which may settle after the files were written.
    fn stored_objects(clone: &Path) -> Vec<PathBuf> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, out);
                } else {
                    out.push(path);
                }
            }
        }
        let mut files = Vec::new();
        walk(&clone.join(".git/objects"), &mut files);
        files.sort();
        files
    }

    /// Rewrite a file with the same content, so only its stat data changes.
    fn filetime_touch(path: &Path) {
        let content = std::fs::read(path).unwrap();
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn the_execute_bit_is_kept_and_large_or_odd_files_are_omitted() {
        let repos = Repos::new();
        let clone = &repos.clone;
        write(clone, "tool.sh", "#!/bin/sh\n");
        std::fs::set_permissions(
            clone.join("tool.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let big = std::fs::File::create(clone.join("big.bin")).unwrap();
        big.set_len(MAX_FILE + 1).unwrap();
        // Git lists no untracked pipe; a tracked file that became one, it does.
        write(clone, "pipe", "was a file\n");
        run(clone, &["add", "pipe"]);
        run(clone, &["commit", "--quiet", "-m", "pipe"]);
        std::fs::remove_file(clone.join("pipe")).unwrap();
        let fifo = std::process::Command::new("mkfifo")
            .arg(clone.join("pipe"))
            .status()
            .unwrap();
        assert!(fifo.success());

        let state = capture_as(&repos, 1, None);
        assert_eq!(state.files, ["tool.sh"]);
        let copy = state.dir(&states(&repos)).join("files/tool.sh");
        assert_eq!(
            std::fs::metadata(copy).unwrap().permissions().mode() & 0o777,
            0o555
        );
        assert_eq!(
            state.omitted,
            [
                Omitted {
                    path: "big.bin".into(),
                    bytes: MAX_FILE + 1,
                    reason: OmitReason::TooLarge
                },
                Omitted {
                    path: "pipe".into(),
                    bytes: 0,
                    reason: OmitReason::NotAFile
                },
            ]
        );
    }

    #[test]
    fn the_same_code_again_is_the_same_state() {
        let repos = Repos::new();
        write(&repos.clone, "lib.rs", "edited\n");
        let first = capture_as(&repos, 1, None);
        let again = capture_as(&repos, 2, Some(&first));
        assert_eq!(again, first);
        assert!(!states(&repos).join("2").exists() && !states(&repos).join("2.partial").exists());
        // Same paths, other content: another state.
        write(&repos.clone, "lib.rs", "edited again\n");
        let second = capture_as(&repos, 2, Some(&first));
        assert_eq!(second.id, StateId(2));
        assert_eq!(second.files, first.files);
    }

    #[test]
    fn a_tree_is_pinned_and_shows_in_no_history() {
        let repos = Repos::new();
        let clone = &repos.clone;
        let log = run(clone, &["log", "--all", "--oneline"]);
        write(clone, "a.rs", "a\n");
        commit_all(clone, "a");
        let state = capture_as(&repos, 1, None);
        run(clone, &["reset", "--quiet", "--hard", "HEAD~1"]);
        run(clone, &["reflog", "expire", "--expire=now", "--all"]);
        run(clone, &["gc", "--quiet", "--prune=now"]);
        assert_eq!(
            run(clone, &["cat-file", "-t", &state.tree]).trim(),
            "tree",
            "gc took it"
        );
        assert_eq!(run(clone, &["log", "--all", "--oneline"]), log);
    }

    #[test]
    fn in_a_linked_worktree_states_are_its_own_and_pins_are_the_repositorys() {
        let repos = Repos::new();
        let linked = repos.clone.parent().unwrap().join("linked");
        run(
            &repos.clone,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "other",
                linked.to_str().unwrap(),
            ],
        );
        write(&linked, "lib.rs", "in the linked worktree\n");
        let repo = Repository::open(&linked).unwrap();
        let state = capture(&repo, AGENT, StateId(1), None).unwrap();
        assert_eq!(state.files, ["lib.rs"]);
        let dir = state.dir(&states_dir(&repo, AGENT));
        assert!(
            dir.starts_with(repos.clone.join(".git/worktrees/linked")),
            "{}",
            dir.display()
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("files/lib.rs")).unwrap(),
            "in the linked worktree\n"
        );
        let pins = run(&repos.clone, &["for-each-ref", "--format=%(refname)", REFS]);
        assert_eq!(pins.trim(), format!("{REFS}/{AGENT}/{}", state.tree));
        // Nothing of it in either worktree's status.
        assert_eq!(run(&repos.clone, &["status", "--porcelain"]), "");
        assert_eq!(run(&linked, &["status", "--porcelain"]), " M lib.rs\n");
    }

    #[test]
    fn a_base_is_a_commits_tree_and_nothing_else() {
        let repos = Repos::new();
        let commit = run(&repos.clone, &["rev-parse", "HEAD"]).trim().to_string();
        write(&repos.clone, "lib.rs", "edited\n");
        let base = base(&repo(&repos), AGENT, StateId(1), &commit).unwrap();
        assert_eq!(
            base.tree,
            run(&repos.clone, &["rev-parse", "HEAD^{tree}"]).trim()
        );
        assert_eq!(base.listed().count(), 0);
        assert_eq!(load(&states(&repos), StateId(1)).unwrap(), Some(base));
    }

    #[test]
    fn a_repository_without_commits_is_the_empty_tree_and_everything_in_it() {
        let dir = Dir::new();
        run(&dir.0, &["init", "--quiet"]);
        write(&dir.0, "first.rs", "first\n");
        let state = capture(&Repository::open(&dir.0).unwrap(), AGENT, StateId(1), None).unwrap();
        assert_eq!(state.files, ["first.rs"]);
        assert_eq!(state.commit, None);
    }

    #[test]
    fn a_path_is_what_the_state_says_or_else_what_its_tree_has() {
        let repos = Repos::new();
        let clone = &repos.clone;
        write(clone, "tool.sh", "#!/bin/sh\n");
        std::fs::set_permissions(
            clone.join("tool.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::os::unix::fs::symlink("lib.rs", clone.join("committed-link")).unwrap();
        commit_all(clone, "tools");
        write(clone, "lib.rs", "edited\n");
        std::os::unix::fs::symlink("elsewhere", clone.join("new-link")).unwrap();
        std::fs::remove_file(clone.join("tool.sh")).unwrap();
        let big = std::fs::File::create(clone.join("big.bin")).unwrap();
        big.set_len(MAX_FILE + 1).unwrap();
        let state = capture_as(&repos, 1, None);
        let states = states(&repos);

        let paths = [
            ".gitignore",
            "lib.rs",
            "tool.sh",
            "committed-link",
            "new-link",
            "big.bin",
            "never.rs",
        ];
        let repo = repo(&repos);
        let tree = tree_entries(&repo, &state.tree, &paths).unwrap();
        let at = |path: &str| entry(&repo, &state, &states, tree.get(path), path).unwrap();
        assert_eq!(
            at("lib.rs"),
            Entry::File(FileSource::Copy(state.dir(&states).join("files/lib.rs")))
        );
        assert_eq!(at("tool.sh"), Entry::Absent, "deleted");
        assert_eq!(at("new-link"), Entry::Symlink("elsewhere".into()));
        assert_eq!(at("committed-link"), Entry::Symlink("lib.rs".into()));
        assert_eq!(at("big.bin"), Entry::Unknown(OmitReason::TooLarge));
        assert_eq!(at("never.rs"), Entry::Absent);
        assert!(matches!(
            at(".gitignore"),
            Entry::File(FileSource::Tree {
                executable: false,
                ..
            })
        ));
        let committed_tool = tree_entries(&repo, &state.tree, &["tool.sh"]).unwrap();
        assert_eq!(committed_tool["tool.sh"].mode, 0o100755);
    }

    fn pins(repos: &Repos) -> Vec<String> {
        let out = run(
            &repos.clone,
            &[
                "for-each-ref",
                "--format=%(refname)",
                &format!("{REFS}/{AGENT}/"),
            ],
        );
        out.lines()
            .map(|line| line.rsplit('/').next().unwrap().to_string())
            .collect()
    }

    #[test]
    fn collecting_removes_what_is_not_kept_and_unpins_trees_only_it_had() {
        let repos = Repos::new();
        let clone = &repos.clone;
        capture_as(&repos, 1, None);
        write(clone, "lib.rs", "edited\n");
        let edited = capture_as(&repos, 2, None);
        commit_all(clone, "edited");
        let committed = capture_as(&repos, 3, None);
        write(clone, "lib.rs", "later\n");
        commit_all(clone, "later");
        let dropped = capture_as(&repos, 6, None);
        run(clone, &["reset", "--quiet", "--soft", "HEAD~1"]);
        // Same tree as state 3: kept because state 4 is.
        let again = capture_as(&repos, 4, None);
        assert_eq!(committed.tree, again.tree);
        // Left by a capture that never finished.
        std::fs::create_dir_all(states(&repos).join("5.partial/files")).unwrap();
        // Not a state's.
        std::fs::create_dir_all(states(&repos).join("notes")).unwrap();

        let kept = BTreeSet::from([StateId(2), StateId(4)]);
        collect(&repo(&repos), AGENT, &kept).unwrap();

        let mut left: Vec<_> = std::fs::read_dir(states(&repos))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["2", "4", "notes"]);
        let mut expected = vec![edited.tree.clone(), again.tree.clone()];
        expected.sort();
        let mut pinned = pins(&repos);
        pinned.sort();
        assert_eq!(pinned, expected);
        assert!(!pinned.contains(&dropped.tree));
        assert_eq!(
            load(&states(&repos), StateId(2)).unwrap().unwrap(),
            edited,
            "a kept state is untouched"
        );
    }

    #[test]
    fn collecting_an_agent_without_states_is_nothing_to_do() {
        let repos = Repos::new();
        collect(&repo(&repos), AGENT, &BTreeSet::new()).unwrap();
        assert!(!states(&repos).exists());
    }

    #[test]
    fn collecting_leaves_other_agents_alone() {
        let repos = Repos::new();
        capture_as(&repos, 1, None);
        let other = capture(&repo(&repos), "agent-2", StateId(1), None).unwrap();
        collect(&repo(&repos), AGENT, &BTreeSet::new()).unwrap();
        assert!(pins(&repos).is_empty());
        let repo = repo(&repos);
        assert!(load(&states_dir(&repo, "agent-2"), StateId(1))
            .unwrap()
            .is_some());
        assert!(repo
            .find_reference(&format!("{REFS}/agent-2/{}", other.tree))
            .is_ok());
    }

    #[test]
    fn forgetting_an_agent_removes_its_states_and_pins() {
        let repos = Repos::new();
        write(&repos.clone, "lib.rs", "edited\n");
        capture_as(&repos, 1, None);
        forget(&repo(&repos), AGENT).unwrap();
        assert!(!states(&repos).exists());
        assert!(pins(&repos).is_empty());
        forget(&repo(&repos), AGENT).unwrap();
    }
}
