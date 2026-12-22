//! Undoing what a comparison shows, in the agent's own worktree: one change
//! or a whole file, as an IDE's revert does.
//!
//! Both sides of a comparison are states harmonium kept, so what a revert
//! writes back is already on disk here: no git command runs in the worktree,
//! and nothing is fetched or checked out. What a revert takes away is what
//! the worktree holds at that moment, read first and kept in the [`Effect`]
//! to put back, so a revert is undoable while the tab that did it is open.
//!
//! A change is looked for in the file *as it stands*, not at the line numbers
//! the comparison gives them: the agent may have written since the code was
//! captured, and then the lines have moved. Where the change cannot be
//! picked out of the file unambiguously the revert refuses rather than
//! guesses; a whole file can always be reverted.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};

use anyhow::{anyhow, bail, Context as _, Result};
use git2::Repository;

use super::diff::{content, Change, Diff};
use super::state::{tree_entries, Entry, State};
use crate::fsutil::write_atomic;

/// Which part of a comparison to undo, as the review view points at it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum What {
    /// A file, as the base of the comparison has it.
    File { path: String },
    /// One change of a file: the `change`th of that file in the comparison,
    /// counted as the diff shows them.
    Change { path: String, change: usize },
}

impl What {
    /// The path it names, as the diff shows it.
    pub fn path(&self) -> &str {
        match self {
            What::File { path } | What::Change { path, .. } => path,
        }
    }

    /// What it is, in words, for a confirm: which change of which file.
    pub fn describe(&self, lines: Option<(usize, usize)>) -> String {
        match self {
            What::File { path } => format!("all of {path}, back to the base"),
            What::Change { path, .. } => match lines {
                Some((start, end)) if start != end => {
                    format!("the change at {path}:{start}–{end}, back to the base")
                }
                Some((start, _)) => format!("the change at {path}:{start}, back to the base"),
                None => format!("one change of {path}, back to the base"),
            },
        }
    }
}

/// What the worktree held where a revert wrote: [`undo`] puts it back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Was {
    Absent,
    File { bytes: Vec<u8>, mode: u32 },
    Link { target: String },
}

/// A revert that happened: what it undid, what it took away, and what it
/// wrote. An [`undo`] puts the first back only where the second still
/// stands: code written since is not to be covered over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Effect {
    pub what: What,
    /// What the worktree held at that path before.
    pub was: Was,
    /// What the revert wrote there.
    pub now: Was,
    /// The lines of the base now written there, or of the code taken out
    /// where the base had nothing: as the comparison numbers them, both
    /// ends included. None for a whole file.
    pub lines: Option<(usize, usize)>,
}

impl Effect {
    /// What was undone, in the few words a notice or a message has room for.
    pub fn description(&self) -> String {
        self.what.describe(self.lines)
    }
}

/// Undo `what` in the worktree at `workdir`. `from` and `to` are the two
/// states the comparison is of, and `diff` what it found between them.
/// Nothing is written when it would change nothing, which is an error: the
/// view says so instead of claiming a revert.
pub fn revert(
    repo: &Repository,
    states: &Path,
    workdir: &Path,
    from: &State,
    to: &State,
    diff: &Diff,
    what: &What,
) -> Result<Effect> {
    if renamed(diff, what.path()) {
        bail!(
            "{} was renamed: a revert is not offered for a rename",
            what.path()
        );
    }
    let place = inside(workdir, what.path())?;
    let was = read(workdir, what.path())?;
    match what {
        What::File { .. } => revert_file(repo, states, &place, from, what, was),
        What::Change { change, .. } => {
            let changes = diff
                .changes
                .get(what.path())
                .ok_or_else(|| anyhow!("{} has no changes to revert", what.path()))?;
            let change = changes
                .get(*change)
                .ok_or_else(|| anyhow!("{} has no change numbered {}", what.path(), change + 1))?;
            revert_change(repo, states, &place, to, what, change, was)
        }
    }
}

/// Put back what an [`Effect`] took away, where what it wrote still stands:
/// code written since the revert is not to be covered over by an undo.
///
/// Compared as [`same`] does, and not as `Was` compares: a whole file's mode
/// comes from git as a mode constant (`0o100644`) and from the worktree as the
/// file's permissions (`0o644`), which are the same file written two ways.
pub fn undo(workdir: &Path, effect: &Effect) -> Result<()> {
    let path = effect.what.path();
    if !same(&read(workdir, path)?, &effect.now) {
        bail!("{path} has been written to since the revert: nothing is put back");
    }
    put(&inside(workdir, path)?, &effect.was)
}

/// Whether the diff shows `path` as one end of a rename, whose two ends are
/// one change over two paths: which file to write, and what becomes of the
/// name it had, is not ours to guess.
fn renamed(diff: &Diff, path: &str) -> bool {
    diff.files.iter().any(|file| {
        file.renamed_from.is_some()
            && (file.path == path || file.renamed_from.as_deref() == Some(path))
    })
}

/// One file, as the base has it: its bytes and mode, its link, or gone.
fn revert_file(
    repo: &Repository,
    states: &Path,
    place: &Path,
    from: &State,
    what: &What,
    was: Was,
) -> Result<Effect> {
    let path = what.path();
    let tree = tree_entries(repo, &from.tree, &[path])?;
    let base = super::state::entry(repo, from, states, tree.get(path), path)?;
    let to = match &base {
        Entry::Absent => Was::Absent,
        Entry::Symlink(target) => Was::Link {
            target: target.clone(),
        },
        Entry::Unknown(_) => bail!("{path} is not reverted: its content in the base was not kept"),
        Entry::File(_) => match content(repo, &base)? {
            Some(content) => Was::File {
                bytes: content.bytes,
                mode: content.mode as u32,
            },
            None => bail!("{path} has nothing to write back from the base"),
        },
    };
    if same(&was, &to) {
        bail!("{path} is already as the base has it");
    }
    put(place, &to)?;
    Ok(Effect {
        what: what.clone(),
        was,
        now: to,
        lines: None,
    })
}

/// One change: the base's lines in place of the code's, in the file as it
/// stands.
fn revert_change(
    repo: &Repository,
    states: &Path,
    place: &Path,
    to: &State,
    what: &What,
    change: &Change,
    was: Was,
) -> Result<Effect> {
    let path = what.path();
    let (bytes, mode) = match &was {
        Was::File { bytes, mode } => (bytes.clone(), *mode),
        _ => bail!("{path} is not a file as it stands: revert the whole path"),
    };
    let (start, end) = match locate(&bytes, change, to, repo, states, path)? {
        Some(span) => span,
        None => bail!(
            "the change of {path} is not to be found in the file as it stands: it has \
             moved or gone since the comparison. Revert the whole file instead."
        ),
    };
    let lines = ends(&bytes);
    let written: Vec<u8> = lines[..start]
        .iter()
        .copied()
        .chain(change.from_lines.iter().map(Vec::as_slice))
        .chain(lines[end..].iter().copied())
        .flatten()
        .copied()
        .collect();
    if written == bytes {
        bail!("{path} holds what the base has there already");
    }
    let now = Was::File {
        bytes: written,
        mode,
    };
    put(place, &now)?;
    // Said about it by where the lines landed in the file as it stands, not
    // by the numbers the comparison gave them: those have moved with it.
    let reached = if change.from_lines.is_empty() {
        &change.to_lines
    } else {
        &change.from_lines
    };
    let first = start + 1;
    Ok(Effect {
        what: what.clone(),
        was,
        now,
        lines: Some((first, first + reached.len().saturating_sub(1))),
    })
}

/// The lines a change reaches in the comparison, both ends included: the
/// base's where it has any to give back, else the code's it takes out. What
/// the view marks a change by, and words its ask with.
pub fn lines_of(change: &Change) -> (usize, usize) {
    let (start, lines) = if change.from_lines.is_empty() {
        (change.to_start, &change.to_lines)
    } else {
        (change.from_start, &change.from_lines)
    };
    (start, start + lines.len().saturating_sub(1))
}

/// Where the change is in the file as it stands: the lines to write in place
/// of, `start..end`. `None` when it is nowhere, or in more than one place.
fn locate(
    live: &[u8],
    change: &Change,
    to: &State,
    repo: &Repository,
    states: &Path,
    path: &str,
) -> Result<Option<(usize, usize)>> {
    // The comparison's own numbers hold while the file is what it was then,
    // which is nearly always, and they are the only ones that can place a
    // change that adds and removes nothing but identical lines.
    if held(repo, states, to, path)?.as_deref() == Some(live) {
        let start = change.to_start.saturating_sub(1);
        return Ok(Some((start, start + change.to_lines.len())));
    }
    let lines = ends(live);
    let mut needle: Vec<&[u8]> = Vec::new();
    needle.extend(change.before.iter().map(Vec::as_slice));
    needle.extend(change.to_lines.iter().map(Vec::as_slice));
    needle.extend(change.after.iter().map(Vec::as_slice));
    if needle.is_empty() || needle.len() > lines.len() {
        return Ok(None);
    }
    let mut found: Option<usize> = None;
    for at in 0..=lines.len() - needle.len() {
        if lines[at..at + needle.len()]
            .iter()
            .zip(&needle)
            .all(|(there, want)| *there == *want)
        {
            // Twice over is not to be trusted: which one was the change?
            if found.is_some() {
                return Ok(None);
            }
            found = Some(at + change.before.len());
        }
    }
    Ok(found.map(|at| (at, at + change.to_lines.len())))
}

/// The `text` of a state's file, but its bytes: a file in no encoding harmonium
/// knows is reverted as exactly as one it can show.
fn held(repo: &Repository, states: &Path, state: &State, path: &str) -> Result<Option<Vec<u8>>> {
    let tree = tree_entries(repo, &state.tree, &[path])?;
    let found = super::state::entry(repo, state, states, tree.get(path), path)?;
    if matches!(found, Entry::Symlink(_)) {
        return Ok(None);
    }
    content(repo, &found).map(|content| content.map(|content| content.bytes))
}

/// The lines of `text`, each with the end it has: the last one of a file with
/// no newline at its end has none.
fn ends(text: &[u8]) -> Vec<&[u8]> {
    text.split_inclusive(|byte| *byte == b'\n').collect()
}

/// What the worktree has at `path`.
fn read(workdir: &Path, path: &str) -> Result<Was> {
    let place = inside(workdir, path)?;
    let meta = match std::fs::symlink_metadata(&place) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Was::Absent),
        Err(error) => return Err(error).with_context(|| format!("reading {}", place.display())),
    };
    if meta.file_type().is_symlink() {
        return Ok(Was::Link {
            target: std::fs::read_link(&place)?.to_string_lossy().into_owned(),
        });
    }
    if !meta.is_file() {
        bail!("{} is neither a file nor a link", path);
    }
    Ok(Was::File {
        bytes: std::fs::read(&place).with_context(|| format!("reading {}", place.display()))?,
        mode: meta.permissions().mode(),
    })
}

/// Make `place` hold `to`, whatever it holds now: a link renamed over is not
/// replaced but followed, so what is there goes first.
fn put(place: &Path, to: &Was) -> Result<()> {
    match to {
        Was::Absent => match std::fs::symlink_metadata(place) {
            Ok(_) => {
                std::fs::remove_file(place).with_context(|| format!("removing {}", place.display()))
            }
            Err(_) => Ok(()),
        },
        Was::Link { target } => {
            let _ = std::fs::remove_file(place);
            if let Some(parent) = place.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::os::unix::fs::symlink(target, place)
                .with_context(|| format!("linking {}", place.display()))
        }
        Was::File { bytes, mode } => write_atomic(place, bytes, Some(*mode))
            .with_context(|| format!("writing {}", place.display())),
    }
}

/// Whether the worktree and the base agree about a path, content and mode
/// both. Two links agree when they point the same way.
fn same(here: &Was, there: &Was) -> bool {
    match (here, there) {
        (Was::Absent, Was::Absent) => true,
        (Was::Link { target: one }, Was::Link { target: other }) => one == other,
        (
            Was::File {
                bytes: one,
                mode: here,
            },
            Was::File {
                bytes: other,
                mode: there,
            },
        ) => one == other && (here & 0o111 != 0) == (there & 0o111 != 0),
        _ => false,
    }
}

/// The worktree's own path for `path`, refusing one that leaves the worktree.
fn inside(workdir: &Path, path: &str) -> Result<PathBuf> {
    let given = Path::new(path);
    if given.is_absolute()
        || given
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        bail!("{path} is not a path inside the worktree");
    }
    Ok(workdir.join(given))
}

/// What a revert job does: undo part of the comparison the view holds, or
/// put back what an earlier revert of it took away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Job {
    Do(What),
    Undo(Box<Effect>),
}

impl Job {
    /// Do it in the worktree at `workdir`. `from` and `to` are the two
    /// states of the comparison and `diff` what it found, which is where a
    /// change to revert is looked up: the same list the view marks.
    ///
    /// With the effect it says whether it was an undo, so the same job
    /// covers both ways and what the agent is told matches.
    pub fn apply(
        &self,
        repo: &Repository,
        states: &Path,
        workdir: &Path,
        from: &State,
        to: &State,
        diff: &Diff,
    ) -> Result<(Effect, bool)> {
        match self {
            Job::Do(what) => Ok((revert(repo, states, workdir, from, to, diff, what)?, false)),
            Job::Undo(effect) => {
                undo(workdir, effect)?;
                // What the undo reached: the same path, back to what it was.
                Ok(((**effect).clone(), true))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::diff::diff;
    use crate::review::repo::tests::{commit_all, run, write, Repos};
    use crate::review::state::{base, capture, states_dir, OmitReason, Omitted, StateId};

    const AGENT: &str = "agent-1";

    /// A repository, its worktree, and the states taken of it.
    struct Fixture {
        repos: Repos,
        next: u32,
        last: Option<State>,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                repos: Repos::new(),
                next: 1,
                last: None,
            }
        }

        /// Where the agent's files are.
        fn workdir(&self) -> &Path {
            &self.repos.clone
        }

        fn repo(&self) -> Repository {
            Repository::open(self.workdir()).unwrap()
        }

        fn write(&self, path: &str, text: &str) {
            write(self.workdir(), path, text);
        }

        fn held(&self, path: &str) -> Was {
            read(self.workdir(), path).unwrap()
        }

        fn text(&self, path: &str) -> String {
            let Was::File { bytes, .. } = self.held(path) else {
                panic!("{path} is not a file as it stands");
            };
            String::from_utf8(bytes).unwrap()
        }

        fn mode(&self, path: &str) -> u32 {
            std::fs::metadata(self.workdir().join(path))
                .unwrap()
                .permissions()
                .mode()
                & 0o111
        }

        /// The code as it stands, captured.
        fn capture(&mut self) -> State {
            let repo = self.repo();
            let state = capture(&repo, AGENT, StateId(self.next), self.last.as_ref()).unwrap();
            self.next += 1;
            self.last = Some(state.clone());
            state
        }

        /// The commit HEAD is on, as a base.
        fn base(&mut self) -> State {
            let head = run(self.workdir(), &["rev-parse", "HEAD"])
                .trim()
                .to_string();
            let repo = self.repo();
            base(&repo, AGENT, StateId(self.next), &head).unwrap()
        }

        fn diff(&self, from: &State, to: &State) -> Diff {
            let repo = self.repo();
            diff(
                &repo,
                &states_dir(&repo, AGENT),
                from,
                to,
                &Default::default(),
            )
            .unwrap()
        }

        /// Undo `what`, as the review view asks for it.
        fn revert(&self, from: &State, to: &State, what: What) -> Result<Effect> {
            let repo = self.repo();
            let states = states_dir(&repo, AGENT);
            let diff = self.diff(from, to);
            super::revert(&repo, &states, self.workdir(), from, to, &diff, &what)
        }

        /// A change of `path`, at `at` in the order the diff shows them.
        fn change(path: &str, at: usize) -> What {
            What::Change {
                path: path.into(),
                change: at,
            }
        }
    }

    /// A file, its base's text and the code's: the states, and their diff.
    fn compares(text: (&str, &str)) -> (Fixture, State, State, Diff) {
        let mut f = Fixture::new();
        f.write("lib.rs", text.0);
        commit_all(f.workdir(), "the base");
        let from = f.base();
        f.write("lib.rs", text.1);
        let to = f.capture();
        let diff = f.diff(&from, &to);
        (f, from, to, diff)
    }

    #[test]
    fn a_change_of_lines_gives_the_bases_lines_back() {
        let (f, from, to, _) = compares((
            "one\ntwo\nthree\nfour\nfive\n",
            "one\n2\nthree\nfour\nfive\n",
        ));
        let effect = f.revert(&from, &to, Fixture::change("lib.rs", 0)).unwrap();
        assert_eq!(f.text("lib.rs"), "one\ntwo\nthree\nfour\nfive\n");
        assert_eq!(effect.lines, Some((2, 2)));
    }

    #[test]
    fn a_change_that_only_adds_lines_takes_them_out() {
        let (f, from, to, _) = compares(("one\ntwo\n", "one\nnew\ntwo\n"));
        f.revert(&from, &to, Fixture::change("lib.rs", 0)).unwrap();
        assert_eq!(f.text("lib.rs"), "one\ntwo\n");
    }

    #[test]
    fn a_change_that_took_lines_out_only_puts_them_back() {
        let (f, from, to, _) = compares(("one\nmid\ntwo\n", "one\ntwo\n"));
        let effect = f.revert(&from, &to, Fixture::change("lib.rs", 0)).unwrap();
        assert_eq!(f.text("lib.rs"), "one\nmid\ntwo\n");
        assert_eq!(effect.lines, Some((2, 2)));
    }

    #[test]
    fn each_change_of_a_file_is_reverted_on_its_own() {
        let (f, from, to, diff) = compares((
            "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n",
            "a\nB\nc\nd\ne\nf\ng\nh\nI\nj\n",
        ));
        assert_eq!(diff.changes["lib.rs"].len(), 2);
        f.revert(&from, &to, Fixture::change("lib.rs", 1)).unwrap();
        assert_eq!(
            f.text("lib.rs"),
            "a\nB\nc\nd\ne\nf\ng\nh\ni\nj\n",
            "the second change went, the first stayed"
        );
    }

    #[test]
    fn a_change_is_found_again_where_the_file_has_moved() {
        let mut f = Fixture::new();
        f.write("lib.rs", "alpha\nbeta\ngamma\n");
        commit_all(f.workdir(), "the base");
        let from = f.base();
        f.write("lib.rs", "alpha\nBETA\ngamma\n");
        let to = f.capture();
        // Written since it was captured, above the change.
        f.write("lib.rs", "top\nzero\nalpha\nBETA\ngamma\nbottom\n");
        f.revert(&from, &to, Fixture::change("lib.rs", 0)).unwrap();
        assert_eq!(f.text("lib.rs"), "top\nzero\nalpha\nbeta\ngamma\nbottom\n");
    }

    #[test]
    fn a_change_that_could_be_either_of_two_is_not_reverted() {
        let mut f = Fixture::new();
        f.write("lib.rs", "alpha\nbeta\ngamma\n");
        commit_all(f.workdir(), "the base");
        let from = f.base();
        f.write("lib.rs", "alpha\nBETA\ngamma\n");
        let to = f.capture();
        // The very lines again, with the same words about them: which is the
        // change the comparison means?
        f.write("lib.rs", "alpha\nBETA\ngamma\nalpha\nBETA\ngamma\n");
        let error = format!(
            "{:#}",
            f.revert(&from, &to, Fixture::change("lib.rs", 0))
                .unwrap_err()
        );
        assert!(error.contains("not to be found"), "{error}");
        assert_eq!(f.text("lib.rs"), "alpha\nBETA\ngamma\nalpha\nBETA\ngamma\n");
    }

    #[test]
    fn a_file_the_agent_has_since_turned_to_other_code_is_left_to_its_whole() {
        let mut f = Fixture::new();
        f.write("lib.rs", "alpha\nbeta\ngamma\n");
        commit_all(f.workdir(), "the base");
        let from = f.base();
        f.write("lib.rs", "alpha\nBETA\ngamma\n");
        let to = f.capture();
        // The change itself is gone, rewritten by the agent.
        f.write("lib.rs", "alpha\nBETA\n2\ngamma\n");
        let error = format!(
            "{:#}",
            f.revert(&from, &to, Fixture::change("lib.rs", 0))
                .unwrap_err()
        );
        assert!(error.contains("moved or gone"), "{error}");
    }

    #[test]
    fn a_whole_file_comes_back_as_the_base_had_it_including_its_mode() {
        let mut f = Fixture::new();
        f.write("run.sh", "#!/bin/sh\necho base\n");
        std::fs::set_permissions(
            f.workdir().join("run.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        commit_all(f.workdir(), "the base");
        let from = f.base();
        f.write("run.sh", "#!/bin/sh\necho now\n");
        let to = f.capture();
        std::fs::set_permissions(
            f.workdir().join("run.sh"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert_eq!(f.mode("run.sh"), 0);
        f.revert(
            &from,
            &to,
            What::File {
                path: "run.sh".into(),
            },
        )
        .unwrap();
        assert_eq!(f.text("run.sh"), "#!/bin/sh\necho base\n");
        assert_eq!(f.mode("run.sh"), 0o111, "the base's execute bit came back");
    }

    #[test]
    fn a_file_the_agent_added_goes_away_and_one_it_deleted_comes_back() {
        let mut f = Fixture::new();
        f.write("keep.rs", "one\n");
        commit_all(f.workdir(), "the base");
        let from = f.base();
        f.write("added.rs", "new\n");
        std::fs::remove_file(f.workdir().join("keep.rs")).unwrap();
        let to = f.capture();
        f.revert(
            &from,
            &to,
            What::File {
                path: "added.rs".into(),
            },
        )
        .unwrap();
        assert_eq!(f.held("added.rs"), Was::Absent);
        f.revert(
            &from,
            &to,
            What::File {
                path: "keep.rs".into(),
            },
        )
        .unwrap();
        assert_eq!(f.text("keep.rs"), "one\n");
    }

    #[test]
    fn the_undo_of_a_revert_puts_back_just_what_it_took() {
        let (f, from, to, _) = compares(("one\ntwo\n", "one\nTWO\n"));
        let effect = f.revert(&from, &to, Fixture::change("lib.rs", 0)).unwrap();
        assert_eq!(f.text("lib.rs"), "one\ntwo\n");
        undo(f.workdir(), &effect).unwrap();
        assert_eq!(f.text("lib.rs"), "one\nTWO\n");
    }

    /// The mode the base has is a git mode constant and the mode the worktree
    /// has is the file's permissions, so an undo that compared the two as
    /// numbers found every whole file written to since it was reverted.
    #[test]
    fn an_undone_revert_of_a_whole_file_comes_back_as_the_agent_had_it() {
        let (f, from, to, _) = compares(("one\ntwo\n", "one\nTWO\nthree\n"));
        let effect = f
            .revert(
                &from,
                &to,
                What::File {
                    path: "lib.rs".into(),
                },
            )
            .unwrap();
        assert_eq!(f.text("lib.rs"), "one\ntwo\n");
        undo(f.workdir(), &effect).unwrap();
        assert_eq!(f.text("lib.rs"), "one\nTWO\nthree\n");
    }

    #[test]
    fn an_undone_revert_brings_back_a_file_the_revert_took_away() {
        let mut f = Fixture::new();
        f.write("keep.rs", "one\n");
        commit_all(f.workdir(), "the base");
        let from = f.base();
        f.write("added.rs", "new\n");
        let to = f.capture();
        std::fs::set_permissions(
            f.workdir().join("added.rs"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let effect = f
            .revert(
                &from,
                &to,
                What::File {
                    path: "added.rs".into(),
                },
            )
            .unwrap();
        assert_eq!(f.held("added.rs"), Was::Absent);
        undo(f.workdir(), &effect).unwrap();
        assert_eq!(f.text("added.rs"), "new\n");
        // `mode` reads the execute bits, the only ones a repository keeps,
        // and 0o700 has the owner's.
        assert_eq!(f.mode("added.rs"), 0o100, "its execute bit came back");
        // And an undo of something already overwritten says so.
        std::fs::write(f.workdir().join("added.rs"), "written since\n").unwrap();
        let error = format!("{:#}", undo(f.workdir(), &effect).unwrap_err());
        assert!(error.contains("written to since"), "{error}");
    }

    #[test]
    fn a_link_is_reverted_as_a_link_and_not_as_a_file() {
        let mut f = Fixture::new();
        std::os::unix::fs::symlink("real.rs", f.workdir().join("current.rs")).unwrap();
        f.write("real.rs", "one\n");
        commit_all(f.workdir(), "the base");
        let from = f.base();
        std::fs::remove_file(f.workdir().join("current.rs")).unwrap();
        f.write("current.rs", "written over the link\n");
        let to = f.capture();
        f.revert(
            &from,
            &to,
            What::File {
                path: "current.rs".into(),
            },
        )
        .unwrap();
        assert_eq!(
            f.held("current.rs"),
            Was::Link {
                target: "real.rs".into()
            }
        );
        // A path that changed kind has no change of it to revert, only the
        // whole path, which is what the diff keeps its hunks from.
        let error = format!(
            "{:#}",
            f.revert(&from, &to, Fixture::change("current.rs", 0))
                .unwrap_err()
        );
        assert!(error.contains("no changes"), "{error}");
    }

    #[test]
    fn a_rename_is_not_reverted() {
        let mut f = Fixture::new();
        f.write("old.rs", "one\n");
        commit_all(f.workdir(), "the base");
        let from = f.base();
        // Renamed and committed: only a tree against a tree sees a rename.
        run(f.workdir(), &["mv", "old.rs", "new.rs"]);
        commit_all(f.workdir(), "named otherwise");
        let to = f.base();
        let diff = f.diff(&from, &to);
        assert!(
            diff.files
                .iter()
                .any(|file| file.renamed_from.as_deref() == Some("old.rs")),
            "git saw the rename: {:?}",
            diff.files
        );
        for path in ["old.rs", "new.rs"] {
            let error = format!(
                "{:#}",
                f.revert(&from, &to, What::File { path: path.into() })
                    .unwrap_err()
            );
            assert!(error.contains("renamed"), "{error}");
        }
    }

    #[test]
    fn a_file_that_is_already_the_base_says_so_instead_of_claiming_a_revert() {
        let (f, from, to, _) = compares(("one\ntwo\n", "one\ntwo\n"));
        assert!(
            f.diff(&from, &to).patch.is_empty(),
            "there is no comparison to revert"
        );
        let error = format!(
            "{:#}",
            f.revert(
                &from,
                &to,
                What::File {
                    path: "lib.rs".into()
                }
            )
            .unwrap_err()
        );
        assert!(error.contains("already"), "{error}");
    }

    #[test]
    fn a_path_whose_content_the_base_did_not_keep_is_left_alone() {
        let (f, mut from, to, _) = compares(("one\ntwo\n", "one\nTWO\n"));
        from.omitted.push(Omitted {
            path: "lib.rs".into(),
            bytes: 1 << 30,
            reason: OmitReason::TooLarge,
        });
        let error = format!(
            "{:#}",
            f.revert(
                &from,
                &to,
                What::File {
                    path: "lib.rs".into()
                }
            )
            .unwrap_err()
        );
        assert!(error.contains("not kept"), "{error}");
        assert_eq!(f.text("lib.rs"), "one\nTWO\n");
    }

    #[test]
    fn a_path_is_never_written_outside_the_worktree() {
        let (f, from, to, _) = compares(("one\n", "two\n"));
        for path in ["../elsewhere", "/etc/passwd", "sub/../out"] {
            let error = format!(
                "{:#}",
                f.revert(&from, &to, What::File { path: path.into() })
                    .unwrap_err()
            );
            assert!(error.contains("inside the worktree"), "{error}");
        }
    }

    #[test]
    fn a_change_at_the_end_of_a_file_without_a_newline_is_reverted() {
        let (f, from, to, diff) = compares(("one\ntwo", "one\nTWO"));
        let change = &diff.changes["lib.rs"][0];
        assert_eq!(
            (change.from_start, change.to_start),
            (2, 2),
            "the last line, on each side: {change:?}"
        );
        f.revert(&from, &to, Fixture::change("lib.rs", 0)).unwrap();
        assert_eq!(f.text("lib.rs"), "one\ntwo");
    }

    #[test]
    fn a_file_that_is_no_encoding_harmonium_knows_is_reverted_byte_for_byte() {
        let mut f = Fixture::new();
        // "café" in latin-1: é is one byte, 0xE9, which is no UTF-8 at all.
        std::fs::write(f.workdir().join("lib.rs"), b"caf\xe9\ntwo\n").unwrap();
        commit_all(f.workdir(), "the base, in latin-1");
        let from = f.base();
        std::fs::write(f.workdir().join("lib.rs"), b"caf\xe9\nTWO\n").unwrap();
        let to = f.capture();
        f.revert(&from, &to, Fixture::change("lib.rs", 0)).unwrap();
        assert_eq!(
            std::fs::read(f.workdir().join("lib.rs")).unwrap(),
            b"caf\xe9\ntwo\n",
            "the byte the comparison carried came back as it stood"
        );
    }

    #[test]
    fn a_new_files_change_leaves_an_empty_file_behind() {
        let mut f = Fixture::new();
        f.write("base.rs", "one\n");
        commit_all(f.workdir(), "the base");
        let from = f.base();
        f.write("brand.rs", "one\ntwo\nthree\n");
        let to = f.capture();
        let diff = f.diff(&from, &to);
        assert_eq!(diff.changes["brand.rs"].len(), 1, "one change: all of it");
        // Its only change reverted: what it added is gone, the file it went
        // into is not.
        f.revert(&from, &to, Fixture::change("brand.rs", 0))
            .unwrap();
        assert_eq!(f.text("brand.rs"), "");
        assert_eq!(f.text("base.rs"), "one\n");
        // And the whole of it, which the base has nothing of, goes away.
        f.write("brand.rs", "one\n");
        f.revert(
            &from,
            &to,
            What::File {
                path: "brand.rs".into(),
            },
        )
        .unwrap();
        assert_eq!(f.held("brand.rs"), Was::Absent);
    }
}
