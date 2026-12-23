//! The difference between two states, as patch text the diff view reads.
//!
//! Each path is resolved in both states to an [`Entry`] and compared as two
//! byte buffers, whatever each side is — a copy, a blob in a tree, a
//! symlink's target, nothing. libgit2 finds the hunks and hands them over
//! typed; the text is written from them, never parsed. A path either side
//! did not keep the content of is not compared at all: it is reported
//! instead, so no diff ever claims a change it cannot know.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context as _, Result};
use git2::{DiffFindOptions, DiffOptions, Oid, Patch, Repository};
use serde::Serialize;

use super::state::{entry, tree_entries, Entry, FileSource, OmitReason, State, TreeEntry};

/// What changed from one state to another.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Diff {
    /// git-style patch text, files in path order.
    pub patch: String,
    /// The files in it, in the same order.
    pub files: Vec<FileChange>,
    /// Paths that differ, or may, but whose content one side did not keep.
    pub not_comparable: Vec<NotComparable>,
    /// The changes of each file, by path, for what undoes one of them: see
    /// [`super::revert`]. A file whose text was not compared has none.
    pub changes: BTreeMap<String, Vec<Change>>,
}

/// One change of a file: a run of lines taken out and put in, as the
/// comparison shows them, with the unchanged lines around it. Reverting it
/// puts [`Change::from_lines`] back in place of [`Change::to_lines`].
///
/// A line is bytes with the end it has in the file, which for the last line of
/// a file with no newline at its end is none: read as UTF-8 and written back,
/// a file in another encoding would not be the same file, and git's comparison
/// makes no such demand of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Change {
    /// The number of the first line it takes out, as the base numbers them;
    /// 0 when it takes none out.
    pub from_start: usize,
    /// The number of the line the change goes after, as the code numbers it:
    /// where its lines came from and, when it puts none in, where the base's
    /// go back.
    pub to_start: usize,
    /// The base's lines, each with its end; none when it only adds.
    pub from_lines: Vec<Vec<u8>>,
    /// The code's lines it takes the place of; none when it only removes.
    pub to_lines: Vec<Vec<u8>>,
    /// Up to [`CONTEXT`] unchanged lines before it and after it, as the code
    /// has them: a file that has moved on since the comparison is found
    /// again by what stands around the change.
    pub before: Vec<Vec<u8>>,
    pub after: Vec<Vec<u8>>,
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    /// Where it was before, when git saw it renamed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub renamed_from: Option<String>,
    /// Lines; none for a binary file.
    pub added: usize,
    pub removed: usize,
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct NotComparable {
    pub path: String,
    /// Which side did not keep it.
    pub missing: Missing,
    pub reason: OmitReason,
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Missing {
    From,
    To,
    Both,
}

const FILE: i32 = 0o100644;
const EXECUTABLE: i32 = 0o100755;
const SYMLINK: i32 = 0o120000;

/// One side of a path: its bytes and git mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Content {
    pub bytes: Vec<u8>,
    pub mode: i32,
}

/// Everything about one side of the comparison.
struct Side<'a> {
    state: &'a State,
    tree: BTreeMap<String, TreeEntry>,
}

/// What changed from `from` to `to`, both states of the repository `repo`
/// kept under `states`, for the view: with [`SHOWN_CONTEXT`] lines around
/// each change, for it to fold and the user to unfold, and the files at
/// the paths in `whole` with every line of theirs.
pub fn diff(
    repo: &Repository,
    states: &Path,
    from: &State,
    to: &State,
    whole: &BTreeSet<String>,
) -> Result<Diff> {
    compare(repo, states, from, to, None, whole, SHOWN_CONTEXT)
}

/// [`diff`] with [`CONTEXT`] lines around each change, as git gives them,
/// of only the paths in `only` when it is given: a rename is in
/// when either end is.
pub fn diff_paths(
    repo: &Repository,
    states: &Path,
    from: &State,
    to: &State,
    only: Option<&BTreeSet<String>>,
) -> Result<Diff> {
    compare(repo, states, from, to, only, &BTreeSet::new(), CONTEXT)
}

/// Lines of context around a change, as git gives them.
pub(super) const CONTEXT: u32 = 3;

/// Lines around a change the view has for the user to unfold, past the
/// [`CONTEXT`] it shows: bounded, as a file can be large.
pub(super) const SHOWN_CONTEXT: u32 = 200;

/// Context enough for any file: all of it.
const WHOLE: u32 = 1 << 30;

fn compare(
    repo: &Repository,
    states: &Path,
    from: &State,
    to: &State,
    only: Option<&BTreeSet<String>>,
    whole: &BTreeSet<String>,
    around: u32,
) -> Result<Diff> {
    let context = |path: &str| if whole.contains(path) { WHOLE } else { around };
    let wanted = |path: &str| only.is_none_or(|only| only.contains(path));
    let mut candidates: BTreeSet<String> = from
        .listed()
        .chain(to.listed())
        .filter(|path| wanted(path))
        .map(str::to_string)
        .collect();
    let mut renames = Vec::new();
    if from.tree != to.tree {
        for (old, new) in tree_changes(repo, &from.tree, &to.tree)? {
            if !wanted(&old) && !wanted(&new) {
                continue;
            }
            if old != new {
                renames.push((old.clone(), new.clone()));
            }
            candidates.insert(old);
            candidates.insert(new);
        }
    }
    let paths: Vec<&str> = candidates.iter().map(String::as_str).collect();
    let from_side = Side {
        state: from,
        tree: tree_entries(repo, &from.tree, &paths)?,
    };
    let to_side = Side {
        state: to,
        tree: tree_entries(repo, &to.tree, &paths)?,
    };
    let at = |side: &Side, path: &str| entry(repo, side.state, states, side.tree.get(path), path);

    let mut sections = BTreeMap::new();
    let mut result = Diff::default();
    let mut done = BTreeSet::new();

    // A rename is shown as one only where git saw it: both ends in the
    // trees, untouched by either state since.
    for (old, new) in renames {
        let committed = from.overlay(states, &old).is_none()
            && to.overlay(states, &new).is_none()
            && at(&to_side, &old)? == Entry::Absent
            && at(&from_side, &new)? == Entry::Absent;
        if !committed {
            continue;
        }
        let (Some(before), Some(after)) = (
            content(repo, &at(&from_side, &old)?)?,
            content(repo, &at(&to_side, &new)?)?,
        ) else {
            continue;
        };
        if (before.mode == SYMLINK) != (after.mode == SYMLINK) {
            continue;
        }
        let mut change = section(&old, &new, Some(&before), Some(&after), None, context(&new))?;
        change.renamed_from = Some(old.clone());
        sections.insert(new.clone(), change);
        done.insert(old);
        done.insert(new);
    }

    for path in &candidates {
        if done.contains(path) {
            continue;
        }
        let (before, after) = (at(&from_side, path)?, at(&to_side, path)?);
        let missing = match (&before, &after) {
            (Entry::Unknown(reason), Entry::Unknown(_)) => Some((Missing::Both, *reason)),
            (Entry::Unknown(reason), _) => Some((Missing::From, *reason)),
            (_, Entry::Unknown(reason)) => Some((Missing::To, *reason)),
            _ => None,
        };
        if let Some((missing, reason)) = missing {
            result.not_comparable.push(NotComparable {
                path: path.clone(),
                missing,
                reason,
            });
            continue;
        }
        if before == after {
            // The same blob, or the same target: nothing to read.
            continue;
        }
        let (before, after) = (content(repo, &before)?, content(repo, &after)?);
        let change = match (&before, &after) {
            (None, None) => continue,
            // A file became a symlink or the other way round: git shows the
            // one going and the other coming.
            (Some(b), Some(a)) if (b.mode == SYMLINK) != (a.mode == SYMLINK) => {
                let going = section(path, path, Some(b), None, None, CONTEXT)?;
                let coming = section(path, path, None, Some(a), None, CONTEXT)?;
                Section {
                    text: going.text + &coming.text,
                    added: going.added + coming.added,
                    removed: going.removed + coming.removed,
                    renamed_from: None,
                    // One kind of path became another: there is no change of
                    // it to undo, only the whole path.
                    changes: Vec::new(),
                }
            }
            _ => section(
                path,
                path,
                before.as_ref(),
                after.as_ref(),
                None,
                context(path),
            )?,
        };
        sections.insert(path.clone(), change);
    }
    for (path, change) in sections {
        if change.text.is_empty() {
            continue;
        }
        result.patch += &change.text;
        if !change.changes.is_empty() {
            result.changes.insert(path.clone(), change.changes);
        }
        result.files.push(FileChange {
            path,
            renamed_from: change.renamed_from,
            added: change.added,
            removed: change.removed,
        });
    }
    Ok(result)
}

/// The paths that differ between two trees, renames as (old, new) and
/// everything else as (path, path).
pub(super) fn tree_changes(
    repo: &Repository,
    from: &str,
    to: &str,
) -> Result<Vec<(String, String)>> {
    let tree = |id: &str| -> Result<Option<git2::Tree<'_>>> {
        // The empty tree before a first commit is stored nowhere.
        Ok(repo.find_tree(Oid::from_str(id)?).ok())
    };
    let (from, to) = (tree(from)?, tree(to)?);
    let mut diff = repo.diff_tree_to_tree(from.as_ref(), to.as_ref(), None)?;
    diff.find_similar(Some(DiffFindOptions::new().renames(true)))?;
    let path = |file: git2::DiffFile| file.path().and_then(Path::to_str).map(str::to_string);
    Ok(diff
        .deltas()
        .filter_map(|delta| {
            let old = path(delta.old_file());
            let new = path(delta.new_file());
            match (old, new) {
                (Some(old), Some(new)) => Some((old, new)),
                (Some(only), None) | (None, Some(only)) => Some((only.clone(), only)),
                (None, None) => None,
            }
        })
        .collect())
}

/// The bytes and mode of an entry; `None` when it is absent.
pub(super) fn content(repo: &Repository, entry: &Entry) -> Result<Option<Content>> {
    use std::os::unix::fs::PermissionsExt as _;
    Ok(Some(match entry {
        Entry::Absent | Entry::Unknown(_) => return Ok(None),
        Entry::Symlink(target) => Content {
            bytes: target.as_bytes().to_vec(),
            mode: SYMLINK,
        },
        Entry::File(FileSource::Copy(path)) => {
            let executable = std::fs::metadata(path)?.permissions().mode() & 0o111 != 0;
            Content {
                bytes: std::fs::read(path)
                    .with_context(|| format!("reading {}", path.display()))?,
                mode: if executable { EXECUTABLE } else { FILE },
            }
        }
        Entry::File(FileSource::Tree { blob, executable }) => Content {
            bytes: repo.find_blob(Oid::from_str(blob)?)?.content().to_vec(),
            mode: if *executable { EXECUTABLE } else { FILE },
        },
    }))
}

/// The text of the file at `path` in `state`; none for a path with no
/// file, or with one whose content was not kept or is not text.
pub fn text(repo: &Repository, states: &Path, state: &State, path: &str) -> Result<Option<String>> {
    let tree = tree_entries(repo, &state.tree, &[path])?;
    let found = entry(repo, state, states, tree.get(path), path)?;
    if matches!(found, Entry::Symlink(_)) {
        return Ok(None);
    }
    Ok(content(repo, &found)?
        .map(|content| content.bytes)
        .filter(|bytes| !bytes[..bytes.len().min(8000)].contains(&0))
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
}

/// One file's part of the patch.
#[derive(Debug, Default)]
pub(super) struct Section {
    /// As git writes it; empty when the two sides are the same.
    pub text: String,
    pub added: usize,
    pub removed: usize,
    pub renamed_from: Option<String>,
    /// The changes in it, in the order the patch shows them.
    pub changes: Vec<Change>,
}

/// One file's part of the patch. With `only`, a range of the old side's
/// lines, just the hunks that touch it.
pub(super) fn section(
    old_path: &str,
    new_path: &str,
    before: Option<&Content>,
    after: Option<&Content>,
    only: Option<(u32, u32)>,
    context: u32,
) -> Result<Section> {
    let mut section = Section::default();
    if old_path == new_path && before == after {
        return Ok(section);
    }
    let mut out = format!("diff --git a/{old_path} b/{new_path}\n");
    match (before, after) {
        (None, Some(after)) => out += &format!("new file mode {:o}\n", after.mode),
        (Some(before), None) => out += &format!("deleted file mode {:o}\n", before.mode),
        (Some(before), Some(after)) if before.mode != after.mode => {
            out += &format!("old mode {:o}\nnew mode {:o}\n", before.mode, after.mode);
        }
        _ => {}
    }
    if old_path != new_path {
        out += &format!("rename from {old_path}\nrename to {new_path}\n");
    }
    let empty = Vec::new();
    let old_bytes = before.map_or(&empty, |c| &c.bytes);
    let new_bytes = after.map_or(&empty, |c| &c.bytes);
    if old_bytes == new_bytes {
        // Only the mode, or only the name.
        section.text = out;
        return Ok(section);
    }
    let mut options = DiffOptions::new();
    options.context_lines(context).indent_heuristic(true);
    let patch = Patch::from_buffers(
        old_bytes,
        Some(Path::new(old_path)),
        new_bytes,
        Some(Path::new(new_path)),
        Some(&mut options),
    )?;
    let old_name = before.map_or("/dev/null".to_string(), |_| format!("a/{old_path}"));
    let new_name = after.map_or("/dev/null".to_string(), |_| format!("b/{new_path}"));
    if patch.delta().flags().is_binary() {
        out += &format!("Binary files {old_name} and {new_name} differ\n");
        section.text = out;
        return Ok(section);
    }
    out += &format!("--- {old_name}\n+++ {new_name}\n");
    let mut bytes = Vec::new();
    for hunk_index in 0..patch.num_hunks() {
        let (hunk, lines) = patch.hunk(hunk_index)?;
        if let Some((start, end)) = only {
            let (first, count) = (hunk.old_start(), hunk.old_lines());
            // A hunk adding lines only says after which old line, and
            // touches the range when that is inside it.
            let touches = if count == 0 {
                first >= start && first < end
            } else {
                first <= end && first + count > start
            };
            if !touches {
                continue;
            }
        }
        bytes.extend_from_slice(hunk.header());
        // The hunk's rows once: for the patch text and for its changes.
        let mut rows = Vec::with_capacity(lines);
        for line_index in 0..lines {
            let line = patch.line_in_hunk(hunk_index, line_index)?;
            rows.push((line.origin(), line.content().to_vec()));
        }
        for (origin, content) in &rows {
            match origin {
                origin @ (' ' | '+' | '-') => {
                    match origin {
                        '+' => section.added += 1,
                        '-' => section.removed += 1,
                        _ => {}
                    }
                    bytes.push(*origin as u8);
                    bytes.extend_from_slice(content);
                }
                // The end of a file without a newline: libgit2's content for
                // it is git's own `\n\ No newline at end of file\n`.
                '=' | '>' | '<' => bytes.extend_from_slice(content),
                _ => {}
            }
        }
        section
            .changes
            .extend(change_rows(hunk.old_start(), hunk.new_start(), &rows));
    }
    out += &String::from_utf8_lossy(&bytes);
    section.text = out;
    Ok(section)
}

/// The changes of one hunk, from its rows. `old_start` and `new_start` are
/// the line its first row is on each side, as git's header gives them: 0 for
/// a side the hunk has no lines of.
fn change_rows(old_start: u32, new_start: u32, rows: &[(char, Vec<u8>)]) -> Vec<Change> {
    let mut out = Vec::new();
    // The line the next row of each side is, 1-based.
    let (mut old, mut new) = (old_start as usize, new_start as usize);
    let mut at = 0;
    while at < rows.len() {
        match rows[at].0 {
            ' ' => {
                old += 1;
                new += 1;
                at += 1;
            }
            '-' | '+' => {
                let mut change = Change {
                    from_start: old,
                    to_start: new,
                    before: above(rows, at),
                    ..Default::default()
                };
                let began = at;
                loop {
                    match rows.get(at).map(|row| row.0) {
                        Some('-') => {
                            change.from_lines.push(rows[at].1.clone());
                            old += 1;
                            at += 1;
                        }
                        Some('+') => {
                            change.to_lines.push(rows[at].1.clone());
                            new += 1;
                            at += 1;
                        }
                        // The end of a file with no newline of its own: the
                        // marker is not a line, and the one before it is of
                        // this change, so the change goes on past it.
                        Some('=' | '>' | '<') if at > began => at += 1,
                        _ => break,
                    }
                }
                change.after = below(rows, at);
                out.push(change);
            }
            // The `\ No newline at end of file` marker, and a side's
            // separator in a split hunk: neither is a line of either side.
            _ => at += 1,
        }
    }
    out
}

/// The unchanged lines above the row at `at`, in order, and the ones below
/// it: up to [`CONTEXT`] of each, stopping at any other change.
fn above(rows: &[(char, Vec<u8>)], at: usize) -> Vec<Vec<u8>> {
    let mut taken = Vec::new();
    let mut seen = 0;
    while taken.len() < CONTEXT as usize {
        match rows[..at].iter().rev().nth(seen) {
            // A marker stands beside the line before it, and is no line.
            Some(('=' | '>' | '<', _)) => seen += 1,
            Some((' ', content)) => {
                taken.push(content.clone());
                seen += 1;
            }
            _ => break,
        }
    }
    taken.reverse();
    taken
}

fn below(rows: &[(char, Vec<u8>)], at: usize) -> Vec<Vec<u8>> {
    let mut taken = Vec::new();
    let mut seen = at;
    while taken.len() < CONTEXT as usize {
        match rows.get(seen) {
            Some(('=' | '>' | '<', _)) => seen += 1,
            Some((' ', content)) => {
                taken.push(content.clone());
                seen += 1;
            }
            _ => break,
        }
    }
    taken
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::repo::tests::{commit_all, run, write, Repos};
    use crate::review::state::{base, capture, states_dir, StateId, MAX_FILE};
    use std::os::unix::fs::PermissionsExt as _;

    const AGENT: &str = "agent-1";

    /// A repository and its states, numbered as captured.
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

        fn repo(&self) -> Repository {
            Repository::open(&self.repos.clone).unwrap()
        }

        fn dir(&self) -> &Path {
            &self.repos.clone
        }

        /// The working tree as it is now.
        fn capture(&mut self) -> State {
            let state =
                capture(&self.repo(), AGENT, StateId(self.next), self.last.as_ref()).unwrap();
            self.next += 1;
            self.last = Some(state.clone());
            state
        }

        /// The commit HEAD is on, as a base.
        fn base(&mut self) -> State {
            let head = run(self.dir(), &["rev-parse", "HEAD"]).trim().to_string();
            let state = base(&self.repo(), AGENT, StateId(self.next), &head).unwrap();
            self.next += 1;
            state
        }

        fn diff(&self, from: &State, to: &State) -> Diff {
            let repo = self.repo();
            diff(&repo, &states_dir(&repo, AGENT), from, to, &BTreeSet::new()).unwrap()
        }
    }

    /// The paths the patch has sections for, as the diff view reads them.
    fn parsed_paths(patch: &str) -> Vec<String> {
        gpui_component::diff::DiffFile::parse(patch)
            .unwrap()
            .iter()
            .map(|file| file.path().to_string())
            .collect()
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn the_view_has_more_around_a_change_than_an_agent_is_given() {
        let mut f = Fixture::new();
        let lines: String = (1..=500).map(|n| format!("{n}\n")).collect();
        write(f.dir(), "long.rs", &lines);
        commit_all(f.dir(), "long");
        let base = f.base();
        write(
            f.dir(),
            "long.rs",
            &lines.replace("\n250\n", "\nTWO-FIFTY\n"),
        );
        let now = f.capture();
        let repo = f.repo();
        let states = states_dir(&repo, AGENT);
        let whole = BTreeSet::from(["long.rs".to_string()]);
        let patch = diff(&repo, &states, &base, &now, &whole).unwrap().patch;
        assert!(patch.contains("@@ -1,500 +1,500 @@"), "{patch}");
        // The view's own, to fold, and to unfold from.
        let shown = f.diff(&base, &now).patch;
        assert!(shown.contains("@@ -50,401 +50,401 @@"), "{shown}");
        // What review_diff answers with.
        let given = diff_paths(&repo, &states, &base, &now, None).unwrap().patch;
        assert!(given.contains("@@ -247,7 +247,7 @@"), "{given}");
    }

    #[test]
    fn a_state_against_itself_or_its_twin_is_no_change() {
        let mut f = Fixture::new();
        write(f.dir(), "lib.rs", "edited\n");
        let state = f.capture();
        assert_eq!(f.diff(&state, &state), Diff::default());
        let base = f.base();
        let clean = {
            run(f.dir(), &["checkout", "--quiet", "--", "lib.rs"]);
            f.capture()
        };
        assert_eq!(f.diff(&base, &clean), Diff::default());
    }

    #[test]
    fn committed_work_is_compared_tree_against_tree_as_git_would() {
        let mut f = Fixture::new();
        let base = f.base();
        let base_commit = run(f.dir(), &["rev-parse", "HEAD"]).trim().to_string();
        write(f.dir(), "lib.rs", "one\nTWO\nthree\nfour\n");
        write(f.dir(), "src/new.rs", "fn new() {}\n");
        std::fs::remove_file(f.dir().join(".gitignore")).unwrap();
        commit_all(f.dir(), "work");
        let now = f.capture();
        assert_eq!(now.listed().count(), 0, "all of it committed");

        let ours = f.diff(&base, &now).patch;
        let git = run(f.dir(), &["diff", "--no-color", &base_commit, "HEAD"]);
        let without_index_lines = |text: &str| {
            text.lines()
                .filter(|line| !line.starts_with("index "))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert_eq!(without_index_lines(&ours), without_index_lines(&git));
    }

    #[test]
    fn uncommitted_new_and_deleted_files_each_show_as_git_shows_them() {
        let mut f = Fixture::new();
        let base = f.base();
        write(f.dir(), "lib.rs", "one\nTWO\nthree\n");
        write(f.dir(), "new.rs", "new\n");
        std::fs::remove_file(f.dir().join(".gitignore")).unwrap();
        let now = f.capture();
        let patch = f.diff(&base, &now).patch;
        assert_eq!(parsed_paths(&patch), [".gitignore", "lib.rs", "new.rs"]);
        assert!(patch.contains("diff --git a/.gitignore b/.gitignore\ndeleted file mode 100644\n--- a/.gitignore\n+++ /dev/null\n@@ -1 +0,0 @@\n-target/\n"), "{patch}");
        assert!(patch.contains("diff --git a/new.rs b/new.rs\nnew file mode 100644\n--- /dev/null\n+++ b/new.rs\n@@ -0,0 +1 @@\n+new\n"), "{patch}");
        assert!(patch.contains("-two\n+TWO\n"), "{patch}");
    }

    #[test]
    fn copy_against_copy_shows_what_changed_between_two_captures() {
        let mut f = Fixture::new();
        write(f.dir(), "lib.rs", "one\nTWO\nthree\n");
        let first = f.capture();
        write(f.dir(), "lib.rs", "one\nTWO\nTHREE\n");
        let second = f.capture();
        let patch = f.diff(&first, &second).patch;
        assert!(
            patch.contains("-three\n+THREE\n") && !patch.contains("TWO\n+"),
            "{patch}"
        );
    }

    #[test]
    fn work_committed_unchanged_since_the_last_capture_is_no_change() {
        // Uncommitted in the first state (a copy), committed as it was in
        // the second (a blob): the same content, so nothing to see.
        let mut f = Fixture::new();
        write(f.dir(), "lib.rs", "one\nTWO\nthree\n");
        write(f.dir(), "new.rs", "new\n");
        let first = f.capture();
        commit_all(f.dir(), "as it was");
        let second = f.capture();
        assert_ne!(first.tree, second.tree);
        assert_eq!(f.diff(&first, &second), Diff::default());
    }

    #[test]
    fn a_path_either_side_did_not_keep_is_reported_and_never_compared() {
        let mut f = Fixture::new();
        let base = f.base();
        let big = std::fs::File::create(f.dir().join("big.bin")).unwrap();
        big.set_len(MAX_FILE + 1).unwrap();
        let first = f.capture();
        std::fs::File::create(f.dir().join("big.bin"))
            .unwrap()
            .set_len(10)
            .unwrap();
        let second = f.capture();
        big.set_len(MAX_FILE + 2).unwrap();
        let third = f.capture();

        let unknown = |diff: Diff| {
            assert_eq!(diff.patch, "", "something was compared");
            diff.not_comparable
                .into_iter()
                .map(|n| (n.path, n.missing, n.reason))
                .collect::<Vec<_>>()
        };
        let big = || "big.bin".to_string();
        assert_eq!(
            unknown(f.diff(&base, &first)),
            [(big(), Missing::To, OmitReason::TooLarge)]
        );
        assert_eq!(
            unknown(f.diff(&first, &second)),
            [(big(), Missing::From, OmitReason::TooLarge)]
        );
        assert_eq!(
            unknown(f.diff(&first, &third)),
            [(big(), Missing::Both, OmitReason::TooLarge)]
        );
        // Kept in the second: compared to the base, it is a new file.
        let known = f.diff(&base, &second);
        assert!(known.not_comparable.is_empty());
        assert!(known.patch.contains("new file mode 100644"));
    }

    #[test]
    fn a_change_of_the_execute_bit_alone_is_a_mode_change() {
        let mut f = Fixture::new();
        let base = f.base();
        chmod(&f.dir().join("lib.rs"), 0o755);
        let now = f.capture();
        assert_eq!(
            f.diff(&base, &now).patch,
            "diff --git a/lib.rs b/lib.rs\nold mode 100644\nnew mode 100755\n"
        );
        assert_eq!(parsed_paths(&f.diff(&base, &now).patch), ["lib.rs"]);
    }

    #[test]
    fn symlinks_are_compared_by_target_and_a_type_change_is_a_removal_and_an_addition() {
        let mut f = Fixture::new();
        std::os::unix::fs::symlink("lib.rs", f.dir().join("link")).unwrap();
        commit_all(f.dir(), "link");
        let base = f.base();

        std::fs::remove_file(f.dir().join("link")).unwrap();
        std::os::unix::fs::symlink("elsewhere", f.dir().join("link")).unwrap();
        std::os::unix::fs::symlink("lib.rs", f.dir().join("new-link")).unwrap();
        let retargeted = f.capture();
        let patch = f.diff(&base, &retargeted).patch;
        assert!(patch.contains("diff --git a/link b/link\n--- a/link\n+++ b/link\n@@ -1 +1 @@\n-lib.rs\n\\ No newline at end of file\n+elsewhere\n\\ No newline at end of file\n"), "{patch}");
        assert!(
            patch.contains("diff --git a/new-link b/new-link\nnew file mode 120000\n"),
            "{patch}"
        );

        std::fs::remove_file(f.dir().join("link")).unwrap();
        write(f.dir(), "link", "now a file\n");
        let file = f.capture();
        let patch = f.diff(&base, &file).patch;
        assert!(
            patch.contains("diff --git a/link b/link\ndeleted file mode 120000\n"),
            "{patch}"
        );
        assert!(
            patch.contains("diff --git a/link b/link\nnew file mode 100644\n"),
            "{patch}"
        );
        // The same target on both sides is no change.
        std::fs::remove_file(f.dir().join("link")).unwrap();
        std::os::unix::fs::symlink("lib.rs", f.dir().join("link")).unwrap();
        let back = f.capture();
        assert!(!f.diff(&base, &back).patch.contains("a/link "));
    }

    #[test]
    fn a_committed_rename_is_shown_as_one() {
        let mut f = Fixture::new();
        write(
            f.dir(),
            "old.rs",
            "line 1\nline 2\nline 3\nline 4\nline 5\n",
        );
        commit_all(f.dir(), "old");
        let base = f.base();
        run(f.dir(), &["mv", "old.rs", "new.rs"]);
        write(
            f.dir(),
            "new.rs",
            "line 1\nline 2\nline 3\nline 4\nline five\n",
        );
        commit_all(f.dir(), "renamed");
        let now = f.capture();
        let patch = f.diff(&base, &now).patch;
        assert!(patch.starts_with("diff --git a/old.rs b/new.rs\nrename from old.rs\nrename to new.rs\n--- a/old.rs\n+++ b/new.rs\n"), "{patch}");
        assert!(patch.contains("-line 5\n+line five\n"), "{patch}");
        assert_eq!(parsed_paths(&patch), ["new.rs"]);
    }

    #[test]
    fn an_uncommitted_rename_is_a_removal_and_an_addition() {
        let mut f = Fixture::new();
        let base = f.base();
        std::fs::rename(f.dir().join("lib.rs"), f.dir().join("moved.rs")).unwrap();
        let now = f.capture();
        let patch = f.diff(&base, &now).patch;
        assert!(patch.contains("diff --git a/lib.rs b/lib.rs\ndeleted file mode 100644\n"));
        assert!(patch.contains("diff --git a/moved.rs b/moved.rs\nnew file mode 100644\n"));
    }

    #[test]
    fn binary_files_are_said_to_differ_not_shown() {
        let mut f = Fixture::new();
        let base = f.base();
        std::fs::write(f.dir().join("blob.bin"), b"\0\x01\x02binary").unwrap();
        let now = f.capture();
        let patch = f.diff(&base, &now).patch;
        assert_eq!(
            patch,
            "diff --git a/blob.bin b/blob.bin\nnew file mode 100644\nBinary files /dev/null and b/blob.bin differ\n"
        );
    }

    #[test]
    fn a_missing_newline_at_the_end_is_marked_as_git_marks_it() {
        let mut f = Fixture::new();
        let base = f.base();
        write(f.dir(), "lib.rs", "one\ntwo\nthree");
        let now = f.capture();
        let patch = f.diff(&base, &now).patch;
        assert!(
            patch.ends_with("-three\n+three\n\\ No newline at end of file\n"),
            "{patch}"
        );
        assert_eq!(parsed_paths(&patch), ["lib.rs"]);
    }

    #[test]
    fn files_come_in_path_order_whatever_kind_of_change() {
        let mut f = Fixture::new();
        write(f.dir(), "b-committed.rs", "b\n");
        commit_all(f.dir(), "b");
        let base = f.base();
        write(f.dir(), "b-committed.rs", "B\n");
        commit_all(f.dir(), "B");
        write(f.dir(), "a-new.rs", "a\n");
        write(f.dir(), "c-edited.rs", "c\n");
        write(f.dir(), "lib.rs", "edited\n");
        let now = f.capture();
        let patch = f.diff(&base, &now).patch;
        assert_eq!(
            parsed_paths(&patch),
            ["a-new.rs", "b-committed.rs", "c-edited.rs", "lib.rs"]
        );
    }

    #[test]
    fn the_empty_tree_of_a_repository_without_commits_compares_like_any_other() {
        let dir = crate::review::repo::tests::Dir::new();
        run(&dir.0, &["init", "--quiet"]);
        write(&dir.0, "first.rs", "first\n");
        let repo = Repository::open(&dir.0).unwrap();
        let states = states_dir(&repo, AGENT);
        let empty = capture(&repo, AGENT, StateId(1), None).unwrap();
        let empty = State {
            files: Vec::new(),
            ..empty
        };
        let now = capture(&repo, AGENT, StateId(2), None).unwrap();
        let patch = diff(&repo, &states, &empty, &now, &BTreeSet::new())
            .unwrap()
            .patch;
        assert!(
            patch.contains("new file mode 100644\n--- /dev/null\n+++ b/first.rs\n"),
            "{patch}"
        );
    }
}
