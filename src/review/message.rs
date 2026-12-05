//! A sent review as the agent reads it.
//!
//! Rendered from what the review keeps — its comments, the states it
//! compared, who sent it — every time it is needed, the same each time:
//! the comments are placed against the review's own states, which are kept
//! as long as it is. Files are named by their path in the repository and
//! states by id, which the agent's review tools take.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use anyhow::Result;
use git2::Repository;

use super::anchor::{anchor, Anchor, Outdated};
use super::state::{self, State};
use super::store::{Comment, SentReview, Side, Target, Verdict};

/// Lines of quoted code kept, and of a change since.
const QUOTE: usize = 20;
const CHANGE: usize = 60;

/// `sent` as the agent reads it, `earlier` being the reviews before it.
pub fn compose(
    repo: &Repository,
    states: &Path,
    earlier: &[SentReview],
    sent: &SentReview,
) -> Result<String> {
    let load = |id| -> Result<State> {
        state::load(states, id)?.ok_or_else(|| anyhow::anyhow!("state {} is gone", id.0))
    };
    let (from, to) = (load(sent.from)?, load(sent.to)?);
    let mut anchors = Vec::new();
    for comment in &sent.comments {
        let written = match comment.target {
            Target::Lines { state, .. } => Some(load(state)?),
            _ => None,
        };
        anchors.push(anchor(
            repo,
            states,
            &comment.target,
            written.as_ref(),
            &from,
            &to,
        )?);
    }
    Ok(render(earlier, sent, &anchors, &to))
}

/// The text of `sent`, each comment placed at its anchor.
pub fn render(earlier: &[SentReview], sent: &SentReview, anchors: &[Anchor], to: &State) -> String {
    let mut out = format!("# Review {}\n\n", sent.id.0);
    let from_is = match earlier.iter().rev().find(|review| review.to == sent.from) {
        Some(review) => format!("review {}", review.id.0),
        None if sent.base_label.is_empty() => "the base".into(),
        None => format!("the base, {}", sent.base_label),
    };
    let _ = writeln!(
        out,
        "From {}. Compares state {} ({from_is}) with state {}.",
        sent.reviewer, sent.from.0, sent.to.0
    );
    let head = match &to.commit {
        Some(commit) => format!(
            "HEAD {} \"{}\"",
            &commit.id[..commit.id.len().min(7)],
            commit.subject
        ),
        None => "before the first commit".into(),
    };
    let uncommitted = if to.listed().next().is_some() {
        ", with uncommitted changes"
    } else {
        ""
    };
    let _ = writeln!(
        out,
        "Line numbers are state {}: taken {}, {head}{uncommitted}.",
        sent.to.0,
        utc(to.taken)
    );
    match sent.verdict {
        Some(Verdict::Approve) => {
            out += "\n**Approved.** You may commit this work, \
                                          taking in whatever is said below first.\n"
        }
        Some(Verdict::RequestChanges) => {
            out += "\n**Changes requested.** Work through \
                                                 what is said below and do not commit yet: \
                                                 the user reviews again.\n"
        }
        None => {}
    }

    // What the reviewer said of the review as a whole, then the comments
    // on it as a whole.
    let mut overall: Vec<String> = Some(sent.summary.trim())
        .filter(|summary| !summary.is_empty())
        .map(str::to_string)
        .into_iter()
        .collect();
    // By file, then by where in it: the whole file, lines, and comments
    // with nowhere left to be.
    let mut files: BTreeMap<&str, Vec<((u8, u32), String)>> = BTreeMap::new();
    for (comment, anchor) in sent.comments.iter().zip(anchors) {
        match anchor {
            Anchor::Overall => overall.push(comment.body.trim_end().to_string()),
            Anchor::File { path } => files.entry(path).or_default().push((
                (0, 0),
                format!("### The whole file\n\n{}\n", comment.body.trim_end()),
            )),
            Anchor::Lines {
                side,
                path,
                start,
                end,
            } => {
                let mut block = format!("### {}", lines(*start, *end));
                if *side == Side::Old {
                    let _ = write!(block, " of state {}", sent.from.0);
                }
                block += "\n\n";
                block += &quote(path, &comment.code);
                block += comment.body.trim_end();
                block += "\n";
                files.entry(path).or_default().push(((1, *start), block));
            }
            Anchor::Outdated {
                reason,
                near,
                change,
            } => {
                let path = near
                    .as_ref()
                    .map(|near| near.path.as_str())
                    .or_else(|| written_path(comment))
                    .unwrap_or_default();
                let looked_in = match near.as_ref().map(|near| near.side) {
                    Some(Side::Old) => sent.from,
                    _ => sent.to,
                };
                let block = outdated(comment, *reason, change, path, looked_in.0);
                let at = near.as_ref().map_or((2, 0), |near| (1, near.line));
                files.entry(path).or_default().push((at, block));
            }
        }
    }

    if !overall.is_empty() {
        out += "\n## Overall\n";
        for body in overall {
            out += "\n";
            out += &body;
            out += "\n";
        }
    }
    for (path, mut blocks) in files {
        blocks.sort_by_key(|(at, _)| *at);
        let _ = write!(out, "\n## {path}\n");
        for (_, block) in blocks {
            out += "\n";
            out += &block;
        }
    }
    out
}

fn written_path(comment: &Comment) -> Option<&str> {
    match &comment.target {
        Target::Lines { path, .. } | Target::File { path } => Some(path),
        Target::Overall => None,
    }
}

fn lines(start: u32, end: u32) -> String {
    if start == end {
        format!("Line {start}")
    } else {
        format!("Lines {start}–{end}")
    }
}

/// An outdated comment: what it was on, what it says, and what became of
/// its lines in state `looked_in`, the file being at `path` there.
fn outdated(
    comment: &Comment,
    reason: Outdated,
    change: &str,
    path: &str,
    looked_in: u32,
) -> String {
    let mut out = String::from("### Outdated: ");
    match &comment.target {
        Target::Lines {
            state,
            path: written,
            start,
            end,
            ..
        } => {
            out += &lines(*start, *end).to_lowercase();
            if written != path {
                let _ = write!(out, " of {written}");
            }
            let _ = write!(out, ", written on state {}", state.0);
        }
        _ => out += "the whole file",
    }
    out += "\n\n";
    out += match reason {
        Outdated::Changed => "The lines have changed since.",
        Outdated::FileGone => "The file is gone since.",
        Outdated::NotComparable => {
            "The file's content since was not kept (too large, or not a regular file)."
        }
    };
    out += "\n\n";
    if let Some(path) = written_path(comment) {
        out += &quote(path, &comment.code);
    }
    out += comment.body.trim_end();
    out += "\n";
    if !change.is_empty() {
        let lines: Vec<&str> = change.lines().collect();
        out += "\nChanged since:\n";
        let shown = lines.len().min(CHANGE);
        out += &fenced("diff", &lines[..shown]);
        if lines.len() > shown {
            let written = match comment.target {
                Target::Lines { state, .. } => state.0,
                _ => looked_in,
            };
            let _ = writeln!(
                out,
                "{} more lines: review_diff(from: {written}, to: {looked_in}, paths: [\"{path}\"])",
                lines.len() - shown
            );
        }
    }
    out
}

/// Code as quoted: fenced, in the file's language, long quotes cut in the
/// middle. Nothing for no code.
fn quote(path: &str, code: &[String]) -> String {
    if code.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = code.iter().map(String::as_str).collect();
    let mut text = if lines.len() > QUOTE {
        let keep = (QUOTE - 4) / 2;
        let cut = format!("… {} lines …", lines.len() - 2 * keep);
        let mut kept = lines[..keep].to_vec();
        kept.push(&cut);
        kept.extend_from_slice(&lines[lines.len() - keep..]);
        fenced(language(path), &kept)
    } else {
        fenced(language(path), &lines)
    };
    text += "\n";
    text
}

/// `lines` in a code fence longer than any run of backticks in them.
fn fenced(language: &str, lines: &[&str]) -> String {
    let longest = lines
        .iter()
        .flat_map(|line| line.split(|c| c != '`'))
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(3));
    let mut out = format!("{fence}{language}\n");
    for line in lines {
        out += line;
        out += "\n";
    }
    out += &fence;
    out += "\n";
    out
}

fn language(path: &str) -> &'static str {
    let extension = Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    match extension {
        "rs" => "rust",
        "py" => "python",
        "js" | "mjs" | "cjs" => "javascript",
        "ts" | "tsx" => "typescript",
        "go" => "go",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" => "cpp",
        "java" => "java",
        "kt" => "kotlin",
        "rb" => "ruby",
        "sh" | "bash" => "bash",
        "toml" => "toml",
        "json" => "json",
        "yaml" | "yml" => "yaml",
        "md" => "markdown",
        "html" => "html",
        "css" => "css",
        "sql" => "sql",
        "nix" => "nix",
        _ => "",
    }
}

/// Seconds since the epoch as `2026-12-05 14:02 UTC`: no timezone database
/// here to say local time.
pub(super) fn utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let day = secs % 86_400;
    // Howard Hinnant's days-to-civil.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        day / 3600,
        (day % 3600) / 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::anchor::Near;
    use crate::review::repo::tests::{commit_all, write, Repos};
    use crate::review::state::{capture, states_dir, CommitInfo, StateId};
    use crate::review::store::{BaseChoice, ResolvedBase, Review, ReviewId, View};

    fn state(id: u32, uncommitted: bool) -> State {
        State {
            id: StateId(id),
            taken: 1_764_943_320, // 2025-12-05 14:02 UTC
            tree: "0".repeat(40),
            commit: Some(CommitInfo {
                id: "a1b2c3d4e5".into(),
                subject: "parse headers".into(),
            }),
            files: if uncommitted {
                vec!["src/parser.rs".into()]
            } else {
                vec![]
            },
            symlinks: vec![],
            deleted: vec![],
            omitted: vec![],
        }
    }

    fn comment(target: Target, code: &[&str], body: &str) -> Comment {
        Comment {
            target,
            code: code.iter().map(|line| line.to_string()).collect(),
            body: body.into(),
            written: 0,
        }
    }

    fn on(path: &str, state: u32, start: u32, end: u32) -> Target {
        Target::Lines {
            state: StateId(state),
            side: Side::New,
            path: path.into(),
            start,
            end,
        }
    }

    fn review(id: u32, from: u32, to: u32, comments: Vec<Comment>) -> SentReview {
        SentReview {
            id: ReviewId(id),
            sent: 0,
            from: StateId(from),
            to: StateId(to),
            base_label: "origin/main".into(),
            reviewer: "Till (@till)".into(),
            verdict: None,
            summary: String::new(),
            comments,
        }
    }

    #[test]
    fn a_review_names_who_sent_it_what_it_compares_and_what_its_line_numbers_are() {
        let sent = review(1, 1, 2, vec![comment(Target::Overall, &[], "Fine.")]);
        let text = render(&[], &sent, &[Anchor::Overall], &state(2, true));
        assert_eq!(
            text,
            "# Review 1\n\n\
             From Till (@till). Compares state 1 (the base, origin/main) with state 2.\n\
             Line numbers are state 2: taken 2025-12-05 14:02 UTC, HEAD a1b2c3d \"parse headers\", \
             with uncommitted changes.\n\
             \n## Overall\n\nFine.\n"
        );
        let first = review(1, 1, 4, vec![]);
        let second = review(2, 4, 7, vec![]);
        let text = render(&[first], &second, &[], &state(7, false));
        assert!(
            text.contains("Compares state 4 (review 1) with state 7."),
            "{text}"
        );
        assert!(text.contains("\"parse headers\".\n"), "{text}");
    }

    #[test]
    fn the_verdict_and_the_overall_message_come_first() {
        let mut sent = review(1, 1, 2, vec![comment(Target::Overall, &[], "And a test.")]);
        sent.verdict = Some(Verdict::RequestChanges);
        sent.summary = "Close, but the parser panics.".into();
        let text = render(&[], &sent, &[Anchor::Overall], &state(2, false));
        assert!(
            text.contains("\n**Changes requested.** Work through"),
            "{text}"
        );
        assert!(
            text.ends_with("## Overall\n\nClose, but the parser panics.\n\nAnd a test.\n"),
            "{text}"
        );
        sent.verdict = Some(Verdict::Approve);
        sent.summary = String::new();
        let text = render(&[], &sent, &[Anchor::Overall], &state(2, false));
        assert!(text.contains("\n**Approved.** You may commit"), "{text}");
        sent.verdict = None;
        let text = render(&[], &sent, &[Anchor::Overall], &state(2, false));
        assert!(
            !text.contains("**"),
            "an earlier review says neither: {text}"
        );
    }

    #[test]
    fn comments_come_overall_first_then_by_file_and_line() {
        let comments = vec![
            comment(on("src/b.rs", 2, 30, 30), &["late"], "third"),
            comment(Target::Overall, &[], "first"),
            comment(on("src/b.rs", 2, 3, 4), &["x", "y"], "second"),
            comment(
                Target::File {
                    path: "src/b.rs".into(),
                },
                &[],
                "whole",
            ),
            comment(on("src/a.rs", 1, 9, 9), &["gone"], "removed"),
        ];
        let anchors = vec![
            Anchor::Lines {
                side: Side::New,
                path: "src/b.rs".into(),
                start: 30,
                end: 30,
            },
            Anchor::Overall,
            Anchor::Lines {
                side: Side::New,
                path: "src/b.rs".into(),
                start: 3,
                end: 4,
            },
            Anchor::File {
                path: "src/b.rs".into(),
            },
            Anchor::Lines {
                side: Side::Old,
                path: "src/a.rs".into(),
                start: 9,
                end: 9,
            },
        ];
        let sent = review(1, 1, 2, comments);
        let text = render(&[], &sent, &anchors, &state(2, false));
        let body = &text[text.find("## Overall").unwrap()..];
        assert_eq!(
            body,
            "## Overall\n\nfirst\n\
             \n## src/a.rs\n\n### Line 9 of state 1\n\n```rust\ngone\n```\n\nremoved\n\
             \n## src/b.rs\n\n### The whole file\n\nwhole\n\
             \n### Lines 3–4\n\n```rust\nx\ny\n```\n\nsecond\n\
             \n### Line 30\n\n```rust\nlate\n```\n\nthird\n"
        );
    }

    #[test]
    fn an_outdated_comment_says_why_what_it_was_on_and_what_changed() {
        let change = "diff --git a/src/p.rs b/src/p.rs\n--- a/src/p.rs\n+++ b/src/p.rs\n@@ -12 +12 @@\n-old\n+new";
        let sent = review(
            2,
            4,
            7,
            vec![
                comment(on("src/p.rs", 3, 12, 14), &["old"], "Use a Result."),
                comment(on("src/gone.rs", 3, 1, 1), &["x"], "Why?"),
            ],
        );
        let anchors = vec![
            Anchor::Outdated {
                reason: Outdated::Changed,
                near: Some(Near {
                    side: Side::New,
                    path: "src/p.rs".into(),
                    line: 12,
                }),
                change: change.into(),
            },
            Anchor::Outdated {
                reason: Outdated::FileGone,
                near: None,
                change: String::new(),
            },
        ];
        let text = render(&[], &sent, &anchors, &state(7, false));
        assert!(
            text.contains(
                "## src/gone.rs\n\n### Outdated: line 1, written on state 3\n\n\
                 The file is gone since.\n\n```rust\nx\n```\n\nWhy?\n"
            ),
            "{text}"
        );
        let gone = &text[text.find("## src/gone.rs").unwrap()..text.find("## src/p.rs").unwrap()];
        assert!(!gone.contains("Changed since"), "{gone}");
        assert!(
            text.contains(
                "## src/p.rs\n\n### Outdated: lines 12–14, written on state 3\n\n\
                 The lines have changed since.\n\n```rust\nold\n```\n\nUse a Result.\n\
                 \nChanged since:\n```diff\n"
            ),
            "{text}"
        );
        assert!(text.contains("-old\n+new\n```\n"), "{text}");
    }

    #[test]
    fn an_outdated_comment_whose_file_moved_names_where_it_was() {
        let sent = review(1, 1, 2, vec![comment(on("old.rs", 1, 2, 2), &[], "Hm.")]);
        let anchors = vec![Anchor::Outdated {
            reason: Outdated::Changed,
            near: Some(Near {
                side: Side::New,
                path: "new.rs".into(),
                line: 5,
            }),
            change: "x".into(),
        }];
        let text = render(&[], &sent, &anchors, &state(2, false));
        assert!(
            text.contains("## new.rs\n\n### Outdated: line 2 of old.rs, written on state 1\n"),
            "{text}"
        );
    }

    #[test]
    fn long_quotes_and_changes_are_cut() {
        let code: Vec<String> = (1..=50).map(|n| format!("line {n}")).collect();
        let quoted = quote("a.rs", &code);
        assert_eq!(quoted.lines().count(), 2 + 8 + 1 + 8 + 1);
        assert!(
            quoted.contains("line 8\n… 34 lines …\nline 43\n"),
            "{quoted}"
        );

        let change: String = (1..=100).map(|n| format!("+{n}\n")).collect();
        let text = outdated(
            &comment(on("a.rs", 3, 1, 1), &[], "x"),
            Outdated::Changed,
            &change,
            "a.rs",
            7,
        );
        assert!(
            text.contains(
                "+60\n```\n40 more lines: review_diff(from: 3, to: 7, paths: [\"a.rs\"])\n"
            ),
            "{text}"
        );
        assert!(!text.contains("+61\n"));
    }

    #[test]
    fn a_quote_holding_backticks_gets_a_longer_fence() {
        let code = vec!["let s = \"```\";".to_string()];
        assert_eq!(
            quote("a.md", &code),
            "````markdown\nlet s = \"```\";\n````\n\n"
        );
        assert_eq!(quote("Makefile", &["all:".into()]), "```\nall:\n```\n\n");
    }

    #[test]
    fn times_are_utc_dates() {
        assert_eq!(utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc(951_782_400), "2000-02-29 00:00 UTC");
        assert_eq!(utc(1_764_943_320), "2025-12-05 14:02 UTC");
    }

    #[test]
    fn a_review_rendered_again_is_what_was_sent() {
        let repos = Repos::new();
        let repo = Repository::open(&repos.clone).unwrap();
        let states = states_dir(&repo, "agent-1");
        write(&repos.clone, "lib.rs", "one\nTWO\nthree\n");
        let first = capture(&repo, "agent-1", StateId(1), None).unwrap();
        commit_all(&repos.clone, "two");
        write(&repos.clone, "lib.rs", "zero\none\nTWO\nthree\n");
        let second = capture(&repo, "agent-1", StateId(2), None).unwrap();

        let mut review = Review {
            base: BaseChoice {
                resolved: Some(ResolvedBase {
                    state: first.id,
                    label: "HEAD".into(),
                    note: None,
                }),
                ..BaseChoice::default()
            },
            current: Some(second.id),
            view: View::default(),
            next_state: 3,
            ..Review::default()
        };
        review
            .comment(
                on("lib.rs", 1, 2, 2),
                vec!["TWO".into()],
                "Why caps?".into(),
                0,
            )
            .unwrap();
        let sent = review
            .prepare(
                "Till".into(),
                crate::review::store::Verdict::RequestChanges,
                String::new(),
                0,
            )
            .unwrap();
        let text = compose(&repo, &states, &review.reviews, &sent).unwrap();
        // Written on the state compared from, its line still there after.
        assert!(
            text.contains("### Line 3\n\n```rust\nTWO\n```\n\nWhy caps?\n"),
            "{text}"
        );
        review.record(sent.clone()).unwrap();
        let again = compose(&repo, &states, &review.reviews[..0], &review.reviews[0]).unwrap();
        assert_eq!(again, text);
    }
}
