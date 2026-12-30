//! Where a comment is in what the review shows now.
//!
//! A comment stays on the state and lines it was written on. Shown another
//! comparison, its lines are looked for there: in the code after for a
//! comment on the code after, in the code before for one on lines taken
//! out. They are found when nothing touched them — moved by what changed
//! above them at most — and otherwise the comment is outdated, with the
//! change since. The lines are mapped with the same libgit2 diff the view
//! shows, so a comment is never attached to a line shown as changed.

use std::path::Path;

use anyhow::Result;
use git2::{DiffOptions, Patch, Repository};

use super::diff::{content, section, tree_changes, Content};
use super::state::{entry, tree_entries, Entry, State};
use super::store::{Side, Target};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Anchor {
    /// The lines commented on, unchanged.
    Lines {
        side: Side,
        path: String,
        start: u32,
        end: u32,
    },
    File {
        path: String,
    },
    Overall,
    Outdated {
        reason: Outdated,
        /// Where the lines were, to show the comment near.
        near: Option<Near>,
        /// What happened to them since, as patch text: the hunks of the
        /// file touching them. Empty when the file is gone or unknown.
        change: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outdated {
    /// The lines commented on were changed.
    Changed,
    /// The file is not there any more.
    FileGone,
    /// The file is there, but its content was not kept.
    NotComparable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Near {
    pub side: Side,
    pub path: String,
    pub line: u32,
}

impl Anchor {
    /// The lines it is on in the comparison, as the diff numbers them. None
    /// for a thread with nowhere in it: one on the whole comparison, or an
    /// outdated one whose lines are gone without a trace.
    pub fn lines(&self) -> Option<(Side, &str, u32, u32)> {
        match self {
            Anchor::Lines {
                side,
                path,
                start,
                end,
            } => Some((*side, path, *start, *end)),
            Anchor::Outdated {
                near: Some(near), ..
            } => Some((near.side, &near.path, near.line, near.line)),
            _ => None,
        }
    }
}

/// Where the comment on `target` is in the comparison `from` → `to`.
/// `written` is the state a comment on lines was written on; the rest do
/// not need one.
pub fn anchor(
    repo: &Repository,
    states: &Path,
    target: &Target,
    written: Option<&State>,
    from: &State,
    to: &State,
) -> Result<Anchor> {
    let (state, side, path, start, end) = match target {
        Target::Overall => return Ok(Anchor::Overall),
        Target::File { path } => return file(repo, states, path, from, to),
        Target::Lines {
            state,
            side,
            path,
            start,
            end,
            ..
        } => (*state, *side, path, *start, *end),
    };
    let lines = |side| Anchor::Lines {
        side,
        path: path.clone(),
        start,
        end,
    };
    // On the state shown after: as written.
    if state == to.id {
        return Ok(lines(Side::New));
    }
    // On the state shown before: in the code after when the lines are
    // there untouched, else where they were written, which the side
    // before shows as they were.
    if state == from.id {
        if side == Side::New {
            if let found @ Anchor::Lines { .. } =
                follow(repo, states, from, to, Side::New, path, start, end)?
            {
                return Ok(found);
            }
        }
        return Ok(lines(Side::Old));
    }
    let written = written.filter(|written| written.id == state);
    let Some(written) = written else {
        anyhow::bail!(
            "anchoring a comment without the state {} it was written on",
            state.0
        );
    };
    let there = match side {
        Side::New => to,
        Side::Old => from,
    };
    follow(repo, states, written, there, side, path, start, end)
}

/// Lines `start..=end` of `path` in `written`, looked for in `there`, shown
/// on `side`.
#[allow(clippy::too_many_arguments)]
fn follow(
    repo: &Repository,
    states: &Path,
    written: &State,
    there: &State,
    side: Side,
    path: &str,
    start: u32,
    end: u32,
) -> Result<Anchor> {
    let before = at(repo, states, written, path)?;
    let Some(before) = content(repo, &before)? else {
        return Ok(outdated(Outdated::NotComparable, None));
    };
    let found = renamed(repo, states, written, there, path)?;
    let after = at(repo, states, there, &found)?;
    if let Entry::Unknown(_) = after {
        return Ok(outdated(Outdated::NotComparable, None));
    }
    let Some(after) = content(repo, &after)? else {
        return Ok(outdated(Outdated::FileGone, None));
    };

    let line = match map(&before, &after, start, end)? {
        Mapped::Moved(by) => {
            return Ok(Anchor::Lines {
                side,
                path: found,
                start: start.saturating_add_signed(by),
                end: end.saturating_add_signed(by),
            })
        }
        Mapped::Touched(line) => line,
    };
    let change = section(
        path,
        &found,
        Some(&before),
        Some(&after),
        Some((start, end)),
        super::diff::CONTEXT,
    )?
    .text;
    Ok(Anchor::Outdated {
        reason: Outdated::Changed,
        near: Some(Near {
            side,
            path: found,
            line,
        }),
        change,
    })
}

fn outdated(reason: Outdated, near: Option<Near>) -> Anchor {
    Anchor::Outdated {
        reason,
        near,
        change: String::new(),
    }
}

/// A comment on a whole file: there while either side has it.
fn file(repo: &Repository, states: &Path, path: &str, from: &State, to: &State) -> Result<Anchor> {
    for state in [to, from] {
        if at(repo, states, state, path)? != Entry::Absent {
            return Ok(Anchor::File { path: path.into() });
        }
    }
    Ok(outdated(Outdated::FileGone, None))
}

fn at(repo: &Repository, states: &Path, state: &State, path: &str) -> Result<Entry> {
    let tree = tree_entries(repo, &state.tree, &[path])?;
    entry(repo, state, states, tree.get(path), path)
}

/// Where `path` of `written` is in `there`: where git saw it renamed to,
/// when neither state touched either end since, else where it was.
fn renamed(
    repo: &Repository,
    states: &Path,
    written: &State,
    there: &State,
    path: &str,
) -> Result<String> {
    if written.tree == there.tree || written.overlay(states, path).is_some() {
        return Ok(path.into());
    }
    for (old, new) in tree_changes(repo, &written.tree, &there.tree)? {
        if old == path
            && new != old
            && there.overlay(states, &new).is_none()
            && at(repo, states, there, path)? == Entry::Absent
        {
            return Ok(new);
        }
    }
    Ok(path.into())
}

#[derive(Debug, PartialEq, Eq)]
enum Mapped {
    /// Untouched, `n` lines further down (or up).
    Moved(i32),
    /// Changed; what was there is now about this line.
    Touched(u32),
}

/// What became of lines `start..=end` of `before` in `after`.
fn map(before: &Content, after: &Content, start: u32, end: u32) -> Result<Mapped> {
    if before.bytes == after.bytes {
        return Ok(Mapped::Moved(0));
    }
    let mut options = DiffOptions::new();
    // No context: each hunk is exactly a change.
    options.context_lines(0).indent_heuristic(true);
    let patch = Patch::from_buffers(&before.bytes, None, &after.bytes, None, Some(&mut options))?;
    if patch.delta().flags().is_binary() {
        return Ok(Mapped::Touched(start));
    }
    let mut by: i64 = 0;
    let mut touched = false;
    for index in 0..patch.num_hunks() {
        let (hunk, _) = patch.hunk(index)?;
        let (first, removed, added) = (hunk.old_start(), hunk.old_lines(), hunk.new_lines());
        // Lines only added sit after old line `first`; anything else
        // replaces old lines `first..first + removed`.
        let (above, inside) = if removed == 0 {
            (first < start, first >= start && first < end)
        } else {
            (
                first + removed <= start,
                first <= end && first + removed > start,
            )
        };
        if above {
            by += i64::from(added) - i64::from(removed);
        } else if inside {
            touched = true;
        } else {
            break;
        }
    }
    let by = by as i32;
    Ok(if touched {
        Mapped::Touched(start.saturating_add_signed(by).max(1))
    } else {
        Mapped::Moved(by)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::repo::tests::{commit_all, run, write, Repos};
    use crate::review::state::{capture, states_dir, StateId, MAX_FILE};

    const AGENT: &str = "agent-1";
    const TEN: &str = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";

    struct Fixture {
        repos: Repos,
        next: u32,
    }

    impl Fixture {
        /// `lib.rs` holding the lines 1 to 10, committed.
        fn new() -> Self {
            let repos = Repos::new();
            write(&repos.clone, "lib.rs", TEN);
            commit_all(&repos.clone, "ten");
            Self { repos, next: 1 }
        }

        fn dir(&self) -> &Path {
            &self.repos.clone
        }

        fn repo(&self) -> Repository {
            Repository::open(&self.repos.clone).unwrap()
        }

        fn capture(&mut self) -> State {
            let state = capture(&self.repo(), AGENT, StateId(self.next), None).unwrap();
            self.next += 1;
            state
        }

        fn anchor(&self, target: &Target, written: &State, from: &State, to: &State) -> Anchor {
            let repo = self.repo();
            anchor(
                &repo,
                &states_dir(&repo, AGENT),
                target,
                Some(written),
                from,
                to,
            )
            .unwrap()
        }
    }

    fn lines(state: &State, side: Side, start: u32, end: u32) -> Target {
        Target::Lines {
            state: state.id,
            side,
            path: "lib.rs".into(),
            start,
            end,
            removed: None,
        }
    }

    fn attached(side: Side, path: &str, start: u32, end: u32) -> Anchor {
        Anchor::Lines {
            side,
            path: path.into(),
            start,
            end,
        }
    }

    fn edit(f: &Fixture, text: &str) {
        write(f.dir(), "lib.rs", text);
    }

    /// The comment on lines 4 to 6 of the first capture, placed in a
    /// comparison of it with the code as it is after `then`.
    fn after(then: &str) -> Anchor {
        let mut f = Fixture::new();
        let written = f.capture();
        edit(&f, then);
        let now = f.capture();
        let base = f.capture_base();
        f.anchor(&lines(&written, Side::New, 4, 6), &written, &base, &now)
    }

    impl Fixture {
        /// A state that is neither the one written on nor the one shown.
        fn capture_base(&mut self) -> State {
            let head = run(self.dir(), &["rev-parse", "HEAD"]).trim().to_string();
            let state =
                crate::review::state::base(&self.repo(), AGENT, StateId(self.next), &head).unwrap();
            self.next += 1;
            state
        }
    }

    #[test]
    fn on_a_state_shown_a_comment_is_where_it_was_written_on_the_side_that_state_is() {
        let mut f = Fixture::new();
        let first = f.capture();
        edit(&f, "changed\n");
        let second = f.capture();
        let target = lines(&first, Side::New, 4, 6);
        assert_eq!(
            f.anchor(&target, &first, &second, &first),
            attached(Side::New, "lib.rs", 4, 6)
        );
        // "Since the last review": what was the code after is now before,
        // and the lines are not in the code after.
        assert_eq!(
            f.anchor(&target, &first, &first, &second),
            attached(Side::Old, "lib.rs", 4, 6)
        );
        let removed = lines(&first, Side::Old, 4, 6);
        assert_eq!(
            f.anchor(&removed, &first, &first, &second),
            attached(Side::Old, "lib.rs", 4, 6)
        );
    }

    #[test]
    fn on_the_state_before_lines_still_in_the_code_after_are_shown_there() {
        let mut f = Fixture::new();
        let first = f.capture();
        edit(&f, &format!("0\n{TEN}"));
        let second = f.capture();
        assert_eq!(
            f.anchor(&lines(&first, Side::New, 4, 6), &first, &first, &second),
            attached(Side::New, "lib.rs", 5, 7)
        );
    }

    #[test]
    fn untouched_lines_stay_where_they_are() {
        assert_eq!(
            after("1\n2\n3\n4\n5\n6\n7\n8\nNINE\n10\n"),
            attached(Side::New, "lib.rs", 4, 6)
        );
    }

    #[test]
    fn lines_follow_what_was_added_and_removed_above_them() {
        assert_eq!(
            after("0\n0\n1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n"),
            attached(Side::New, "lib.rs", 6, 8)
        );
        assert_eq!(
            after("1\n3\n4\n5\n6\n7\n8\n9\n10\n"),
            attached(Side::New, "lib.rs", 3, 5)
        );
        // Added right before the first line, or right after the last.
        assert_eq!(
            after("1\n2\n3\nnew\n4\n5\n6\nnew\n7\n8\n9\n10\n"),
            attached(Side::New, "lib.rs", 5, 7)
        );
    }

    #[test]
    fn a_changed_line_outdates_the_comment_with_what_changed() {
        let anchor = after("1\n2\n3\n4\nFIVE\n6\n7\n8\n9\n10\n");
        let Anchor::Outdated {
            reason,
            near,
            change,
        } = anchor
        else {
            panic!("{anchor:?}")
        };
        assert_eq!(reason, Outdated::Changed);
        assert_eq!(
            near,
            Some(Near {
                side: Side::New,
                path: "lib.rs".into(),
                line: 4
            })
        );
        assert!(change.contains("-5\n+FIVE\n"), "{change}");
        assert!(
            change.starts_with("diff --git a/lib.rs b/lib.rs\n"),
            "{change}"
        );
    }

    #[test]
    fn a_line_added_between_the_lines_commented_on_outdates_it() {
        let anchor = after("1\n2\n3\n4\n5\nnew\n6\n7\n8\n9\n10\n");
        assert!(
            matches!(
                anchor,
                Anchor::Outdated {
                    reason: Outdated::Changed,
                    ..
                }
            ),
            "{anchor:?}"
        );
    }

    #[test]
    fn lines_taken_out_leave_the_comment_near_where_they_were() {
        let anchor = after("0\n1\n2\n3\n7\n8\n9\n10\n");
        let Anchor::Outdated { near, change, .. } = anchor else {
            panic!("{anchor:?}")
        };
        assert_eq!(near.unwrap().line, 5, "one line was added above");
        assert!(change.contains("-4\n-5\n-6\n"), "{change}");
    }

    #[test]
    fn the_change_sent_is_only_the_part_near_the_lines() {
        let mut ten_more = String::from("1\n2\n3\n4\nFIVE\n");
        for n in 6..=30 {
            ten_more += &format!("{n}\n");
        }
        let mut f = Fixture::new();
        let mut thirty = String::new();
        for n in 1..=30 {
            thirty += &format!("{n}\n");
        }
        edit(&f, &thirty);
        commit_all(f.dir(), "thirty");
        let written = f.capture();
        edit(&f, &ten_more.replace("29\n", "TWENTY-NINE\n"));
        let now = f.capture();
        let base = f.capture_base();
        let anchor = f.anchor(&lines(&written, Side::New, 4, 6), &written, &base, &now);
        let Anchor::Outdated { change, .. } = anchor else {
            panic!("{anchor:?}")
        };
        assert!(change.contains("+FIVE"), "{change}");
        assert!(!change.contains("TWENTY-NINE"), "{change}");
    }

    #[test]
    fn a_comment_on_lines_taken_out_is_looked_for_in_the_code_before() {
        let mut f = Fixture::new();
        let written = f.capture();
        edit(&f, "0\n1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n");
        let from = f.capture();
        edit(&f, "gone\n");
        let to = f.capture();
        assert_eq!(
            f.anchor(&lines(&written, Side::Old, 4, 6), &written, &from, &to),
            attached(Side::Old, "lib.rs", 5, 7)
        );
    }

    #[test]
    fn a_file_deleted_since_outdates_its_comments() {
        let mut f = Fixture::new();
        let written = f.capture();
        std::fs::remove_file(f.dir().join("lib.rs")).unwrap();
        let now = f.capture();
        let base = f.capture_base();
        assert_eq!(
            f.anchor(&lines(&written, Side::New, 4, 6), &written, &base, &now),
            outdated(Outdated::FileGone, None)
        );
        let file = Target::File {
            path: "lib.rs".into(),
        };
        assert_eq!(
            f.anchor(&file, &written, &now, &now),
            outdated(Outdated::FileGone, None)
        );
        assert_eq!(
            f.anchor(&file, &written, &base, &now),
            Anchor::File {
                path: "lib.rs".into()
            },
            "still on the side before"
        );
    }

    #[test]
    fn a_file_too_large_to_keep_since_is_not_comparable() {
        let mut f = Fixture::new();
        let written = f.capture();
        let big = std::fs::File::create(f.dir().join("lib.rs")).unwrap();
        big.set_len(MAX_FILE + 1).unwrap();
        let now = f.capture();
        let base = f.capture_base();
        assert_eq!(
            f.anchor(&lines(&written, Side::New, 4, 6), &written, &base, &now),
            outdated(Outdated::NotComparable, None)
        );
    }

    #[test]
    fn a_comment_follows_its_file_where_git_saw_it_renamed() {
        let mut f = Fixture::new();
        let written = f.capture();
        run(f.dir(), &["mv", "lib.rs", "core.rs"]);
        write(f.dir(), "core.rs", &format!("0\n{TEN}"));
        commit_all(f.dir(), "renamed");
        let now = f.capture();
        let base = f.capture_base();
        assert_eq!(
            f.anchor(&lines(&written, Side::New, 4, 6), &written, &base, &now),
            attached(Side::New, "core.rs", 5, 7)
        );
    }

    #[test]
    fn a_comment_on_uncommitted_code_follows_it_into_a_commit() {
        let mut f = Fixture::new();
        edit(&f, "0\n1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n");
        let written = f.capture();
        commit_all(f.dir(), "committed");
        edit(&f, "00\n0\n1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n");
        let now = f.capture();
        let base = f.capture_base();
        assert_eq!(
            f.anchor(&lines(&written, Side::New, 5, 7), &written, &base, &now),
            attached(Side::New, "lib.rs", 6, 8)
        );
    }

    #[test]
    fn overall_comments_are_always_there() {
        let mut f = Fixture::new();
        let state = f.capture();
        assert_eq!(
            f.anchor(&Target::Overall, &state, &state, &state),
            Anchor::Overall
        );
    }

    #[test]
    fn mapping_counts_lines_as_git_numbers_them() {
        let content = |text: &str| Content {
            bytes: text.as_bytes().to_vec(),
            mode: 0o100644,
        };
        let before = content(TEN);
        // Changed above, removed above, added right at the end.
        let after = content("ONE\n3\n4\n5\n6\n7\n8\n9\n10\n11\n");
        assert_eq!(map(&before, &after, 4, 6).unwrap(), Mapped::Moved(-1));
        assert_eq!(map(&before, &after, 10, 10).unwrap(), Mapped::Moved(-1));
        assert_eq!(map(&before, &after, 2, 3).unwrap(), Mapped::Touched(2));
        assert_eq!(map(&before, &before, 1, 10).unwrap(), Mapped::Moved(0));
        // A file that lost its last newline: the last line changed.
        let cut = content("1\n2\n3\n4\n5\n6\n7\n8\n9\n10");
        assert_eq!(map(&before, &cut, 4, 6).unwrap(), Mapped::Moved(0));
        assert_eq!(map(&before, &cut, 10, 10).unwrap(), Mapped::Touched(10));
    }
}
