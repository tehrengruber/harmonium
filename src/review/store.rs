//! What a review of one agent keeps: the base chosen, what is being
//! compared, the threads of discussion and the reviews sent.
//!
//! Saved in harmonium's data directory, one file per agent; the states it
//! names are the agent's, in its git directory (see [`super::state`]).
//! Everything that follows from these — the diff, where each comment is
//! now — is worked out again, never saved.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _, Result};
use serde::{Deserialize, Serialize};

use super::repo::{self, Base};
use super::state::{self, StateId};

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Review {
    pub base: BaseChoice,
    pub view: View,
    /// The agent's code as last captured.
    pub current: Option<StateId>,
    /// Every thread, oldest first.
    pub threads: Vec<Thread>,
    /// The id the next thread is started as; never used twice.
    pub next_thread: u32,
    /// Oldest first; review `n` is at `n - 1`.
    pub reviews: Vec<SentReview>,
    /// The id the next state is taken as. Ids are never used twice: a sent
    /// review hands the agent paths with them in.
    pub next_state: u32,
    /// The refs the view compares at, each as the state of its commit when
    /// last refreshed.
    pub refs: BTreeMap<String, StateId>,
    /// Files shown in full beside the change, unchanged or not, by path.
    pub added_files: BTreeSet<String>,
    /// Changed files shown whole, their changes in them, by path.
    pub whole_files: BTreeSet<String>,
}

/// The base picked, and what it was found to be.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct BaseChoice {
    pub base: Base,
    /// Whether it is measured from the latest commit the branch shares
    /// with it; unset, as [`Base::common_by_default`] says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub common: Option<bool>,
    /// As of the last refresh; `None` before one, or when `base` could not
    /// be found.
    pub resolved: Option<ResolvedBase>,
}

impl BaseChoice {
    /// Whether the base is measured from the latest commit the branch
    /// shares with it.
    pub fn common(&self) -> bool {
        self.common.unwrap_or_else(|| self.base.common_by_default())
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ResolvedBase {
    pub state: StateId,
    /// The base as people say it: `main`, `HEAD`, a ref as typed.
    pub label: String,
    /// Something the user should know about how it was found.
    pub note: Option<String>,
}

/// What the review compares: the code at one point with the code at
/// another.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct View {
    pub from: Point,
    pub to: Point,
}

/// A point the review can compare at, in order: the base or a ref, each
/// review sent, the current code. (`review` names a point's content in
/// what is saved, whatever kind it is.)
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case", tag = "kind", content = "review")]
pub enum Point {
    Base,
    /// Any commit git can name, as it is: not where the branch forked from
    /// it, as the base is.
    Ref(String),
    /// The code the review was sent on.
    Review(ReviewId),
    /// The code the newest review was sent on, whichever that is: with
    /// every review sent, a comparison from here moves on with it.
    LastReview,
    /// The code as last captured.
    Current,
}

impl Default for View {
    /// Everything the agent did since the base.
    fn default() -> Self {
        Self {
            from: Point::Base,
            to: Point::Current,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(transparent)]
pub struct ReviewId(pub u32);

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(transparent)]
pub struct ThreadId(pub u32);

/// A discussion in one place: lines of a state, a file, or the change as a
/// whole. Its quote is read off the state its target names.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Thread {
    pub id: ThreadId,
    pub target: Target,
    pub messages: Vec<Message>,
    /// Either side may resolve it; only the user reopens it.
    #[serde(default)]
    pub resolved: bool,
    /// How many of the agent's messages the user has seen.
    #[serde(default)]
    pub seen: usize,
    /// When the user deleted it, if they did: kept, to be restored, but
    /// out of the conversation, of what is sent and of what the agent is
    /// shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub by: By,
    pub body: String,
    /// Seconds since the epoch.
    pub written: u64,
    /// The user's, sent at once: part of its review all the same, but left
    /// out of what the review sends, since the agent has it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sent_now: bool,
    /// The user's: code suggested in place of the lines the thread is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
    /// When the user deleted it, if they did; as a deleted thread is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted: Option<u64>,
}

impl Message {
    /// Whether the agent has it.
    pub fn delivered(&self) -> bool {
        self.by != By::Draft || self.sent_now
    }

    /// A draft still to be sent, which can be edited.
    pub fn unsent(&self) -> bool {
        self.by == By::Draft && !self.sent_now && self.deleted.is_none()
    }
}

/// Who wrote a message, and for the user's, which review it is in.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "kind", content = "review")]
pub enum By {
    /// The user's, in the review being written.
    Draft,
    /// The user's, in this review.
    Review(ReviewId),
    Agent,
}

impl Thread {
    /// How many of the agent's messages the user has not seen.
    pub fn unseen(&self) -> usize {
        self.agent_messages().saturating_sub(self.seen)
    }

    /// Where the oldest of the agent's messages the user has not seen is,
    /// of those not deleted.
    pub fn first_unseen(&self) -> Option<usize> {
        self.messages
            .iter()
            .enumerate()
            .filter(|(_, message)| message.by == By::Agent)
            .skip(self.seen)
            .find(|(_, message)| message.deleted.is_none())
            .map(|(index, _)| index)
    }

    fn agent_messages(&self) -> usize {
        self.messages.iter().filter(|m| m.by == By::Agent).count()
    }

    /// Whether `message` of it is part of the review being written. A
    /// resolved thread's drafts are held back: its point is settled, and
    /// they count again once it is reopened. What was sent at once is part
    /// of it all the same.
    pub fn writing(&self, message: &Message) -> bool {
        message.by == By::Draft
            && (message.sent_now || !self.resolved)
            && self.deleted.is_none()
            && message.deleted.is_none()
    }

    /// Whether anything of it is left to show: it is not deleted, and
    /// not every message in it is.
    pub fn shown(&self) -> bool {
        self.deleted.is_none() && self.messages.iter().any(|m| m.deleted.is_none())
    }

    /// Whether anything of it was deleted: the thread, or a message in it.
    pub fn has_deleted(&self) -> bool {
        self.deleted.is_some() || self.messages.iter().any(|m| m.deleted.is_some())
    }

    /// Whether the agent knows the thread: it was asked in it, or sent it
    /// with a review.
    pub fn known_to_agent(&self) -> bool {
        self.messages.iter().any(Message::delivered)
    }

    /// Whether the agent owes an answer to a comment sent at once: it is
    /// the last the agent has, and the thread is open.
    pub fn awaits_answer(&self) -> bool {
        !self.resolved
            && self.deleted.is_none()
            && self
                .messages
                .iter()
                .rev()
                .find(|message| message.delivered())
                .is_some_and(|message| message.sent_now)
    }
}

/// What a comment is about.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Target {
    /// Lines `start..=end`, counted from 1, of `path` as `state` has it.
    Lines {
        state: StateId,
        side: Side,
        path: String,
        start: u32,
        end: u32,
        /// Lines taken out among them, picked with them across the unified
        /// diff: the comment is on those too.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        removed: Option<Removed>,
    },
    File {
        path: String,
    },
    /// The change as a whole.
    Overall,
}

impl Target {
    /// The file it is on, if it is on one.
    pub fn path(&self) -> Option<&str> {
        match self {
            Target::Lines { path, .. } | Target::File { path } => Some(path),
            Target::Overall => None,
        }
    }
}

/// Lines `start..=end` of `path` as `state` has it, taken out since.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Removed {
    pub state: StateId,
    pub path: String,
    pub start: u32,
    pub end: u32,
}

/// Which side of the diff a comment on lines was written on: the code
/// before (lines taken out) or after.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Old,
    New,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SentReview {
    pub id: ReviewId,
    /// Seconds since the epoch.
    pub sent: u64,
    /// What was compared when it was sent.
    pub from: StateId,
    pub to: StateId,
    pub base_label: String,
    /// Who sent it, as the agent was told.
    pub reviewer: String,
    /// What the reviewer decided; none for reviews sent before there was
    /// a choice.
    #[serde(default)]
    pub verdict: Option<Verdict>,
    /// The message on the review as a whole.
    #[serde(default)]
    pub summary: String,
    /// The drafts it is sending, by thread, time and text, until it is
    /// recorded: those written while it is on its way stay drafts.
    #[serde(skip)]
    pub sending: Vec<(ThreadId, u64, String)>,
}

/// What a review decides.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The agent may commit.
    Approve,
    /// Another round: the agent works on the comments, and is reviewed
    /// again.
    RequestChanges,
    /// Discussion only: answers, no changes to the code.
    Comment,
}

/// Where a question is asked: in a thread, or on a place a new one starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Asking {
    Thread(ThreadId),
    Target(Target),
}

impl Review {
    /// The states the view compares, `from` and `to`, once both are known.
    pub fn compared(&self) -> Option<(StateId, StateId)> {
        Some((
            self.state_at(&self.view.from)?,
            self.state_at(&self.view.to)?,
        ))
    }

    /// The state `point` is, once known.
    pub fn state_at(&self, point: &Point) -> Option<StateId> {
        match point {
            Point::Base => Some(self.base.resolved.as_ref()?.state),
            Point::Ref(name) => self.refs.get(name).copied(),
            Point::Review(id) => Some(self.review(*id)?.to),
            Point::LastReview => Some(self.reviews.last()?.to),
            Point::Current => self.current,
        }
    }

    /// Where `point` comes in the order a comparison runs: one can only be
    /// compared to a later one.
    pub fn order(&self, point: &Point) -> u32 {
        match point {
            Point::Base | Point::Ref(_) => 0,
            Point::Review(id) => id.0,
            Point::LastReview => self.reviews.last().map_or(0, |last| last.id.0),
            Point::Current => u32::MAX,
        }
    }

    /// Whether comments can be written and sent: only on a comparison to
    /// the current code, which is what the agent is working on.
    pub fn commenting(&self) -> bool {
        self.view.to == Point::Current
    }

    /// The refs the view compares at.
    pub fn view_refs(&self) -> Vec<String> {
        [&self.view.from, &self.view.to]
            .into_iter()
            .filter_map(|point| match point {
                Point::Ref(name) => Some(name.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn review(&self, id: ReviewId) -> Option<&SentReview> {
        id.0.checked_sub(1)
            .and_then(|index| self.reviews.get(index as usize))
    }

    /// Every state something here names. The rest can go.
    pub fn kept(&self) -> BTreeSet<StateId> {
        let mut kept = BTreeSet::new();
        kept.extend(self.current);
        kept.extend(self.base.resolved.as_ref().map(|base| base.state));
        if let Some((from, to)) = self.compared() {
            kept.insert(from);
            kept.insert(to);
        }
        for review in &self.reviews {
            kept.insert(review.from);
            kept.insert(review.to);
        }
        for thread in &self.threads {
            if let Target::Lines { state, removed, .. } = &thread.target {
                kept.insert(*state);
                kept.extend(removed.as_ref().map(|removed| removed.state));
            }
        }
        kept
    }

    pub fn thread(&self, id: ThreadId) -> Option<&Thread> {
        self.threads.iter().find(|thread| thread.id == id)
    }

    fn thread_mut(&mut self, id: ThreadId) -> Result<&mut Thread> {
        self.threads
            .iter_mut()
            .find(|thread| thread.id == id)
            .with_context(|| format!("there is no thread {}", id.0))
    }

    /// The open thread on exactly `target`, if there is one.
    pub fn open_thread_at(&self, target: &Target) -> Option<ThreadId> {
        self.threads
            .iter()
            .find(|thread| !thread.resolved && thread.deleted.is_none() && thread.target == *target)
            .map(|thread| thread.id)
    }

    /// Every draft not sent yet: its thread, where in it, and what it says.
    pub fn drafts(&self) -> impl Iterator<Item = (ThreadId, usize, &Message)> {
        self.writing().filter(|(_, _, message)| !message.sent_now)
    }

    /// Every message of the review being written, sent now or not.
    pub fn writing(&self) -> impl Iterator<Item = (ThreadId, usize, &Message)> {
        self.threads.iter().flat_map(|thread| {
            thread
                .messages
                .iter()
                .enumerate()
                .filter(|(_, message)| thread.writing(message))
                .map(move |(index, message)| (thread.id, index, message))
        })
    }

    /// The threads a review submitted now sends drafts in.
    pub fn submitting(&self) -> impl Iterator<Item = &Thread> {
        self.threads.iter().filter(|thread| {
            thread
                .messages
                .iter()
                .any(|m| thread.writing(m) && m.unsent())
        })
    }

    pub fn has_drafts(&self) -> bool {
        self.drafts().next().is_some()
    }

    /// How many of the agent's messages the user has not seen.
    pub fn unseen(&self) -> usize {
        self.threads
            .iter()
            .filter(|thread| thread.deleted.is_none())
            .map(Thread::unseen)
            .sum()
    }

    /// The user writes on what the review shows now: the current code, and
    /// for lines, a state the review knows.
    fn writable(&self, target: &Target, body: &str, suggestion: Option<&str>) -> Result<()> {
        if !self.commenting() {
            bail!("comments are written on a comparison to the current code");
        }
        if let Target::Lines {
            state, start, end, ..
        } = target
        {
            if *start == 0 || start > end {
                bail!("lines {start} to {end} are not a range of lines");
            }
            if !self.kept().contains(state) {
                bail!("state {} is not one this review shows", state.0);
            }
        }
        said(target, body, suggestion)
    }

    fn draft(body: &str, suggestion: Option<String>, now: u64, sent_now: bool) -> Message {
        Message {
            by: By::Draft,
            body: body.trim_end().to_string(),
            written: now,
            sent_now,
            suggestion,
            deleted: None,
        }
    }

    /// The thread to write on `target` in: the open one there, or a new one.
    fn thread_for(&mut self, target: Target) -> ThreadId {
        if let Some(open) = self.open_thread_at(&target) {
            return open;
        }
        self.next_thread = self.next_thread.max(1);
        let id = ThreadId(self.next_thread);
        self.next_thread += 1;
        self.threads.push(Thread {
            id,
            target,
            messages: Vec::new(),
            resolved: false,
            seen: 0,
            deleted: None,
        });
        id
    }

    /// Add a draft on `target`: to the open thread there, or a new one.
    pub fn comment(
        &mut self,
        target: Target,
        body: &str,
        suggestion: Option<String>,
        now: u64,
    ) -> Result<ThreadId> {
        self.writable(&target, body, suggestion.as_deref())?;
        let id = self.thread_for(target);
        self.thread_mut(id)?
            .messages
            .push(Self::draft(body, suggestion, now, false));
        Ok(id)
    }

    /// Add a draft to thread `id`.
    pub fn reply(
        &mut self,
        id: ThreadId,
        body: &str,
        suggestion: Option<String>,
        now: u64,
    ) -> Result<()> {
        let target = self.thread(id).context("no such thread")?.target.clone();
        self.writable(&target, body, suggestion.as_deref())?;
        self.thread_mut(id)?
            .messages
            .push(Self::draft(body, suggestion, now, false));
        Ok(())
    }

    /// The thread a question on `at` goes in, started if it is new. The
    /// question itself is added once delivered ([`Self::asked`]); one that
    /// is not leaves a new thread empty, which [`Self::drop_empty`] removes.
    pub fn ask_in(&mut self, at: Asking, body: &str, suggestion: Option<&str>) -> Result<ThreadId> {
        match at {
            Asking::Thread(id) => {
                let target = self.thread(id).context("no such thread")?.target.clone();
                self.writable(&target, body, suggestion)?;
                Ok(id)
            }
            Asking::Target(target) => {
                self.writable(&target, body, suggestion)?;
                Ok(self.thread_for(target))
            }
        }
    }

    /// The comment `body` reached the agent in thread `id`. It is part of
    /// the review being written, which will not send it again.
    pub fn asked(
        &mut self,
        id: ThreadId,
        body: &str,
        suggestion: Option<String>,
        now: u64,
    ) -> Result<()> {
        self.thread_mut(id)?
            .messages
            .push(Self::draft(body, suggestion, now, true));
        Ok(())
    }

    /// The draft in thread `id` that says `body` reached the agent as a
    /// comment: it is that comment now, written when it was sent. A draft
    /// changed meanwhile stays a draft.
    pub fn asked_draft(
        &mut self,
        id: ThreadId,
        body: &str,
        suggestion: Option<String>,
        now: u64,
    ) -> Result<()> {
        let sent = Self::draft(body, suggestion, now, true);
        let thread = self.thread_mut(id)?;
        if let Some(draft) = thread.messages.iter().position(|message| {
            message.unsent() && message.body == sent.body && message.suggestion == sent.suggestion
        }) {
            thread.messages.remove(draft);
        }
        thread.messages.push(sent);
        Ok(())
    }

    /// Remove thread `id` if nothing is in it.
    pub fn drop_empty(&mut self, id: ThreadId) {
        self.threads
            .retain(|thread| thread.id != id || !thread.messages.is_empty());
    }

    pub fn edit_draft(
        &mut self,
        id: ThreadId,
        index: usize,
        body: &str,
        suggestion: Option<String>,
    ) -> Result<()> {
        let thread = self.thread_mut(id)?;
        said(&thread.target, body, suggestion.as_deref())?;
        let message = thread
            .messages
            .get_mut(index)
            .filter(|message| message.unsent())
            .context("no such draft")?;
        message.body = body.trim_end().to_string();
        message.suggestion = suggestion;
        Ok(())
    }

    /// Delete thread `id`, as the user may: it is kept, to be restored.
    pub fn delete_thread(&mut self, id: ThreadId, now: u64) -> Result<()> {
        self.thread_mut(id)?.deleted.get_or_insert(now);
        Ok(())
    }

    pub fn restore_thread(&mut self, id: ThreadId) -> Result<()> {
        self.thread_mut(id)?.deleted = None;
        Ok(())
    }

    /// Delete message `index` of thread `id`, whoever wrote it, sent or
    /// not: it is kept, to be restored. A draft deleted is not sent.
    pub fn delete_message(&mut self, id: ThreadId, index: usize, now: u64) -> Result<()> {
        self.message_mut(id, index)?.deleted.get_or_insert(now);
        Ok(())
    }

    pub fn restore_message(&mut self, id: ThreadId, index: usize) -> Result<()> {
        self.message_mut(id, index)?.deleted = None;
        Ok(())
    }

    fn message_mut(&mut self, id: ThreadId, index: usize) -> Result<&mut Message> {
        self.thread_mut(id)?
            .messages
            .get_mut(index)
            .context("no such message")
    }

    /// Resolve thread `id`, as either side may. A new message leaves it so.
    pub fn resolve(&mut self, id: ThreadId) -> Result<()> {
        self.thread_mut(id)?.resolved = true;
        Ok(())
    }

    /// Reopen thread `id`: the user's to do, by hand.
    pub fn reopen(&mut self, id: ThreadId) -> Result<()> {
        self.thread_mut(id)?.resolved = false;
        Ok(())
    }

    /// The user has seen thread `id`'s messages.
    pub fn mark_seen(&mut self, id: ThreadId) -> Result<()> {
        let thread = self.thread_mut(id)?;
        thread.seen = thread.agent_messages();
        Ok(())
    }

    /// A thread the agent may write in: one it was told of.
    fn agents(&mut self, id: ThreadId) -> Result<&mut Thread> {
        let thread = self.thread_mut(id)?;
        if !thread.known_to_agent() {
            bail!("there is no thread {} in your reviews", id.0);
        }
        if thread.deleted.is_some() {
            bail!("the user deleted thread {}", id.0);
        }
        Ok(thread)
    }

    /// The agent's answer in thread `id`.
    pub fn agent_reply(&mut self, id: ThreadId, body: String, now: u64) -> Result<()> {
        if body.trim().is_empty() {
            bail!("an empty reply");
        }
        self.agents(id)?.messages.push(Message {
            by: By::Agent,
            body,
            written: now,
            sent_now: false,
            suggestion: None,
            deleted: None,
        });
        Ok(())
    }

    /// The agent resolves thread `id`.
    pub fn agent_resolve(&mut self, id: ThreadId) -> Result<()> {
        self.agents(id)?.resolved = true;
        Ok(())
    }

    /// The drafts as the next review, of what is compared now. Nothing
    /// changes until it is [recorded](Self::record), once delivered.
    pub fn prepare(
        &self,
        reviewer: String,
        verdict: Verdict,
        summary: String,
        now: u64,
    ) -> Result<SentReview> {
        // An approval needs nothing more said; anything else does.
        if verdict != Verdict::Approve
            && self.writing().next().is_none()
            && summary.trim().is_empty()
        {
            bail!("nothing to send: say what this review is about");
        }
        if !self.commenting() {
            bail!("reviews are sent on a comparison to the current code");
        }
        let (from, to) = self.compared().context("nothing is being compared")?;
        Ok(SentReview {
            id: ReviewId(self.reviews.len() as u32 + 1),
            sent: now,
            from,
            to,
            base_label: self
                .base
                .resolved
                .as_ref()
                .map(|base| base.label.clone())
                .unwrap_or_default(),
            reviewer,
            verdict: Some(verdict),
            summary: summary.trim().to_string(),
            sending: self
                .writing()
                .map(|(thread, _, message)| (thread, message.written, message.body.clone()))
                .collect(),
        })
    }

    /// `sent` was delivered: the review being written is done, and the
    /// drafts it sent are its messages. Drafts written while it was on its
    /// way stay, and open the next.
    pub fn record(&mut self, mut sent: SentReview) -> Result<ReviewId> {
        let next = ReviewId(self.reviews.len() as u32 + 1);
        if sent.id != next {
            bail!("review {} was sent as review {}", next.0, sent.id.0);
        }
        for (id, written, body) in std::mem::take(&mut sent.sending) {
            let Ok(thread) = self.thread_mut(id) else {
                continue;
            };
            if let Some(message) = thread.messages.iter_mut().find(|message| {
                message.by == By::Draft && message.written == written && message.body == body
            }) {
                message.by = By::Review(next);
            }
        }
        self.reviews.push(sent);
        Ok(next)
    }

    /// Every message review `id` sent, by thread.
    pub fn sent_in(&self, id: ReviewId) -> impl Iterator<Item = (&Thread, Vec<&Message>)> {
        self.threads.iter().filter_map(move |thread| {
            let messages: Vec<&Message> = thread
                .messages
                .iter()
                .filter(|message| message.by == By::Review(id))
                .collect();
            (!messages.is_empty()).then_some((thread, messages))
        })
    }

    /// Show the file at `path` in full beside the change, or no longer.
    pub fn add_file(&mut self, path: String) {
        self.added_files.insert(path);
    }

    pub fn hide_file(&mut self, path: &str) {
        self.added_files.remove(path);
    }

    /// Show the changed file at `path` whole, or its changes only.
    pub fn set_whole(&mut self, path: String, whole: bool) {
        if whole {
            self.whole_files.insert(path);
        } else {
            self.whole_files.remove(&path);
        }
    }

    /// The files shown in full beside the change: those added, and those
    /// an open thread is on.
    pub fn files_in_full(&self) -> BTreeSet<String> {
        let mut files = self.added_files.clone();
        files.extend(
            self.threads
                .iter()
                .filter(|thread| !thread.resolved && thread.shown())
                .filter_map(|thread| match &thread.target {
                    Target::Lines { path, .. } | Target::File { path } => Some(path.clone()),
                    Target::Overall => None,
                }),
        );
        files
    }

    /// Pick another base. What the old one was found to be no longer says
    /// anything; the next refresh finds the new one.
    /// Pick `base`, from the latest commit the branch shares with it when
    /// `common`.
    pub fn set_base(&mut self, base: Base, common: bool) {
        if self.base.base != base || self.base.common() != common {
            self.base = BaseChoice {
                base,
                common: Some(common),
                resolved: None,
            };
        }
    }

    pub fn set_view(&mut self, view: View) -> Result<()> {
        for point in [&view.from, &view.to] {
            match point {
                Point::Review(id) if self.review(*id).is_none() => {
                    bail!("there is no review {}", id.0)
                }
                Point::Ref(name) if name.trim().is_empty() => bail!("an empty ref"),
                _ => {}
            }
        }
        // Later than what it is compared from; the base and refs, which
        // have no order among each other, only differ.
        if view.from == Point::LastReview && self.reviews.is_empty() {
            bail!("no review has been sent yet");
        }
        let (from, to) = (self.order(&view.from), self.order(&view.to));
        if !(to > from || (to == 0 && from == 0 && view.from != view.to)) {
            bail!("the code compared to does not come after the code compared from");
        }
        self.view = view;
        Ok(())
    }

    /// Take in a refresh made from this review as it was. The base found
    /// is dropped when another one has been picked since.
    pub fn apply(&mut self, refreshed: Refreshed) {
        self.next_state = self.next_state.max(refreshed.next_state);
        self.current = Some(refreshed.current);
        if self.base.base == refreshed.base && self.base.common() == refreshed.common {
            self.base.resolved = refreshed.resolved;
        }
        // Only the refs the view still compares at; those picked since are
        // found by the next refresh.
        let wanted = self.view_refs();
        let mut refs = std::mem::take(&mut self.refs);
        refs.extend(refreshed.refs);
        self.refs = refs
            .into_iter()
            .filter(|(name, _)| wanted.contains(name))
            .collect();
    }
}

/// Whether `body` and `suggestion` say something that can be said on
/// `target`: text or code, and code only in place of lines of the code as
/// it is now.
fn said(target: &Target, body: &str, suggestion: Option<&str>) -> Result<()> {
    if suggestion.is_some() {
        if !matches!(
            target,
            Target::Lines {
                side: Side::New,
                ..
            }
        ) {
            bail!("code is suggested in place of lines of the code as it is now");
        }
    } else if body.trim().is_empty() {
        bail!("an empty comment");
    }
    Ok(())
}

/// What a refresh found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refreshed {
    /// The base that was looked for, and how it was measured.
    pub base: Base,
    pub common: bool,
    pub resolved: Option<ResolvedBase>,
    /// Why there is none, when there is none.
    pub base_error: Option<String>,
    /// The refs the view compares at, as found.
    pub refs: BTreeMap<String, StateId>,
    /// Those that could not be.
    pub ref_errors: Vec<String>,
    pub current: StateId,
    pub next_state: u32,
}

/// Bring `review` up to date with the agent's code in `workdir`: drop the
/// states it no longer names, find the base, capture the code. Blocking,
/// and for one agent never two at a time, [`capture`] included: the states
/// one takes are not in the review the other started from.
/// `pull_request` is what [`repo::pull_request_base`] found.
pub fn refresh(
    review: &Review,
    workdir: &Path,
    agent: &str,
    default_branch: &str,
    pull_request: &Result<String>,
    fetch: bool,
) -> Result<Refreshed> {
    update(
        review,
        workdir,
        agent,
        Some((default_branch, pull_request, fetch)),
    )
}

/// [`refresh`] the code only, the base left as it was: nothing fetched.
pub fn capture(review: &Review, workdir: &Path, agent: &str) -> Result<Refreshed> {
    update(review, workdir, agent, None)
}

fn update(
    review: &Review,
    workdir: &Path,
    agent: &str,
    base: Option<(&str, &Result<String>, bool)>,
) -> Result<Refreshed> {
    let repo = repo::open(workdir)?;
    state::collect(&repo, agent, &review.kept())?;
    let states = state::states_dir(&repo, agent);
    let mut next_state = review.next_state.max(1);
    let mut take = || {
        let id = StateId(next_state);
        next_state += 1;
        id
    };

    let found = match base {
        Some((default_branch, pull_request, fetch)) => Some(repo::resolve_base(
            workdir,
            &review.base.base,
            review.base.common(),
            default_branch,
            pull_request,
            fetch,
        )),
        None => None,
    };
    let (resolved, base_error) = match found {
        None => (review.base.resolved.clone(), None),
        Some(Ok(found)) => {
            let unchanged = match &review.base.resolved {
                Some(old) => state::load(&states, old.state)?
                    .filter(|old| old.commit.as_ref().map(|c| &c.id) == Some(&found.commit))
                    .map(|old| old.id),
                None => None,
            };
            let state = match unchanged {
                Some(id) => id,
                None => state::base(&repo, agent, take(), &found.commit)?.id,
            };
            let resolved = ResolvedBase {
                state,
                label: found.label,
                note: found.note,
            };
            (Some(resolved), None)
        }
        Some(Err(error)) => (None, Some(format!("{error:#}"))),
    };

    let mut refs = BTreeMap::new();
    let mut ref_errors = Vec::new();
    for name in review.view_refs() {
        let commit = match repo::commit_of(&repo, &name) {
            Ok(commit) => commit.to_string(),
            Err(error) => {
                ref_errors.push(format!("`{name}` is not a commit here: {error:#}"));
                continue;
            }
        };
        let unchanged = match review.refs.get(&name) {
            Some(id) => state::load(&states, *id)?
                .filter(|old| old.commit.as_ref().map(|c| &c.id) == Some(&commit))
                .map(|old| old.id),
            None => None,
        };
        let state = match unchanged {
            Some(id) => id,
            None => state::base(&repo, agent, take(), &commit)?.id,
        };
        refs.insert(name, state);
    }

    let previous = match review.current {
        Some(id) => state::load(&states, id)?,
        None => None,
    };
    let current = state::capture(&repo, agent, take(), previous.as_ref())?.id;
    Ok(Refreshed {
        base: review.base.base.clone(),
        common: review.base.common(),
        resolved,
        base_error,
        refs,
        ref_errors,
        current,
        next_state,
    })
}

/// Where reviews are saved.
pub fn dir() -> PathBuf {
    crate::state::data_dir().join("review")
}

fn file(dir: &Path, agent: &str) -> PathBuf {
    dir.join(format!("{agent}.json"))
}

/// The review of `agent` saved in `dir`, `None` when there is none. One
/// that cannot be read is an error, not a missing review: saving a new one
/// over it would lose the comments in it.
pub fn load(dir: &Path, agent: &str) -> Result<Option<Review>> {
    let file = file(dir, agent);
    match std::fs::read(&file) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .with_context(|| format!("reading the review in {}", file.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", file.display())),
    }
}

pub fn save(dir: &Path, agent: &str, review: &Review) -> Result<()> {
    crate::fsutil::write_atomic(
        &file(dir, agent),
        serde_json::to_string_pretty(review)?.as_bytes(),
        None,
    )
}

/// Remove everything kept for reviewing `agent`: the saved review, and the
/// states and pins in each of the repositories at `places` that is still
/// there — its worktree, whose git directory has the states, and the
/// project's checkout, whose has the pins when the worktree is gone.
pub fn forget(dir: &Path, agent: &str, places: &[&Path]) -> Result<()> {
    match std::fs::remove_file(file(dir, agent)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    for place in places {
        if let Ok(repo) = repo::open(place) {
            state::forget(&repo, agent)?;
        }
    }
    Ok(())
}

/// What `id` is, as stored for `agent` in the repository at `workdir`.
#[cfg(test)]
pub fn load_state(workdir: &Path, agent: &str, id: StateId) -> Result<state::State> {
    let repo = repo::open(workdir)?;
    state::load(&state::states_dir(&repo, agent), id)?
        .with_context(|| format!("state {} is gone", id.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::repo::tests::{commit_all, no_pull_request, run, write, Dir, Repos};

    /// What the agent did since review `id` was sent.
    fn since(id: ReviewId) -> View {
        View {
            from: Point::Review(id),
            to: Point::Current,
        }
    }

    const AGENT: &str = "agent-1";

    fn lines(state: u32) -> Target {
        Target::Lines {
            state: StateId(state),
            side: Side::New,
            path: "lib.rs".into(),
            start: 2,
            end: 3,
            removed: None,
        }
    }

    /// A review that has compared state 1 (the base) with state 2.
    fn compared() -> Review {
        Review {
            base: BaseChoice {
                base: Base::Head,
                common: None,
                resolved: Some(ResolvedBase {
                    state: StateId(1),
                    label: "HEAD".into(),
                    note: None,
                }),
            },
            current: Some(StateId(2)),
            next_state: 3,
            ..Review::default()
        }
    }

    fn draft(review: &mut Review, body: &str) {
        review.comment(lines(2), body, None, 10).unwrap();
    }

    fn send(review: &mut Review, now: u64) -> Result<ReviewId> {
        let sent = review.prepare("Tester".into(), Verdict::RequestChanges, String::new(), now)?;
        review.record(sent)
    }

    fn refreshed(review: &mut Review, repos: &Repos) -> Refreshed {
        let refreshed = refresh(
            review,
            &repos.clone,
            AGENT,
            "main",
            &no_pull_request(),
            false,
        )
        .unwrap();
        review.apply(refreshed.clone());
        refreshed
    }

    fn stored(repos: &Repos) -> BTreeSet<u32> {
        let states = state::states_dir(&repo::open(&repos.clone).unwrap(), AGENT);
        std::fs::read_dir(states)
            .map(|entries| {
                entries
                    .map(|e| {
                        e.unwrap()
                            .file_name()
                            .into_string()
                            .unwrap()
                            .parse()
                            .unwrap()
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn a_review_survives_saving_and_loading() {
        let dir = Dir::new();
        let mut review = compared();
        review.base.base = Base::Ref("v1.2".into());
        review.base.common = Some(true);
        draft(&mut review, "first");
        send(&mut review, 20).unwrap();
        draft(&mut review, "second");
        review
            .comment(Target::Overall, "overall", None, 30)
            .unwrap();
        review.set_view(since(ReviewId(1))).unwrap();
        save(&dir.0, AGENT, &review).unwrap();
        assert_eq!(load(&dir.0, AGENT).unwrap(), Some(review));
    }

    #[test]
    fn a_base_saved_before_it_said_how_it_is_measured_is_measured_as_by_default() {
        let old = |kind| {
            serde_json::from_value::<BaseChoice>(serde_json::json!({"base": {"kind": kind}}))
                .unwrap()
        };
        assert!(old("pull_request").common());
        assert!(old("default_branch").common());
        assert!(!old("upstream").common());
        let mut review = Review::default();
        review.set_base(Base::PullRequest, false);
        let saved = serde_json::to_value(&review.base).unwrap();
        let loaded: BaseChoice = serde_json::from_value(saved).unwrap();
        assert!(!loaded.common());
    }

    #[test]
    fn an_agent_never_reviewed_has_no_review() {
        let dir = Dir::new();
        assert_eq!(load(&dir.0, AGENT).unwrap(), None);
    }

    #[test]
    fn a_review_that_cannot_be_read_is_an_error_not_a_new_one() {
        let dir = Dir::new();
        std::fs::write(file(&dir.0, AGENT), "{ not json").unwrap();
        assert!(load(&dir.0, AGENT).is_err());
    }

    #[test]
    fn a_comment_on_lines_needs_lines_on_a_state_the_review_shows() {
        let mut review = compared();
        let body = || "why?".to_string();
        assert!(review.comment(lines(9), &body(), None, 0).is_err());
        let backwards = Target::Lines {
            state: StateId(2),
            side: Side::New,
            path: "lib.rs".into(),
            start: 3,
            end: 2,
            removed: None,
        };
        assert!(review.comment(backwards, &body(), None, 0).is_err());
        let zero = Target::Lines {
            state: StateId(2),
            side: Side::Old,
            path: "lib.rs".into(),
            start: 0,
            end: 0,
            removed: None,
        };
        assert!(review.comment(zero, &body(), None, 0).is_err());
        assert!(review.comment(Target::Overall, "  ", None, 0).is_err());
        assert!(!review.has_drafts());
        review.comment(lines(1), &body(), None, 0).unwrap();
        review
            .comment(Target::File { path: "x".into() }, &body(), None, 0)
            .unwrap();
        assert_eq!(review.drafts().count(), 2);
        assert_eq!(review.threads.len(), 2);
    }

    #[test]
    fn comments_in_one_place_are_one_thread_and_drafts_can_be_edited() {
        let mut review = compared();
        let thread = review.comment(lines(2), "one", None, 0).unwrap();
        assert_eq!(review.comment(lines(2), "two", None, 1).unwrap(), thread);
        review.reply(thread, "three", None, 2).unwrap();
        assert_eq!(review.threads.len(), 1);
        review.edit_draft(thread, 0, "ONE", None).unwrap();
        assert!(review.edit_draft(thread, 0, "", None).is_err());
        assert!(review.edit_draft(thread, 5, "x", None).is_err());
        let bodies: Vec<_> = review.drafts().map(|(_, _, m)| m.body.as_str()).collect();
        assert_eq!(bodies, ["ONE", "two", "three"]);
    }

    #[test]
    fn a_deleted_draft_is_not_sent_until_restored() {
        let mut review = compared();
        let thread = review.comment(lines(2), "one", None, 0).unwrap();
        review.reply(thread, "two", None, 1).unwrap();
        review.delete_message(thread, 1, 5).unwrap();
        assert!(review.delete_message(thread, 7, 5).is_err());
        assert!(
            review.edit_draft(thread, 1, "TWO", None).is_err(),
            "not editable"
        );
        let bodies: Vec<_> = review.drafts().map(|(_, _, m)| m.body.as_str()).collect();
        assert_eq!(bodies, ["one"]);
        review.restore_message(thread, 1).unwrap();
        assert_eq!(review.drafts().count(), 2);
    }

    #[test]
    fn a_deleted_thread_is_kept_out_of_the_review_and_from_the_agent() {
        let mut review = compared();
        let asked = review
            .ask_in(Asking::Target(lines(1)), "why?", None)
            .unwrap();
        review.asked(asked, "why?", None, 1).unwrap();
        review.reply(asked, "and?", None, 2).unwrap();
        review.agent_reply(asked, "because".into(), 3).unwrap();
        review.delete_thread(asked, 4).unwrap();
        assert!(!review.thread(asked).unwrap().shown());
        assert!(!review.has_drafts());
        assert!(!review.thread(asked).unwrap().awaits_answer());
        assert_eq!(review.unseen(), 0);
        assert!(review.files_in_full().is_empty());
        assert!(review.agent_reply(asked, "more".into(), 5).is_err());
        assert!(review.agent_resolve(asked).is_err());
        let again = review.comment(lines(1), "anew", None, 6).unwrap();
        assert_ne!(again, asked, "a new thread in its place");
        review.restore_thread(asked).unwrap();
        assert!(review.thread(asked).unwrap().shown());
        assert_eq!(review.drafts().count(), 2);
        assert_eq!(review.unseen(), 1);
    }

    #[test]
    fn a_thread_with_every_message_deleted_is_not_shown() {
        let mut review = compared();
        let thread = review.comment(lines(2), "one", None, 0).unwrap();
        review.delete_message(thread, 0, 1).unwrap();
        let thread = review.thread(thread).unwrap();
        assert!(!thread.shown() && thread.has_deleted());
    }

    #[test]
    fn a_resolved_place_gets_a_new_thread_and_stays_resolved_until_reopened() {
        let mut review = compared();
        let first = review.comment(lines(2), "one", None, 0).unwrap();
        review.resolve(first).unwrap();
        let second = review.comment(lines(2), "two", None, 1).unwrap();
        assert_ne!(first, second);
        review.reply(first, "more", None, 2).unwrap();
        assert!(
            review.thread(first).unwrap().resolved,
            "a message does not reopen"
        );
        review.reopen(first).unwrap();
        assert!(!review.thread(first).unwrap().resolved);
    }

    #[test]
    fn the_agent_answers_and_resolves_only_threads_it_was_told_of() {
        let mut review = compared();
        let draft_only = review.comment(lines(2), "unsent", None, 0).unwrap();
        assert!(review.agent_reply(draft_only, "x".into(), 1).is_err());
        assert!(review.agent_resolve(draft_only).is_err());
        let asked = review
            .ask_in(Asking::Target(lines(1)), "why?", None)
            .unwrap();
        review.asked(asked, "why?", None, 2).unwrap();
        review.agent_reply(asked, "because".into(), 3).unwrap();
        assert_eq!(review.unseen(), 1);
        review.mark_seen(asked).unwrap();
        assert_eq!(review.unseen(), 0);
        review.agent_resolve(asked).unwrap();
        assert!(review.thread(asked).unwrap().resolved);
        assert!(review.agent_reply(ThreadId(99), "x".into(), 4).is_err());
    }

    #[test]
    fn the_oldest_unseen_is_the_first_agent_message_not_seen_nor_deleted() {
        let mut review = compared();
        let id = review
            .ask_in(Asking::Target(lines(1)), "why?", None)
            .unwrap();
        review.asked(id, "why?", None, 1).unwrap();
        review.agent_reply(id, "seen".into(), 2).unwrap();
        review.mark_seen(id).unwrap();
        assert_eq!(review.thread(id).unwrap().first_unseen(), None);
        review.reply(id, "more?", None, 3).unwrap();
        for (now, text) in [(4, "new"), (5, "newer")] {
            review.agent_reply(id, text.into(), now).unwrap();
        }
        assert_eq!(review.thread(id).unwrap().first_unseen(), Some(3));
        review.delete_message(id, 3, 6).unwrap();
        assert_eq!(review.thread(id).unwrap().first_unseen(), Some(4));
    }

    #[test]
    fn a_comment_sent_now_awaits_an_answer_until_the_agent_answers_or_resolves() {
        let mut review = compared();
        let id = review
            .ask_in(Asking::Target(lines(1)), "why?", None)
            .unwrap();
        let awaits = |review: &Review| review.thread(id).unwrap().awaits_answer();
        assert!(!awaits(&review), "not delivered yet");
        review.asked(id, "why?", None, 1).unwrap();
        assert!(awaits(&review));
        review.reply(id, "a draft after it", None, 2).unwrap();
        assert!(awaits(&review), "the agent does not have the draft");
        review.agent_reply(id, "because".into(), 3).unwrap();
        assert!(!awaits(&review), "answered");
        review.asked_draft(id, "a draft after it", None, 4).unwrap();
        assert!(awaits(&review), "asked again");
        review.agent_resolve(id).unwrap();
        assert!(!awaits(&review), "resolved");
        let commented = review.comment(lines(2), "held", None, 5).unwrap();
        assert!(
            !review.thread(commented).unwrap().awaits_answer(),
            "a draft goes with the review"
        );
    }

    #[test]
    fn a_comment_sent_now_is_part_of_the_review_being_written_but_not_sent_again() {
        let mut review = compared();
        let one = review.ask_in(Asking::Target(lines(1)), "a", None).unwrap();
        review.asked(one, "a", None, 1).unwrap();
        review.comment(lines(2), "held", None, 2).unwrap();
        assert_eq!(
            review.drafts().count(),
            1,
            "only the one not sent can be edited"
        );
        assert_eq!(review.writing().count(), 2);
        assert!(review.edit_draft(one, 0, "changed", None).is_err(), "sent");
        let sent = review
            .prepare("T".into(), Verdict::Comment, String::new(), 3)
            .unwrap();
        assert_eq!(sent.sending.len(), 2);
        assert_eq!(send(&mut review, 4).unwrap(), ReviewId(1));
        let said: Vec<_> = review
            .sent_in(ReviewId(1))
            .flat_map(|(_, messages)| messages)
            .map(|message| (message.body.as_str(), message.sent_now))
            .collect();
        assert_eq!(
            said,
            [("a", true), ("held", false)],
            "both are the review's"
        );
        assert!(review.writing().next().is_none());
    }

    #[test]
    fn a_draft_sent_now_is_the_comment_sent_in_its_place() {
        let mut review = compared();
        let id = review.comment(lines(1), "first", None, 1).unwrap();
        review.reply(id, "second", None, 2).unwrap();
        review.edit_draft(id, 0, "first, edited", None).unwrap();
        assert_eq!(
            review
                .ask_in(Asking::Thread(id), "first, edited", None)
                .unwrap(),
            id
        );
        review.asked_draft(id, "first, edited", None, 3).unwrap();
        let thread = review.thread(id).unwrap();
        let said: Vec<_> = thread
            .messages
            .iter()
            .map(|message| (message.body.as_str(), message.sent_now, message.written))
            .collect();
        assert_eq!(said, [("second", false, 2), ("first, edited", true, 3)]);
        assert_eq!(review.drafts().count(), 1, "the other stays a draft");
    }

    #[test]
    fn comments_sent_now_alone_make_a_review() {
        let mut review = compared();
        let one = review.ask_in(Asking::Target(lines(1)), "a", None).unwrap();
        review.asked(one, "a", None, 1).unwrap();
        assert!(review
            .prepare("T".into(), Verdict::Comment, String::new(), 2)
            .is_ok());
    }

    #[test]
    fn a_resolved_thread_begun_at_once_is_still_in_its_review() {
        let mut review = compared();
        let id = review.ask_in(Asking::Target(lines(1)), "a", None).unwrap();
        review.asked(id, "a", None, 1).unwrap();
        review.resolve(id).unwrap();
        send(&mut review, 2).unwrap();
        let listed: Vec<ThreadId> = review.sent_in(ReviewId(1)).map(|(t, _)| t.id).collect();
        assert_eq!(listed, [id]);
    }

    #[test]
    fn files_added_and_those_open_threads_are_on_are_shown_in_full() {
        let mut review = compared();
        review.add_file("README.md".into());
        let thread = review
            .comment(
                Target::File {
                    path: "lib.rs".into(),
                },
                "why?",
                None,
                0,
            )
            .unwrap();
        assert_eq!(
            review.files_in_full().into_iter().collect::<Vec<_>>(),
            ["README.md", "lib.rs"]
        );
        review.resolve(thread).unwrap();
        review.hide_file("README.md");
        assert!(review.files_in_full().is_empty());
    }

    #[test]
    fn code_is_suggested_only_in_place_of_lines_of_the_code_as_it_is() {
        let mut review = compared();
        let code = || Some("TWO".to_string());
        let thread = review.comment(lines(2), "", code(), 0).unwrap();
        let said = &review.thread(thread).unwrap().messages[0];
        assert_eq!(
            (said.body.as_str(), said.suggestion.clone()),
            ("", code()),
            "code alone says enough"
        );
        let old = Target::Lines {
            state: StateId(1),
            side: Side::Old,
            path: "lib.rs".into(),
            start: 2,
            end: 3,
            removed: None,
        };
        assert!(review.comment(old, "no", code(), 0).is_err());
        assert!(review.comment(Target::Overall, "no", code(), 0).is_err());
        review.edit_draft(thread, 0, "words now", None).unwrap();
        assert_eq!(review.thread(thread).unwrap().messages[0].suggestion, None);
    }

    #[test]
    fn a_resolved_threads_drafts_are_held_back_until_it_is_reopened() {
        let mut review = compared();
        let held = review.comment(lines(1), "obsolete", None, 0).unwrap();
        let said = review
            .ask_in(Asking::Target(lines(2)), "now", None)
            .unwrap();
        review.asked(said, "now", None, 1).unwrap();
        review.resolve(held).unwrap();
        review.resolve(said).unwrap();
        assert!(!review.has_drafts());
        assert_eq!(
            review.submitting().count(),
            0,
            "nothing for the submit page"
        );
        let sent = review
            .prepare("T".into(), Verdict::Comment, String::new(), 2)
            .unwrap();
        assert_eq!(sent.sending.len(), 1, "only what was sent now joins it");
        review.record(sent).unwrap();
        assert_eq!(review.sent_in(ReviewId(1)).count(), 1);
        review.reopen(held).unwrap();
        assert_eq!(review.drafts().count(), 1, "back once reopened");
        let submitting: Vec<ThreadId> = review.submitting().map(|thread| thread.id).collect();
        assert_eq!(submitting, [held]);
    }

    #[test]
    fn a_question_not_delivered_leaves_no_thread_behind() {
        let mut review = compared();
        let id = review
            .ask_in(Asking::Target(lines(1)), "why?", None)
            .unwrap();
        review.drop_empty(id);
        assert!(review.threads.is_empty());
        assert!(review.ask_in(Asking::Target(lines(1)), " ", None).is_err());
    }

    #[test]
    fn sending_makes_the_drafts_a_numbered_review_of_what_was_compared() {
        let mut review = compared();
        assert!(send(&mut review, 1).is_err(), "nothing to send");
        draft(&mut review, "one");
        assert_eq!(send(&mut review, 5).unwrap(), ReviewId(1));
        assert!(!review.has_drafts());
        let sent = review.review(ReviewId(1)).unwrap();
        assert_eq!((sent.from, sent.to, sent.sent), (StateId(1), StateId(2), 5));
        assert_eq!(sent.base_label, "HEAD");
        let said: Vec<_> = review.sent_in(ReviewId(1)).collect();
        assert_eq!(said.len(), 1);
        assert_eq!(said[0].1[0].body, "one");

        review.current = Some(StateId(3));
        review.set_view(since(ReviewId(1))).unwrap();
        draft(&mut review, "two");
        assert_eq!(send(&mut review, 6).unwrap(), ReviewId(2));
        let second = review.review(ReviewId(2)).unwrap();
        assert_eq!((second.from, second.to), (StateId(2), StateId(3)));
        assert!(review.review(ReviewId(0)).is_none());
        assert!(review.review(ReviewId(3)).is_none());
    }

    #[test]
    fn drafts_written_while_a_review_is_on_its_way_stay_drafts() {
        let mut review = compared();
        draft(&mut review, "sent");
        let sent = review
            .prepare("Tester".into(), Verdict::RequestChanges, String::new(), 0)
            .unwrap();
        assert_eq!(
            review.drafts().count(),
            1,
            "nothing changes before delivery"
        );
        review.comment(Target::Overall, "later", None, 11).unwrap();
        review.record(sent).unwrap();
        let bodies: Vec<_> = review.drafts().map(|(_, _, m)| m.body.as_str()).collect();
        assert_eq!(bodies, ["later"]);
        assert_eq!(review.reviews[0].reviewer, "Tester");
        let said: Vec<_> = review.sent_in(ReviewId(1)).collect();
        assert_eq!(said[0].1[0].body, "sent");
    }

    #[test]
    fn a_review_is_recorded_only_as_the_next_one() {
        let mut review = compared();
        draft(&mut review, "one");
        let first = review
            .prepare("Tester".into(), Verdict::RequestChanges, String::new(), 0)
            .unwrap();
        let again = first.clone();
        review.record(first).unwrap();
        assert!(review.record(again).is_err());
        assert_eq!(review.reviews.len(), 1);
    }

    #[test]
    fn capturing_takes_the_code_and_leaves_the_base_alone() {
        let repos = Repos::new();
        let mut review = Review::default();
        review.set_base(Base::Head, false);
        refreshed(&mut review, &repos);
        let base = review.base.resolved.clone();
        write(&repos.clone, "lib.rs", "captured\n");
        commit_all(&repos.clone, "moves HEAD, the base");
        let captured = capture(&review, &repos.clone, AGENT).unwrap();
        assert_eq!(captured.base_error, None);
        review.apply(captured);
        assert_eq!(review.base.resolved, base);
        let current = load_state(&repos.clone, AGENT, review.current.unwrap()).unwrap();
        assert_eq!(
            current.tree,
            run(&repos.clone, &["rev-parse", "HEAD^{tree}"]).trim()
        );
    }

    #[test]
    fn nothing_is_sent_before_there_is_something_to_compare() {
        let mut review = Review::default();
        review.comment(Target::Overall, "hi", None, 0).unwrap();
        assert!(send(&mut review, 0).is_err());
        assert_eq!(review.drafts().count(), 1, "the draft is kept");
    }

    #[test]
    fn the_view_compares_the_base_or_a_review_with_the_current_code_by_default() {
        let mut review = compared();
        assert_eq!(review.compared(), Some((StateId(1), StateId(2))));
        assert!(review.set_view(since(ReviewId(1))).is_err());
        draft(&mut review, "x");
        send(&mut review, 0).unwrap();
        review.current = Some(StateId(3));
        review.set_view(since(ReviewId(1))).unwrap();
        assert_eq!(review.compared(), Some((StateId(2), StateId(3))));
        review.base.resolved = None;
        assert_eq!(review.compared(), Some((StateId(2), StateId(3))));
        review.set_view(View::default()).unwrap();
        assert_eq!(review.compared(), None);
    }

    #[test]
    fn any_two_points_can_be_compared() {
        let mut review = compared();
        draft(&mut review, "x");
        send(&mut review, 0).unwrap();
        review.current = Some(StateId(3));
        draft(&mut review, "y");
        send(&mut review, 0).unwrap();
        review.current = Some(StateId(4));
        let between = |from, to| View { from, to };
        review
            .set_view(between(
                Point::Review(ReviewId(1)),
                Point::Review(ReviewId(2)),
            ))
            .unwrap();
        assert_eq!(review.compared(), Some((StateId(2), StateId(3))));
        review
            .set_view(between(Point::Base, Point::Review(ReviewId(1))))
            .unwrap();
        assert_eq!(review.compared(), Some((StateId(1), StateId(2))));
        assert!(review
            .set_view(between(Point::Base, Point::Review(ReviewId(9))))
            .is_err());
        assert_eq!(
            review.view,
            between(Point::Base, Point::Review(ReviewId(1)))
        );
        let saved: Review = serde_json::from_str(&serde_json::to_string(&review).unwrap()).unwrap();
        assert_eq!(saved.view, review.view);
    }

    #[test]
    fn the_code_compared_to_comes_after_the_code_compared_from() {
        let mut review = compared();
        draft(&mut review, "x");
        send(&mut review, 0).unwrap();
        let between = |from, to| View { from, to };
        for (from, to) in [
            (Point::Current, Point::Base),
            (Point::Review(ReviewId(1)), Point::Base),
            (Point::Base, Point::Base),
            (Point::Current, Point::Current),
        ] {
            assert!(
                review.set_view(between(from.clone(), to.clone())).is_err(),
                "{from:?} → {to:?}"
            );
        }
        for (from, to) in [
            (Point::Ref("v1".into()), Point::Base),
            (Point::Base, Point::Ref("v1".into())),
            (Point::Ref("v1".into()), Point::Review(ReviewId(1))),
        ] {
            review.set_view(between(from, to)).unwrap();
        }
        assert!(review
            .set_view(between(Point::Ref(" ".into()), Point::Current))
            .is_err());
    }

    #[test]
    fn a_comparison_from_the_last_review_moves_on_with_every_review_sent() {
        let mut review = compared();
        let since_last = View {
            from: Point::LastReview,
            to: Point::Current,
        };
        assert!(
            review.set_view(since_last.clone()).is_err(),
            "none sent yet"
        );
        draft(&mut review, "x");
        send(&mut review, 0).unwrap();
        review.set_view(since_last).unwrap();
        review.current = Some(StateId(3));
        assert_eq!(review.compared(), Some((StateId(2), StateId(3))));
        draft(&mut review, "y");
        send(&mut review, 0).unwrap();
        review.current = Some(StateId(4));
        assert_eq!(
            review.compared(),
            Some((StateId(3), StateId(4))),
            "from review 2 now"
        );
        assert!(review
            .set_view(View {
                from: Point::LastReview,
                to: Point::Review(ReviewId(1)),
            })
            .is_err());
    }

    #[test]
    fn comments_are_written_only_comparing_to_the_current_code() {
        let mut review = compared();
        draft(&mut review, "x");
        send(&mut review, 0).unwrap();
        review
            .set_view(View {
                from: Point::Base,
                to: Point::Review(ReviewId(1)),
            })
            .unwrap();
        assert!(!review.commenting());
        assert!(review.comment(Target::Overall, "no", None, 0).is_err());
    }

    #[test]
    fn a_ref_compared_at_is_its_commit_as_it_is() {
        let repos = Repos::new();
        let mut review = Review::default();
        review.set_base(Base::Head, false);
        let first = run(&repos.clone, &["rev-parse", "HEAD"]).trim().to_string();
        write(&repos.clone, "lib.rs", "moved\n");
        commit_all(&repos.clone, "moved");
        review
            .set_view(View {
                from: Point::Ref(first.clone()),
                to: Point::Current,
            })
            .unwrap();
        refreshed(&mut review, &repos);
        let (from, _) = review.compared().expect("both found");
        let state = load_state(&repos.clone, AGENT, from).unwrap();
        assert_eq!(
            state.commit.unwrap().id,
            first,
            "the commit, not a merge base"
        );

        review
            .set_view(View {
                from: Point::Ref("no-such-ref".into()),
                to: Point::Current,
            })
            .unwrap();
        let found = refreshed(&mut review, &repos);
        assert_eq!(found.ref_errors.len(), 1);
        assert!(review.compared().is_none());
        assert!(review.refs.is_empty(), "only the refs the view compares at");
    }

    #[test]
    fn an_approval_needs_nothing_more_said_and_anything_else_does() {
        let mut review = compared();
        for verdict in [Verdict::RequestChanges, Verdict::Comment] {
            assert!(review.prepare("T".into(), verdict, "  ".into(), 0).is_err());
        }
        let approved = review
            .prepare("T".into(), Verdict::Approve, String::new(), 0)
            .unwrap();
        assert_eq!(approved.verdict, Some(Verdict::Approve));
        assert!(approved.sending.is_empty());
        let asked = review
            .prepare("T".into(), Verdict::Comment, " Split parse(). ".into(), 0)
            .unwrap();
        assert_eq!(asked.summary, "Split parse().");
        review.record(asked).unwrap();
        let saved: Review = serde_json::from_str(&serde_json::to_string(&review).unwrap()).unwrap();
        assert_eq!(saved.reviews[0].verdict, Some(Verdict::Comment));
    }

    #[test]
    fn picking_another_base_forgets_what_the_old_one_was() {
        let mut review = compared();
        review.set_base(Base::Head, false);
        assert!(review.base.resolved.is_some(), "the same base");
        review.set_base(Base::DefaultBranch, true);
        assert_eq!(review.base.base, Base::DefaultBranch);
        assert!(review.base.resolved.is_none());
    }

    #[test]
    fn every_state_named_anywhere_is_kept() {
        let mut review = compared();
        review.comment(lines(1), "a", None, 0).unwrap();
        send(&mut review, 0).unwrap();
        review.current = Some(StateId(5));
        review.set_view(since(ReviewId(1))).unwrap();
        review.base.resolved.as_mut().unwrap().state = StateId(4);
        review.threads.push(Thread {
            id: ThreadId(9),
            target: lines(7),
            messages: Vec::new(),
            resolved: true,
            seen: 0,
            deleted: None,
        });
        let kept: Vec<_> = review.kept().into_iter().map(|id| id.0).collect();
        // 1: the review's from and its thread's; 2: its to; 4: the base;
        // 5: current; 7: another thread's.
        assert_eq!(kept, [1, 2, 4, 5, 7]);
    }

    #[test]
    fn a_refresh_for_a_base_picked_before_another_leaves_the_new_one_alone() {
        let mut review = compared();
        let refreshed = Refreshed {
            base: Base::Head,
            common: false,
            resolved: Some(ResolvedBase {
                state: StateId(7),
                label: "HEAD".into(),
                note: None,
            }),
            base_error: None,
            refs: BTreeMap::new(),
            ref_errors: Vec::new(),
            current: StateId(8),
            next_state: 9,
        };
        review.set_base(Base::DefaultBranch, true);
        review.next_state = 12;
        review.apply(refreshed);
        assert_eq!(review.current, Some(StateId(8)));
        assert!(review.base.resolved.is_none());
        assert_eq!(review.next_state, 12, "never goes back");
    }

    #[test]
    fn a_refresh_captures_the_base_and_the_code_and_reuses_what_did_not_change() {
        let repos = Repos::new();
        let mut review = Review::default();
        review.set_base(Base::DefaultBranch, true);
        write(&repos.clone, "lib.rs", "one\nTWO\nthree\n");

        let first = refreshed(&mut review, &repos);
        let base = review.base.resolved.clone().unwrap();
        assert_eq!(base.label, "main");
        assert_eq!(first.base_error, None);
        assert_eq!((base.state, review.current), (StateId(1), Some(StateId(2))));
        let current = load_state(&repos.clone, AGENT, StateId(2)).unwrap();
        assert_eq!(current.files, ["lib.rs"]);

        // Nothing changed: no new states, though ids were spent.
        refreshed(&mut review, &repos);
        assert_eq!(review.base.resolved.as_ref().unwrap().state, StateId(1));
        assert_eq!(review.current, Some(StateId(2)));
        assert_eq!(stored(&repos), BTreeSet::from([1, 2]));

        write(&repos.clone, "lib.rs", "one\nTWO\nTHREE\n");
        refreshed(&mut review, &repos);
        let now = review.current.unwrap();
        assert!(now.0 > 2);
        assert_eq!(review.base.resolved.as_ref().unwrap().state, StateId(1));
        // The next refresh drops state 2: nothing names it any more.
        refreshed(&mut review, &repos);
        assert_eq!(stored(&repos), BTreeSet::from([1, now.0]));
    }

    #[test]
    fn a_state_a_comment_was_written_on_outlives_refreshes() {
        let repos = Repos::new();
        let mut review = Review::default();
        review.set_base(Base::Head, false);
        write(&repos.clone, "lib.rs", "one\nTWO\nthree\n");
        refreshed(&mut review, &repos);
        let commented = review.current.unwrap();
        review
            .comment(lines(commented.0), "why caps", None, 0)
            .unwrap();

        for text in ["a\n", "b\n", "c\n"] {
            write(&repos.clone, "lib.rs", text);
            refreshed(&mut review, &repos);
        }
        // The code before the last goes at the refresh after: a refresh
        // only drops what the review no longer named when it began.
        refreshed(&mut review, &repos);
        assert!(stored(&repos).contains(&commented.0));
        assert_eq!(stored(&repos).len(), 3, "base, commented and current");
        let state = load_state(&repos.clone, AGENT, commented).unwrap();
        let copy = state
            .dir(&state::states_dir(
                &repo::open(&repos.clone).unwrap(),
                AGENT,
            ))
            .join("files/lib.rs");
        assert_eq!(std::fs::read_to_string(copy).unwrap(), "one\nTWO\nthree\n");
    }

    #[test]
    fn a_base_that_moves_is_captured_again() {
        let repos = Repos::new();
        let mut review = Review::default();
        review.set_base(Base::Head, false);
        refreshed(&mut review, &repos);
        let before = review.base.resolved.clone().unwrap().state;
        write(&repos.clone, "lib.rs", "committed\n");
        commit_all(&repos.clone, "work");
        refreshed(&mut review, &repos);
        let after = review.base.resolved.clone().unwrap().state;
        assert_ne!(before, after);
        let state = load_state(&repos.clone, AGENT, after).unwrap();
        assert_eq!(
            state.tree,
            run(&repos.clone, &["rev-parse", "HEAD^{tree}"]).trim()
        );
    }

    #[test]
    fn a_base_that_cannot_be_found_is_reported_and_the_code_still_captured() {
        let repos = Repos::new();
        let mut review = Review::default();
        review.set_base(Base::Ref("no-such-ref".into()), false);
        let refreshed = refreshed(&mut review, &repos);
        assert!(refreshed.base_error.unwrap().contains("no-such-ref"));
        assert!(review.base.resolved.is_none());
        assert!(review.current.is_some());
    }

    #[test]
    fn forgetting_an_agent_removes_its_review_states_and_pins() {
        let repos = Repos::new();
        let dir = Dir::new();
        let mut review = Review::default();
        review.set_base(Base::Head, false);
        refreshed(&mut review, &repos);
        save(&dir.0, AGENT, &review).unwrap();

        forget(&dir.0, AGENT, &[&repos.clone]).unwrap();
        assert!(!file(&dir.0, AGENT).exists());
        assert!(stored(&repos).is_empty());
        let pins = run(&repos.clone, &["for-each-ref", state::REFS]);
        assert!(pins.trim().is_empty());
        // Again, and with the worktree gone: nothing left to do.
        forget(&dir.0, AGENT, &[&dir.0.join("gone")]).unwrap();
    }
}
