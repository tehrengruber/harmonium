//! A sent review, or a question, as the agent reads it.
//!
//! Rendered from what the review keeps — its threads, the states it
//! compared, who sent it — every time it is needed, the same each time:
//! the threads are placed against the review's own states, which are kept
//! as long as it is. A review carries only the messages it sends from each
//! thread; the agent reads a thread's others with its tools. Files are named by their path in the repository and states by
//! id, which those tools take.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context as _, Result};
use git2::{DiffOptions, Patch, Repository};

use super::anchor::{anchor, Anchor, Outdated};
use super::diff;
use super::revert::Effect;
use super::state::{self, State};
use super::store::{
    By, Message, Removed, Review, SentReview, Side, Target, Thread, ThreadId, Verdict,
};

/// Lines of quoted code kept, and of a change since.
const QUOTE: usize = 20;
const CHANGE: usize = 60;

/// What one thread says in a review: the messages it sends there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Said {
    pub thread: ThreadId,
    pub target: Target,
    /// The lines it is about, as its state has them.
    pub code: Vec<String>,
    /// For lines picked with lines taken out, the change across them as a
    /// hunk: see [`picked_change`].
    pub picked: Option<String>,
    /// How many of the thread's messages came before these.
    pub earlier: usize,
    /// Each message's text, and the code it suggests.
    pub bodies: Vec<(String, Option<String>)>,
}

/// Whether `message` of `thread` is one the review `sent` sends: sent with
/// it, or the draft it is sending. Not those of it sent at once: the agent
/// has them already.
fn in_review(sent: &SentReview, thread: &Thread, message: &Message) -> bool {
    !message.sent_now
        && (message.by == By::Review(sent.id)
            || (message.by == By::Draft
                && sent.sending.iter().any(|(id, written, body)| {
                    *id == thread.id && *written == message.written && *body == message.body
                })))
}

/// The lines `target` is about, as the state it names has them; none for
/// a file or the whole, or for lines not text.
pub fn quote_lines(repo: &Repository, states: &Path, target: &Target) -> Result<Vec<String>> {
    let Target::Lines {
        state,
        path,
        start,
        end,
        ..
    } = target
    else {
        return Ok(Vec::new());
    };
    let state = state::load(states, *state)?.context("the state is gone")?;
    let Some(text) = diff::text(repo, states, &state, path)? else {
        return Ok(Vec::new());
    };
    Ok(text
        .lines()
        .skip(*start as usize - 1)
        .take((*end - *start + 1) as usize)
        .map(str::to_string)
        .collect())
}

/// For a comment on lines picked across the unified diff, new lines and
/// lines taken out together, the change from the state the ones taken out
/// are in to the state the new ones are, cut to the lines picked on either
/// side: a hunk, as the user saw it. None for lines of one side.
pub fn picked_change(repo: &Repository, states: &Path, target: &Target) -> Result<Option<String>> {
    let Target::Lines {
        state,
        path,
        start,
        end,
        removed: Some(removed),
        ..
    } = target
    else {
        return Ok(None);
    };
    let load = |id| state::load(states, id)?.context("the state is gone");
    let (before, after) = (load(removed.state)?, load(*state)?);
    let (Some(old), Some(new)) = (
        diff::text(repo, states, &before, &removed.path)?,
        diff::text(repo, states, &after, path)?,
    ) else {
        return Ok(None);
    };
    excerpt(&old, &new, (removed.start, removed.end), (*start, *end))
}

/// The change from `old` to `new` cut to the lines of `old` in `old_lines`
/// and of `new` in `new_lines`, both from 1 and inclusive, as a hunk;
/// none when it has no lines.
pub fn excerpt(
    old: &str,
    new: &str,
    old_lines: (u32, u32),
    new_lines: (u32, u32),
) -> Result<Option<String>> {
    let within = |line: Option<u32>, (start, end): (u32, u32)| {
        line.is_some_and(|line| (start..=end).contains(&line))
    };
    let mut kept = Vec::new();
    let (mut old_at, mut new_at) = (None, None);
    let (mut old_count, mut new_count) = (0, 0);
    for (mark, on_old, on_new, text) in changed(old, new)? {
        if !within(on_old, old_lines) && !within(on_new, new_lines) {
            continue;
        }
        if let Some(line) = on_old {
            old_at.get_or_insert(line);
            old_count += 1;
        }
        if let Some(line) = on_new {
            new_at.get_or_insert(line);
            new_count += 1;
        }
        kept.push(format!("{mark}{text}"));
    }
    if kept.is_empty() {
        return Ok(None);
    }
    // A side with no lines is named by the line before, as git does.
    let start = |at: Option<u32>, (first, _): (u32, u32)| at.unwrap_or(first.saturating_sub(1));
    let mut out = format!(
        "@@ -{},{old_count} +{},{new_count} @@\n",
        start(old_at, old_lines),
        start(new_at, new_lines)
    );
    for line in kept {
        out += &line;
        out += "\n";
    }
    Ok(Some(out))
}

/// Where a comment on lines is, as a heading says it: its lines, numbered
/// `start..=end` where it is shown, and those taken out it is on too.
fn lines_on(start: u32, end: u32, removed: Option<&Removed>) -> String {
    let mut out = lines(start, end);
    if let Some(removed) = removed {
        let _ = write!(
            out,
            ", with {} of state {} taken out",
            lines(removed.start, removed.end).to_lowercase(),
            removed.state.0
        );
    }
    out
}

/// The `removed` of a comment on lines, if any.
fn removed_of(target: &Target) -> Option<&Removed> {
    match target {
        Target::Lines { removed, .. } => removed.as_ref(),
        _ => None,
    }
}

/// What `thread` says in the messages `ours` picks, if any.
fn said(
    repo: &Repository,
    states: &Path,
    thread: &Thread,
    ours: impl Fn(&Message) -> bool,
) -> Option<Said> {
    let earlier = thread.messages.iter().position(&ours)?;
    Some(Said {
        thread: thread.id,
        target: thread.target.clone(),
        code: quote_lines(repo, states, &thread.target).unwrap_or_default(),
        picked: picked_change(repo, states, &thread.target).unwrap_or_default(),
        earlier,
        bodies: thread
            .messages
            .iter()
            .filter(|message| ours(message))
            .map(|message| (message.body.clone(), message.suggestion.clone()))
            .collect(),
    })
}

/// `sent` as the agent reads it: recorded in `review`, or about to be.
pub fn compose(
    repo: &Repository,
    states: &Path,
    review: &Review,
    sent: &SentReview,
) -> Result<String> {
    let load = |id| -> Result<State> {
        state::load(states, id)?.ok_or_else(|| anyhow::anyhow!("state {} is gone", id.0))
    };
    let (from, to) = (load(sent.from)?, load(sent.to)?);
    let said: Vec<Said> = review
        .threads
        .iter()
        .filter_map(|thread| said(repo, states, thread, |m| in_review(sent, thread, m)))
        .collect();
    let mut anchors = Vec::new();
    for said in &said {
        let written = match said.target {
            Target::Lines { state, .. } => Some(load(state)?),
            _ => None,
        };
        anchors.push(anchor(
            repo,
            states,
            &said.target,
            written.as_ref(),
            &from,
            &to,
        )?);
    }
    let earlier: Vec<SentReview> = review
        .reviews
        .iter()
        .filter(|earlier| earlier.id < sent.id)
        .cloned()
        .collect();
    Ok(render(&earlier, sent, &said, &anchors, &to))
}

/// The text of `sent`, each thread's messages placed at its anchor.
pub fn render(
    earlier: &[SentReview],
    sent: &SentReview,
    said: &[Said],
    anchors: &[Anchor],
    to: &State,
) -> String {
    let mut out = format!("# Review {}\n\n", sent.id.0);
    let from_is = compared_from(earlier, sent);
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
    out += match sent.verdict {
        Some(Verdict::Approve) => {
            "\n**Approved.** You may commit this work, taking in whatever is said below first.\n"
        }
        Some(Verdict::RequestChanges) => {
            "\n**Changes requested.** Work through what is said below and do not commit yet: \
             the user reviews again.\n"
        }
        Some(Verdict::Comment) => {
            "\n**Comments only.** Answer in the threads; do not change the code for this \
             review.\n"
        }
        None => "",
    };
    if !said.is_empty() {
        out += "\nReply in every thread above with reply_to_thread(thread, text), and resolve \
                one with resolve_thread(thread). review_threads shows every thread's messages. The user \
                reads only the threads: do not repeat your answers in your session's output.\n";
    }

    // What the reviewer said of the review as a whole, then the threads on
    // it as a whole.
    let mut overall: Vec<String> = Some(sent.summary.trim())
        .filter(|summary| !summary.is_empty())
        .map(str::to_string)
        .into_iter()
        .collect();
    // By file, then by where in it: the whole file, lines, and threads
    // with nowhere left to be.
    let mut files: BTreeMap<String, Vec<((u8, u32), String)>> = BTreeMap::new();
    for (said, anchor) in said.iter().zip(anchors) {
        match anchor {
            Anchor::Overall => overall.push(body(said, &format!("Thread {}:", said.thread.0))),
            Anchor::File { path } => files.entry(path.clone()).or_default().push((
                (0, 0),
                format!(
                    "### Thread {} · the whole file\n\n{}",
                    said.thread.0,
                    body(said, "")
                ),
            )),
            Anchor::Lines {
                side,
                path,
                start,
                end,
            } => {
                let removed = removed_of(&said.target);
                let mut block = format!(
                    "### Thread {} · {}",
                    said.thread.0,
                    lines_on(*start, *end, removed)
                );
                if *side == Side::Old {
                    let _ = write!(block, " of state {}", sent.from.0);
                }
                block += "\n\n";
                block += &quote_said(path, &said.code, said.picked.as_deref());
                block += &body(said, "");
                files
                    .entry(path.clone())
                    .or_default()
                    .push(((1, *start), block));
            }
            Anchor::Outdated {
                reason,
                near,
                change,
            } => {
                let path = near
                    .as_ref()
                    .map(|near| near.path.clone())
                    .or_else(|| written_path(&said.target).map(str::to_string))
                    .unwrap_or_default();
                let looked_in = match near.as_ref().map(|near| near.side) {
                    Some(Side::Old) => sent.from,
                    _ => sent.to,
                };
                let block = outdated(said, *reason, change, &path, looked_in.0);
                let at = near.as_ref().map_or((2, 0), |near| (1, near.line));
                files.entry(path).or_default().push((at, block));
            }
        }
    }

    if !overall.is_empty() {
        out += "\n## Overall\n";
        for body in overall {
            out += "\n";
            out += body.trim_end();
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

/// What `sent` compared from, as named in its text: the review before it
/// whose code that was, else the base.
pub fn compared_from(earlier: &[SentReview], sent: &SentReview) -> String {
    match earlier.iter().rev().find(|review| review.to == sent.from) {
        Some(review) => format!("review {}", review.id.0),
        None if sent.base_label.is_empty() => "the base".into(),
        None => format!("the base, {}", sent.base_label),
    }
}

/// A thread's messages in a review, after `lead`, and how many came
/// before them.
fn body(said: &Said, lead: &str) -> String {
    let mut out = lead.to_string();
    if said.earlier > 0 {
        if !out.is_empty() {
            out += "\n";
        }
        let _ = writeln!(
            out,
            "({} earlier {} in this thread: review_threads.)\n",
            said.earlier,
            if said.earlier == 1 {
                "message"
            } else {
                "messages"
            }
        );
    } else if !out.is_empty() {
        out += " ";
    }
    let bodies: Vec<String> = said
        .bodies
        .iter()
        .map(|(body, suggestion)| said_in(&said.target, &said.code, body, suggestion.as_deref()))
        .collect();
    out += &bodies.join("\n\n");
    out += "\n";
    out
}

/// One message: its text, then the code it suggests, as a diff of the
/// lines `code` of `target`.
fn said_in(target: &Target, code: &[String], body: &str, suggestion: Option<&str>) -> String {
    let mut out = body.trim_end().to_string();
    if let (Some(suggestion), Target::Lines { start, end, .. }) = (suggestion, target) {
        if !out.is_empty() {
            out += "\n\n";
        }
        // Picked with lines taken out, the lines it replaces are the new
        // ones, in the state they are in.
        let of_state = match target {
            Target::Lines {
                state,
                removed: Some(_),
                ..
            } => format!(" of state {}", state.0),
            _ => String::new(),
        };
        let _ = writeln!(
            out,
            "Suggested in place of {}{of_state}:",
            lines(*start, *end).to_lowercase()
        );
        let hunk = suggestion_hunk(*start, code, suggestion);
        let hunk: Vec<&str> = hunk.lines().collect();
        out += fenced("diff", &hunk).trim_end();
    }
    out
}

/// The hunk that puts `suggestion` in place of the lines `code`, the first
/// of them line `start`: the lines both have as context, the rest taken
/// out and put in.
pub fn suggestion_hunk(start: u32, code: &[String], suggestion: &str) -> String {
    let old: String = code.iter().map(|line| format!("{line}\n")).collect();
    let new: String = suggestion.lines().map(|line| format!("{line}\n")).collect();
    let lines = changed(&old, &new).unwrap_or_else(|_| {
        // Not diffed: all of it out, all of it in.
        let mut lines: Vec<Line> = old
            .lines()
            .map(|text| ('-', None, None, text.into()))
            .collect();
        lines.extend(new.lines().map(|text| ('+', None, None, text.into())));
        lines
    });
    let mut out = format!(
        "@@ -{start},{} +{start},{} @@\n",
        code.len(),
        suggestion.lines().count()
    );
    for (mark, _, _, text) in lines {
        out.push(mark);
        out += &text;
        out.push('\n');
    }
    out
}

/// A line of a change: its mark, its numbers in the old and new text, and
/// its text.
type Line = (char, Option<u32>, Option<u32>, String);

/// Every line of the change from `old` to `new`, those both have too.
fn changed(old: &str, new: &str) -> Result<Vec<Line>> {
    let mut options = DiffOptions::new();
    let whole = u32::try_from(old.lines().count() + new.lines().count()).unwrap_or(u32::MAX);
    options.context_lines(whole).indent_heuristic(true);
    let patch = Patch::from_buffers(
        old.as_bytes(),
        None,
        new.as_bytes(),
        None,
        Some(&mut options),
    )?;
    let mut lines = Vec::new();
    for index in 0..patch.num_hunks() {
        for at in 0..patch.num_lines_in_hunk(index)? {
            let line = patch.line_in_hunk(index, at)?;
            let mark = line.origin();
            if matches!(mark, ' ' | '-' | '+') {
                let text = String::from_utf8_lossy(line.content());
                lines.push((
                    mark,
                    line.old_lineno(),
                    line.new_lineno(),
                    text.trim_end_matches(['\n', '\r']).to_string(),
                ));
            }
        }
    }
    if lines.is_empty() {
        // The same: no hunks.
        lines = old
            .lines()
            .enumerate()
            .map(|(at, text)| {
                let at = u32::try_from(at + 1).ok();
                (' ', at, at, text.to_string())
            })
            .collect();
    }
    Ok(lines)
}

/// A comment sent at once in thread `id` of `review`, as the agent reads it.
pub fn compose_ask(
    repo: &Repository,
    states: &Path,
    review: &Review,
    id: ThreadId,
    question: &str,
    suggestion: Option<&str>,
    from_name: &str,
) -> Result<String> {
    let thread = review.thread(id).context("no such thread")?;
    let code = quote_lines(repo, states, &thread.target).unwrap_or_default();
    let picked = picked_change(repo, states, &thread.target).unwrap_or_default();
    Ok(render_ask(
        id,
        &thread.target,
        &code,
        picked.as_deref(),
        question,
        suggestion,
        from_name,
    ))
}

/// What the user did to the agent's own files, as the agent reads it: a
/// revert of part of what the review compares, or the undo of one. The
/// code under it changed and nothing else would say so.
pub fn render_revert(effect: &Effect, undone: bool, from_name: &str) -> String {
    let path = effect.what.path();
    if undone {
        return format!(
            "# The user undid a revert of {path}\n\n\
             {from_name} put back what they had reverted there. It holds again \
             what you wrote before that; nothing else has changed.\n"
        );
    }
    format!(
        "# The user reverted part of your code\n\n\
         {from_name} reverted {}.\n\n\
         That is the code as the base of the comparison they are reviewing had \
         it, written into your working tree: the file no longer holds what you \
         last wrote there. Read it again before editing it, and leave the change \
         reverted unless the user asks for it back.\n",
        effect.description()
    )
}

pub fn render_ask(
    id: ThreadId,
    target: &Target,
    code: &[String],
    picked: Option<&str>,
    question: &str,
    suggestion: Option<&str>,
    from_name: &str,
) -> String {
    let mut out = format!("# Comment in thread {}\n\n", id.0);
    let on = match target {
        Target::Lines {
            state,
            path,
            start,
            end,
            removed,
            ..
        } => format!(
            "{path}, {} of state {}{}",
            lines(*start, *end).to_lowercase(),
            state.0,
            removed.as_ref().map_or(String::new(), |removed| format!(
                ", with {} of state {} taken out",
                lines(removed.start, removed.end).to_lowercase(),
                removed.state.0
            ))
        ),
        Target::File { path } => format!("{path} as a whole"),
        Target::Overall => "the change as a whole".into(),
    };
    let _ = writeln!(
        out,
        "From {from_name}, on {on}. review_threads shows the whole thread."
    );
    out += "\n";
    if let Some(path) = written_path(target) {
        out += &quote_said(path, code, picked);
    }
    out += &said_in(target, code, question, suggestion);
    let _ = write!(
        out,
        "\n\nReply with reply_to_thread({}, text), always: if this asks for a change, make it \
         and reply with what you did; if you are not sure it does, reply first. The user reads \
         only the thread: do not repeat your reply in your session's output.\n",
        id.0
    );
    out
}

fn written_path(target: &Target) -> Option<&str> {
    match target {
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

/// An outdated thread: what it was on, what it says, and what became of
/// its lines in state `looked_in`, the file being at `path` there.
fn outdated(said: &Said, reason: Outdated, change: &str, path: &str, looked_in: u32) -> String {
    let mut out = format!("### Thread {} · Outdated: ", said.thread.0);
    match &said.target {
        Target::Lines {
            state,
            path: written,
            start,
            end,
            ..
        } => {
            out += &lines(*start, *end).to_lowercase();
            if let Some(removed) = removed_of(&said.target) {
                let _ = write!(
                    out,
                    ", with {} of state {} taken out",
                    lines(removed.start, removed.end).to_lowercase(),
                    removed.state.0
                );
            }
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
    if let Some(path) = written_path(&said.target) {
        out += &quote_said(path, &said.code, said.picked.as_deref());
    }
    out += &body(said, "");
    if !change.is_empty() {
        let lines: Vec<&str> = change.lines().collect();
        out += "\nChanged since:\n";
        let shown = lines.len().min(CHANGE);
        out += &fenced("diff", &lines[..shown]);
        if lines.len() > shown {
            let written = match said.target {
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

/// What a comment is on, as quoted: the change across the lines `picked`
/// with lines taken out, else the lines `code`.
fn quote_said(path: &str, code: &[String], picked: Option<&str>) -> String {
    match picked {
        Some(picked) => cut("diff", &picked.lines().collect::<Vec<_>>()),
        None => quote(path, code),
    }
}

/// Code as quoted: fenced, in the file's language, long quotes cut in the
/// middle. Nothing for no code.
fn quote(path: &str, code: &[String]) -> String {
    let lines: Vec<&str> = code.iter().map(String::as_str).collect();
    cut(crate::language::of(path), &lines)
}

/// `lines` fenced as `language`, long ones cut in the middle. Nothing for
/// no lines.
fn cut(language: &str, lines: &[&str]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut text = if lines.len() > QUOTE {
        let keep = (QUOTE - 4) / 2;
        let cut = format!("… {} lines …", lines.len() - 2 * keep);
        let mut kept = lines[..keep].to_vec();
        kept.push(&cut);
        kept.extend_from_slice(&lines[lines.len() - keep..]);
        fenced(language, &kept)
    } else {
        fenced(language, lines)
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
    use crate::review::store::{BaseChoice, ResolvedBase, ReviewId, View};

    /// The revert message is prose the agent reads, not a table: a line
    /// continued into the middle of a sentence, indentation and all, is the
    /// mistake to not make.
    #[test]
    fn the_revert_message_is_written_in_single_spaces() {
        use crate::review::revert::{Effect, Was, What};

        let effect = Effect {
            what: What::Change {
                path: "lib.rs".into(),
                change: 0,
            },
            was: Was::Absent,
            now: Was::Absent,
            lines: Some((2, 2)),
        };
        for undone in [false, true] {
            let said = render_revert(&effect, undone, "A Reviewer");
            assert!(!said.contains("  "), "double space in:\n{said}");
            assert!(!said.contains(" \n"), "space before a break in:\n{said}");
            assert!(said.contains("lib.rs"), "named by path in:\n{said}");
        }
    }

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

    fn said(thread: u32, target: Target, code: &[&str], body: &str) -> Said {
        Said {
            thread: ThreadId(thread),
            target,
            code: code.iter().map(|line| line.to_string()).collect(),
            picked: None,
            earlier: 0,
            bodies: vec![(body.into(), None)],
        }
    }

    fn on(path: &str, state: u32, start: u32, end: u32) -> Target {
        Target::Lines {
            state: StateId(state),
            side: Side::New,
            path: path.into(),
            start,
            end,
            removed: None,
        }
    }

    fn review(id: u32, from: u32, to: u32) -> SentReview {
        SentReview {
            id: ReviewId(id),
            sent: 0,
            from: StateId(from),
            to: StateId(to),
            base_label: "origin/main".into(),
            reviewer: "Till (@till)".into(),
            verdict: None,
            summary: String::new(),
            sending: Vec::new(),
        }
    }

    #[test]
    fn a_review_names_who_sent_it_what_it_compares_and_what_its_line_numbers_are() {
        let sent = review(1, 1, 2);
        let text = render(
            &[],
            &sent,
            &[said(1, Target::Overall, &[], "Fine.")],
            &[Anchor::Overall],
            &state(2, true),
        );
        assert!(
            text.starts_with(
                "# Review 1\n\n\
                 From Till (@till). Compares state 1 (the base, origin/main) with state 2.\n\
                 Line numbers are state 2: taken 2025-12-05 14:02 UTC, HEAD a1b2c3d \"parse headers\", \
                 with uncommitted changes.\n"
            ),
            "{text}"
        );
        assert!(text.contains("reply_to_thread(thread, text)"), "{text}");
        assert!(text.ends_with("## Overall\n\nThread 1: Fine.\n"), "{text}");
        let first = review(1, 1, 4);
        let second = review(2, 4, 7);
        let text = render(&[first], &second, &[], &[], &state(7, false));
        assert!(
            text.contains("Compares state 4 (review 1) with state 7."),
            "{text}"
        );
        assert!(
            !text.contains("reply_to_thread"),
            "no threads, nothing to answer: {text}"
        );
    }

    #[test]
    fn threads_come_overall_first_then_by_file_and_line() {
        let said = vec![
            said(1, on("src/b.rs", 2, 30, 30), &["late"], "third"),
            said(2, Target::Overall, &[], "first"),
            said(3, on("src/b.rs", 2, 3, 4), &["x", "y"], "second"),
            said(
                4,
                Target::File {
                    path: "src/b.rs".into(),
                },
                &[],
                "whole",
            ),
            said(5, on("src/a.rs", 1, 9, 9), &["gone"], "removed"),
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
        let text = render(&[], &review(1, 1, 2), &said, &anchors, &state(2, false));
        let body = &text[text.find("## Overall").unwrap()..];
        assert_eq!(
            body,
            "## Overall\n\nThread 2: first\n\
             \n## src/a.rs\n\n### Thread 5 · Line 9 of state 1\n\n```rust\ngone\n```\n\nremoved\n\
             \n## src/b.rs\n\n### Thread 4 · the whole file\n\nwhole\n\
             \n### Thread 3 · Lines 3–4\n\n```rust\nx\ny\n```\n\nsecond\n\
             \n### Thread 1 · Line 30\n\n```rust\nlate\n```\n\nthird\n"
        );
    }

    #[test]
    fn an_outdated_thread_says_why_what_it_was_on_and_what_changed() {
        let change = "diff --git a/src/p.rs b/src/p.rs\n--- a/src/p.rs\n+++ b/src/p.rs\n@@ -12 +12 @@\n-old\n+new";
        let said = vec![
            said(1, on("src/p.rs", 3, 12, 14), &["old"], "Use a Result."),
            said(2, on("src/gone.rs", 3, 1, 1), &["x"], "Why?"),
        ];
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
        let text = render(&[], &review(2, 4, 7), &said, &anchors, &state(7, false));
        assert!(
            text.contains(
                "## src/gone.rs\n\n### Thread 2 · Outdated: line 1, written on state 3\n\n\
                 The file is gone since.\n\n```rust\nx\n```\n\nWhy?\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "## src/p.rs\n\n### Thread 1 · Outdated: lines 12–14, written on state 3\n\n\
                 The lines have changed since.\n\n```rust\nold\n```\n\nUse a Result.\n\
                 \nChanged since:\n```diff\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn the_verdict_and_the_overall_message_come_first() {
        let mut sent = review(1, 1, 2);
        sent.verdict = Some(Verdict::RequestChanges);
        sent.summary = "Close, but the parser panics.".into();
        let said = [said(1, Target::Overall, &[], "And a test.")];
        let text = render(&[], &sent, &said, &[Anchor::Overall], &state(2, false));
        assert!(
            text.contains("\n**Changes requested.** Work through"),
            "{text}"
        );
        assert!(
            text.ends_with(
                "## Overall\n\nClose, but the parser panics.\n\nThread 1: And a test.\n"
            ),
            "{text}"
        );
        sent.verdict = Some(Verdict::Comment);
        let text = render(&[], &sent, &said, &[Anchor::Overall], &state(2, false));
        assert!(
            text.contains("\n**Comments only.** Answer in the threads"),
            "{text}"
        );
        sent.verdict = Some(Verdict::Approve);
        let text = render(&[], &sent, &said, &[Anchor::Overall], &state(2, false));
        assert!(text.contains("\n**Approved.** You may commit"), "{text}");
        sent.verdict = None;
        let text = render(&[], &sent, &said, &[Anchor::Overall], &state(2, false));
        assert!(
            !text.contains("**"),
            "an earlier review says neither: {text}"
        );
    }

    #[test]
    fn a_thread_says_how_many_of_its_messages_came_before_the_review() {
        let sent = review(2, 1, 2);
        let mut overall = said(1, Target::Overall, &[], "Still?");
        overall.earlier = 2;
        let mut file = said(
            2,
            Target::File {
                path: "a.rs".into(),
            },
            &[],
            "Gone?",
        );
        file.earlier = 1;
        let anchors = [
            Anchor::Overall,
            Anchor::File {
                path: "a.rs".into(),
            },
        ];
        let text = render(&[], &sent, &[overall, file], &anchors, &state(2, false));
        assert!(
            text.contains(
                "\nThread 1:\n(2 earlier messages in this thread: review_threads.)\n\nStill?\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "### Thread 2 · the whole file\n\n(1 earlier message in this thread: \
                 review_threads.)\n\nGone?\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_suggestion_is_a_diff_of_the_lines_commented_on() {
        let code: Vec<String> = ["fn a() {", "    let x = 1;", "    x", "}"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            suggestion_hunk(10, &code, "fn a() {\n    1\n}\n"),
            "@@ -10,4 +10,3 @@\n fn a() {\n-    let x = 1;\n-    x\n+    1\n }\n"
        );
        let text = render_ask(
            ThreadId(3),
            &on("src/lib.rs", 4, 10, 13),
            &code,
            None,
            "Simpler.",
            Some("fn a() {\n    1\n}"),
            "Till",
        );
        assert!(
            text.contains(
                "Simpler.\n\nSuggested in place of lines 10–13:\n```diff\n@@ -10,4 +10,3 @@\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn lines_picked_with_lines_taken_out_are_quoted_as_the_change_across_them() {
        let old = "fn total() {\n    let t = 0;\n    for i in items {\n        t += i;\n    }\n    t\n}\n";
        let new = "fn total() {\n    let mut t = 0;\n    for i in &items {\n        t += i;\n    }\n    t\n}\n";
        // Picked from the first line taken out to the last new one: two
        // runs taken out, with a line both have between them.
        let picked = excerpt(old, new, (2, 3), (2, 3)).unwrap().unwrap();
        assert_eq!(
            picked,
            "@@ -2,2 +2,2 @@\n-    let t = 0;\n-    for i in items {\n+    let mut t = 0;\n+    for i in &items {\n"
        );
        let old = "a\nb\nkeep\nc\nend\n";
        let new = "a\nB\nkeep\nC\nend\n";
        let picked = excerpt(old, new, (2, 4), (2, 4)).unwrap().unwrap();
        assert_eq!(picked, "@@ -2,3 +2,3 @@\n-b\n+B\n keep\n-c\n+C\n");
        // From a line both have into lines taken out: that line is not new.
        let picked = excerpt(old, new, (2, 2), (1, 1)).unwrap().unwrap();
        assert_eq!(picked, "@@ -1,2 +1,1 @@\n a\n-b\n");

        let target = Target::Lines {
            state: StateId(5),
            side: Side::New,
            path: "src/lib.rs".into(),
            start: 2,
            end: 4,
            removed: Some(Removed {
                state: StateId(4),
                path: "src/lib.rs".into(),
                start: 2,
                end: 4,
            }),
        };
        let code: Vec<String> = ["B", "keep", "C"].map(String::from).to_vec();
        let picked = excerpt(old, new, (2, 4), (2, 4)).unwrap();
        let text = render_ask(
            ThreadId(2),
            &target,
            &code,
            picked.as_deref(),
            "Lower case, as it was.",
            Some("b\nkeep\nc"),
            "Till",
        );
        assert!(
            text.contains(
                "From Till, on src/lib.rs, lines 2–4 of state 5, with lines 2–4 of state 4 \
                 taken out."
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "```diff\n@@ -2,3 +2,3 @@\n-b\n+B\n keep\n-c\n+C\n```\n\n\
                 Lower case, as it was.\n\n\
                 Suggested in place of lines 2–4 of state 5:\n\
                 ```diff\n@@ -2,3 +2,3 @@\n-B\n+b\n keep\n-C\n+c\n```"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_comment_sent_at_once_says_where_it_is_and_how_to_answer() {
        let text = render_ask(
            ThreadId(7),
            &on("src/lib.rs", 4, 40, 41),
            &["let a = 1;".into()],
            None,
            "Why not a constant?",
            None,
            "Till",
        );
        assert_eq!(
            text,
            "# Comment in thread 7\n\n\
             From Till, on src/lib.rs, lines 40–41 of state 4. review_threads shows the whole \
             thread.\n\n\
             ```rust\nlet a = 1;\n```\n\nWhy not a constant?\n\n\
             Reply with reply_to_thread(7, text), always: if this asks for a change, make it and \
             reply with what you did; if you are not sure it does, reply first. The user reads only \
             the thread: do not repeat your reply in your session's output.\n"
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
            &said(1, on("a.rs", 3, 1, 1), &[], "x"),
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
    fn a_review_rendered_again_is_what_was_sent_and_quotes_its_state() {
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
        let thread = review
            .comment(on("lib.rs", 1, 2, 2), "Why caps?", None, 0)
            .unwrap();
        review.asked(thread, "Was it on purpose?", None, 1).unwrap();
        review.agent_reply(thread, "Yes.".into(), 2).unwrap();
        // Sent with the submit: the draft, not what was sent at once.
        let sent = review
            .prepare("Till".into(), Verdict::RequestChanges, String::new(), 3)
            .unwrap();
        let text = compose(&repo, &states, &review, &sent).unwrap();
        // Written on the state compared from, its line still there after.
        assert!(
            text.contains("### Thread 1 · Line 3\n\n```rust\nTWO\n```\n\nWhy caps?\n"),
            "{text}"
        );
        assert!(
            !text.contains("on purpose") && !text.contains("Yes."),
            "{text}"
        );
        review.record(sent).unwrap();
        assert_eq!(
            review.reviews.len(),
            1,
            "one review: written, then submitted"
        );
        let again = compose(&repo, &states, &review, &review.reviews[0]).unwrap();
        assert_eq!(again, text);
    }
}
