//! One agent's review as harmonium runs it: read on first use, kept up to
//! date off the UI thread one job at a time, saved after every change, and
//! sent.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context as _, Result};
use gpui::{AppContext as _, Context, Entity};
use serde_json::Value;

use super::anchor::{anchor, Anchor, Outdated};
use super::diff::{self, Diff};
use super::message;
use super::repo::{self, Base};
use super::revert::{self, Effect, What};
use super::state::{self, State, StateId};
use super::store::{self, Asking, Point, Review, Target, ThreadId, Verdict, View};
use super::tools::{self, Request, FROM};
use crate::extension::{Activity, AgentInfo, Host};
use crate::mcp::protocol::ChannelMessage;
use crate::mcp::{Mcp, Reply};
use crate::state::AgentId;

/// What every agent's review shares.
pub struct Shared {
    pub host: Host,
    pub mcp: Mcp,
    /// Where reviews are saved.
    pub dir: PathBuf,
    /// Who reviews, by project: the repository's git `user.name` and the
    /// GitHub login for its host, found on a project's first send.
    pub reviewers: RefCell<HashMap<PathBuf, String>>,
}

/// What the review compares now, worked out for the tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub from: StateId,
    pub to: StateId,
    pub diff: Diff,
    /// Where each thread is in the comparison.
    pub anchors: Vec<(ThreadId, Anchor)>,
    /// The lines each thread on lines is about, as its state has them.
    pub quotes: HashMap<ThreadId, Vec<String>>,
    /// For each thread on new lines picked with lines taken out, the change
    /// across them: see [`message::picked_change`].
    pub picked: HashMap<ThreadId, String>,
    /// When the code compared to was captured.
    pub taken: u64,
    /// Every file the code compared to has, by path, sorted: shared, as
    /// it can be long and what is shown is copied.
    pub paths: std::sync::Arc<[String]>,
    /// The files shown in full that the change does not have, with their
    /// text there.
    pub in_full: Vec<(String, String)>,
}

pub struct AgentReview {
    pub agent: AgentId,
    shared: Rc<Shared>,
    /// `None` until read, or when there is none and none was started.
    pub review: Option<Review>,
    /// Shown in a tab: started when there was none, and refreshed when the
    /// agent's turn ends.
    pub active: bool,
    pub loading: bool,
    /// The saved review has been looked for, whether or not there was one.
    looked: bool,
    /// The saved review could not be read; nothing is saved over it.
    pub unreadable: Option<String>,
    pub shown: Option<Shown>,
    /// Bumped with every change to what is shown, so the tab knows when to
    /// take it in again.
    pub shown_version: u64,
    pub base_error: Option<String>,
    /// The last job or send that failed.
    pub error: Option<String>,
    /// The last thing that went right and is worth saying.
    pub notice: Option<String>,
    pub sending: bool,
    /// The project's default branch, as of the last refresh.
    pub default_branch: Option<String>,
    /// The branch the agent's branch tracks, as of the last refresh.
    pub upstream: Option<String>,
    /// The base branch of the agent's pull request, as of the last
    /// refresh. None without one, or when gh could not say.
    pub pull_request: Option<String>,
    /// The branches the base can be picked from, as of the last refresh.
    pub branches: Vec<String>,
    pub busy: bool,
    pending: Pending,
    /// Bumped with every change to the review, so a job that started from
    /// an older one knows its comments' places are out of date.
    generation: u64,
    /// Calls waiting for the review to be read.
    waiting_calls: Vec<(Request, Reply)>,
    /// Threads with a comment sent at once on its way to the agent.
    asking: HashSet<ThreadId>,
    /// What the last revert of the code took away, to put back while this
    /// review is shown: nothing after an undo, or a job that went wrong.
    reverted: Option<Effect>,
}

/// What the review says when a revert is asked for with nothing compared:
/// both the tab's own answer and the job's, so the words do not drift apart.
pub(super) const NOTHING_COMPARED: &str = "Nothing is compared, so the revert was not done.";

/// Where a comment sent at once is, as far as anything is known: whether
/// it reached the agent and was answered, and what the agent is doing.
/// Nothing is guessed about when an answer comes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asked {
    /// On its way to the agent.
    Sending,
    /// Not answered yet, and the agent is working.
    Working,
    /// Not answered yet, and the agent waits for the user.
    Waiting,
    /// Not answered, and the agent is not working on it: an error.
    Unanswered,
}

impl Asked {
    /// Whether something is under way, to be shown spinning.
    pub fn busy(self) -> bool {
        matches!(self, Self::Sending | Self::Working)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Sending => "sending",
            Self::Working => "the agent is working",
            Self::Waiting => "the agent is waiting for you",
            Self::Unanswered => "not answered",
        }
    }

    /// Whether it went wrong: the agent has the comment and is not
    /// answering it.
    pub fn failed(self) -> bool {
        self == Self::Unanswered
    }

    /// Why it may have gone wrong, for [`Self::failed`].
    pub fn help(self) -> Option<&'static str> {
        self.failed().then_some(
            "The agent has the comment but did not reply in this thread. Either:\n\
             - it ended its turn without replying here (see its session),\n\
             - its session ended or lost its connection, or\n\
             - it does not report whether it is working.\n\
             Comment now to ask again.",
        )
    }
}

#[derive(Default)]
struct Pending {
    refresh: bool,
    show: bool,
    captures: VecDeque<(Request, Reply)>,
    /// A revert of the code, or the undo of one, waiting its turn: one job
    /// at a time means it never crosses a capture.
    revert: Option<revert::Job>,
}

/// A job's outcome, taken in on the UI thread.
enum Done {
    Refreshed {
        refreshed: store::Refreshed,
        shown: Option<Shown>,
        upstream: Option<String>,
        pull_request: Option<String>,
        branches: Vec<String>,
    },
    Shown(Option<Shown>),
    Captured {
        refreshed: store::Refreshed,
        shown: Option<Shown>,
        reply: Reply,
        answer: Result<Value, String>,
    },
    /// The worktree changed by hand: what the revert took away, whether it
    /// put it back rather than took it, the code as it is now, and who did
    /// it — the agent is told, since it cannot see the file change itself.
    Reverted {
        effect: Effect,
        undone: bool,
        refreshed: store::Refreshed,
        shown: Option<Shown>,
        reviewer: String,
    },
}

impl AgentReview {
    pub fn new(agent: AgentId, shared: Rc<Shared>) -> Self {
        Self {
            agent,
            shared,
            review: None,
            active: false,
            loading: false,
            looked: false,
            unreadable: None,
            shown: None,
            shown_version: 0,
            base_error: None,
            error: None,
            notice: None,
            sending: false,
            default_branch: None,
            upstream: None,
            pull_request: None,
            branches: Vec::new(),
            busy: false,
            pending: Pending::default(),
            generation: 0,
            waiting_calls: Vec::new(),
            asking: HashSet::new(),
            reverted: None,
        }
    }

    pub fn host(&self) -> &crate::extension::Host {
        &self.shared.host
    }

    fn info(&self, cx: &gpui::App) -> Option<AgentInfo> {
        self.shared.host.agent(&self.agent, cx)
    }

    /// Shown in a tab from now on: read, started when there is none, and
    /// refreshed.
    pub fn activate(&mut self, cx: &mut Context<Self>) {
        if self.active {
            return;
        }
        self.active = true;
        self.pending.refresh = true;
        self.read(cx);
        self.kick(cx);
    }

    /// Read the saved review, once.
    fn read(&mut self, cx: &mut Context<Self>) {
        if self.review.is_some() || self.loading || self.unreadable.is_some() {
            return;
        }
        self.loading = true;
        let (dir, agent) = (self.shared.dir.clone(), self.agent.clone());
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move { store::load(&dir, &agent) })
                .await;
            this.update(cx, |this, cx| this.loaded(loaded, cx)).ok();
        })
        .detach();
    }

    fn loaded(&mut self, loaded: Result<Option<Review>>, cx: &mut Context<Self>) {
        self.loading = false;
        self.looked = true;
        match loaded {
            Ok(Some(review)) => self.review = Some(review),
            Ok(None) if self.active => self.review = Some(Review::default()),
            Ok(None) => {}
            Err(error) => self.unreadable = Some(format!("{error:#}")),
        }
        for (request, reply) in std::mem::take(&mut self.waiting_calls) {
            self.call(request, reply, cx);
        }
        self.kick(cx);
        cx.notify();
    }

    /// Bring the review up to date with the agent's code.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.pending.refresh = true;
        self.kick(cx);
    }

    /// Where each thread's comment sent at once is, for those that have one
    /// on its way or unanswered.
    pub fn asked(&self, cx: &gpui::App) -> HashMap<ThreadId, Asked> {
        self.asked_while(self.info(cx).and_then(|info| info.activity))
    }

    /// [`Self::asked`], with the agent doing `activity`.
    pub fn asked_while(&self, activity: Option<Activity>) -> HashMap<ThreadId, Asked> {
        let Some(review) = &self.review else {
            return HashMap::new();
        };
        let unanswered = match activity {
            Some(Activity::Working) => Asked::Working,
            Some(Activity::Waiting) => Asked::Waiting,
            Some(Activity::Done) | None => Asked::Unanswered,
        };
        let mut asked: HashMap<_, _> = review
            .threads
            .iter()
            .filter(|thread| thread.awaits_answer())
            .map(|thread| (thread.id, unanswered))
            .collect();
        asked.extend(self.asking.iter().map(|id| (*id, Asked::Sending)));
        asked
    }

    /// Answer one of the review tools.
    pub fn call(&mut self, request: Request, reply: Reply, cx: &mut Context<Self>) {
        if self.loading || (self.review.is_none() && self.unreadable.is_none() && !self.looked) {
            self.waiting_calls.push((request, reply));
            self.read(cx);
            return;
        }
        let Some(review) = self.review.clone() else {
            let error = match &self.unreadable {
                Some(error) => format!("your review cannot be read: {error}"),
                None => "you have no review yet".into(),
            };
            self.shared.mcp.answer::<Value>(reply, Err(error), cx);
            return;
        };
        if request.captures() {
            self.pending.captures.push_back((request, reply));
            self.kick(cx);
            return;
        }
        if request.changes() {
            let answer = self.agent_change(&request);
            if answer.is_ok() {
                self.changed(cx);
            }
            self.shared.mcp.answer(reply, answer, cx);
            return;
        }
        // Reads only states the review keeps, which no job removes.
        let Some(info) = self.info(cx) else {
            let error = "harmonium no longer knows you".to_string();
            self.shared.mcp.answer::<Value>(reply, Err(error), cx);
            return;
        };
        let agent = self.agent.clone();
        let mcp = self.shared.mcp.clone();
        cx.spawn(async move |_, cx| {
            let answer = cx
                .background_spawn(async move {
                    tools::answer(&request, &review, None, &info.workdir, &agent)
                        .map_err(|error| format!("{error:#}"))
                })
                .await;
            cx.update(|cx| mcp.answer(reply, answer, cx));
        })
        .detach();
    }

    /// The agent answers in a thread, or resolves one.
    fn agent_change(&mut self, request: &Request) -> Result<Value, String> {
        let review = self.review.as_mut().ok_or("you have no review yet")?;
        let done = match request {
            Request::Reply { thread, text } => review
                .agent_reply(*thread, text.clone(), state_now())
                .map(|()| serde_json::json!({ "thread": thread.0, "replied": true })),
            Request::Resolve(thread) => review
                .agent_resolve(*thread)
                .map(|()| serde_json::json!({ "thread": thread.0, "resolved": true })),
            _ => return Err("not a change".into()),
        };
        done.map_err(|error| format!("{error:#}"))
    }

    /// Start the next job, if none runs.
    fn kick(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.review.is_none() {
            return;
        }
        let Some(info) = self.info(cx) else {
            return;
        };
        let review = self.review.clone().expect("checked");
        let agent = self.agent.clone();
        let workdir = info.workdir.clone();
        let generation = self.generation;
        let work: Box<dyn FnOnce() -> Result<Done> + Send> =
            if let Some((request, reply)) = self.pending.captures.pop_front() {
                Box::new(move || {
                    let refreshed = store::capture(&review, &workdir, &agent)?;
                    let answer =
                        tools::answer(&request, &review, Some(refreshed.current), &workdir, &agent)
                            .map_err(|error| format!("{error:#}"));
                    let mut after = review;
                    after.apply(refreshed.clone());
                    let shown = show(&after, &workdir, &agent)?;
                    Ok(Done::Captured {
                        refreshed,
                        shown,
                        reply,
                        answer,
                    })
                })
            } else if self.pending.refresh {
                self.pending.refresh = false;
                self.pending.show = false;
                let default_branch = self
                    .shared
                    .host
                    .projects(cx)
                    .into_iter()
                    .find(|project| project.path == info.project_path)
                    .map(|project| project.default_branch)
                    .unwrap_or_else(|| "main".into());
                self.default_branch = Some(default_branch.clone());
                Box::new(move || {
                    let pull_request = repo::pull_request_base(&workdir);
                    let refreshed = store::refresh(
                        &review,
                        &workdir,
                        &agent,
                        &default_branch,
                        &pull_request,
                        true,
                    )?;
                    let mut after = review;
                    after.apply(refreshed.clone());
                    let shown = show(&after, &workdir, &agent)?;
                    let upstream = repo::upstream(&workdir);
                    let branches = repo::branches(&workdir);
                    Ok(Done::Refreshed {
                        refreshed,
                        shown,
                        upstream,
                        pull_request: pull_request.ok(),
                        branches,
                    })
                })
            } else if let Some(job) = self.pending.revert.take() {
                let Some(shown) = self.shown.clone() else {
                    // Dropped, not kept: a revert asked for while nothing was
                    // compared would otherwise fire at whatever the next
                    // capture happened to show, minutes after the click that
                    // confirmed it.
                    self.error = Some(NOTHING_COMPARED.to_string());
                    return;
                };
                self.pending.show = false;
                let known = self
                    .shared
                    .reviewers
                    .borrow()
                    .get(&info.project_path)
                    .cloned();
                Box::new(move || {
                    let reviewer = known.unwrap_or_else(|| repo::reviewer(&workdir));
                    let repo = repo::open(&workdir)?;
                    let states = state::states_dir(&repo, &agent);
                    let load = |id: StateId| {
                        state::load(&states, id)?
                            .ok_or_else(|| anyhow::anyhow!("state {} is gone", id.0))
                    };
                    let (from, to) = (load(shown.from)?, load(shown.to)?);
                    let (effect, undone) =
                        job.apply(&repo, &states, &workdir, &from, &to, &shown.diff)?;
                    // The code has changed: take it in again, so what is
                    // shown and what is on disk agree, and the base of the
                    // next comparison is what the agent starts from.
                    let refreshed = store::capture(&review, &workdir, &agent)?;
                    let mut after = review;
                    after.apply(refreshed.clone());
                    let shown = show(&after, &workdir, &agent)?;
                    Ok(Done::Reverted {
                        effect,
                        undone,
                        refreshed,
                        shown,
                        reviewer,
                    })
                })
            } else if self.pending.show {
                self.pending.show = false;
                Box::new(move || Ok(Done::Shown(show(&review, &workdir, &agent)?)))
            } else {
                return;
            };
        self.busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let done = cx.background_spawn(async move { work() }).await;
            this.update(cx, |this, cx| this.finish(done, generation, cx))
                .ok();
        })
        .detach();
    }

    fn finish(&mut self, done: Result<Done>, generation: u64, cx: &mut Context<Self>) {
        self.busy = false;
        let current = generation == self.generation;
        match done {
            Err(error) => self.error = Some(format!("{error:#}")),
            Ok(done) => {
                self.error = None;
                let shown = match done {
                    Done::Refreshed {
                        refreshed,
                        shown,
                        upstream,
                        pull_request,
                        branches,
                    } => {
                        self.upstream = upstream;
                        self.pull_request = pull_request;
                        self.branches = branches;
                        // The base's trouble, and any ref compared at that
                        // is not a commit, together.
                        let problems: Vec<String> = refreshed
                            .base_error
                            .iter()
                            .cloned()
                            .chain(refreshed.ref_errors.iter().cloned())
                            .collect();
                        self.base_error = (!problems.is_empty()).then(|| problems.join("; "));
                        self.take(refreshed);
                        shown
                    }
                    Done::Captured {
                        refreshed,
                        shown,
                        reply,
                        answer,
                    } => {
                        self.take(refreshed);
                        self.shared.mcp.answer(reply, answer, cx);
                        shown
                    }
                    Done::Shown(shown) => shown,
                    Done::Reverted {
                        effect,
                        undone,
                        refreshed,
                        shown,
                        reviewer,
                    } => {
                        self.take(refreshed);
                        // What a revert took away can be put back; an undo
                        // has used that up.
                        self.reverted = (!undone).then(|| effect.clone());
                        self.notice = Some(if undone {
                            format!("Put back what was taken from {}.", effect.what.path())
                        } else {
                            format!("Reverted {}.", effect.description())
                        });
                        self.tell(
                            &reviewer,
                            message::render_revert(&effect, undone, &reviewer),
                            cx,
                        );
                        shown
                    }
                };
                if current {
                    self.shown = shown;
                    self.shown_version += 1;
                } else {
                    // Worked out from a review that has changed since.
                    self.pending.show = true;
                }
            }
        }
        cx.notify();
        self.shared.host.notify(cx);
        self.kick(cx);
    }

    fn take(&mut self, refreshed: store::Refreshed) {
        if let Some(review) = &mut self.review {
            review.apply(refreshed);
        }
        self.save();
    }

    fn save(&mut self) {
        let Some(review) = &self.review else {
            return;
        };
        if let Err(error) = store::save(&self.shared.dir, &self.agent, review) {
            self.error = Some(format!("cannot save the review: {error:#}"));
        }
    }

    /// The review changed: save it and show it again.
    fn changed(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.save();
        self.pending.show = true;
        self.kick(cx);
        cx.notify();
        self.shared.host.notify(cx);
    }

    /// Compare from `base`, from the latest commit the branch shares with
    /// it when `common`.
    pub fn compare_from_base(&mut self, base: Base, common: bool, cx: &mut Context<Self>) {
        let Some(review) = &self.review else {
            return;
        };
        let mut view = review.view.clone();
        view.from = Point::Base;
        // What it is compared to has to come after it.
        if review.order(&view.to) <= review.order(&view.from) {
            view.to = Point::Current;
        }
        self.set_view(view, cx);
        self.set_base(base, common, cx);
    }

    fn set_base(&mut self, base: Base, common: bool, cx: &mut Context<Self>) {
        let Some(review) = &mut self.review else {
            return;
        };
        if review.base.base == base && review.base.common() == common {
            return;
        }
        review.set_base(base, common);
        self.generation += 1;
        self.save();
        self.pending.refresh = true;
        self.kick(cx);
        cx.notify();
    }

    pub fn set_view(&mut self, view: View, cx: &mut Context<Self>) {
        let Some(review) = &mut self.review else {
            return;
        };
        if let Err(error) = review.set_view(view) {
            self.error = Some(format!("{error:#}"));
            cx.notify();
            return;
        }
        // A ref not found yet is found by a refresh, which shows it too.
        if review
            .view_refs()
            .iter()
            .any(|name| !review.refs.contains_key(name))
        {
            self.pending.refresh = true;
        }
        self.changed(cx);
    }

    /// Do `change` to the review, and save and show it, or say why not.
    fn edit(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Review) -> Result<()>) {
        let Some(review) = &mut self.review else {
            return;
        };
        match change(review) {
            Ok(()) => self.changed(cx),
            Err(error) => {
                self.error = Some(format!("{error:#}"));
                cx.notify();
            }
        }
    }

    /// Add a draft on `target`: to the open thread there, or a new one.
    pub fn comment(
        &mut self,
        target: Target,
        body: String,
        suggestion: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.edit(cx, |review| {
            review
                .comment(target, &body, suggestion, state_now())
                .map(|_| ())
        });
    }

    /// Add a draft to thread `id`.
    pub fn reply(
        &mut self,
        id: ThreadId,
        body: String,
        suggestion: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.edit(cx, |review| {
            review.reply(id, &body, suggestion, state_now())
        });
    }

    pub fn edit_draft(
        &mut self,
        id: ThreadId,
        index: usize,
        body: String,
        suggestion: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.edit(cx, |review| review.edit_draft(id, index, &body, suggestion));
    }

    /// Send draft `index` of thread `id` now, as `body`: saved first, so a
    /// comment that does not reach the agent stays a draft, as written.
    pub fn send_draft(
        &mut self,
        id: ThreadId,
        index: usize,
        body: String,
        suggestion: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.cannot_ask(cx).is_some() {
            return;
        }
        self.edit_draft(id, index, body.clone(), suggestion.clone(), cx);
        self.send_ask(Asking::Thread(id), body, suggestion, true, cx);
    }

    pub fn delete_message(&mut self, id: ThreadId, index: usize, cx: &mut Context<Self>) {
        self.edit(cx, |review| review.delete_message(id, index, state_now()));
    }

    pub fn restore_message(&mut self, id: ThreadId, index: usize, cx: &mut Context<Self>) {
        self.edit(cx, |review| review.restore_message(id, index));
    }

    pub fn delete_thread(&mut self, id: ThreadId, cx: &mut Context<Self>) {
        self.edit(cx, |review| review.delete_thread(id, state_now()));
    }

    pub fn restore_thread(&mut self, id: ThreadId, cx: &mut Context<Self>) {
        self.edit(cx, |review| review.restore_thread(id));
    }

    /// Show the file at `path` in full beside the change.
    pub fn add_file(&mut self, path: String, cx: &mut Context<Self>) {
        self.edit(cx, |review| {
            review.add_file(path);
            Ok(())
        });
    }

    /// Show the changed file at `path` whole, or its changes only.
    pub fn set_whole(&mut self, path: String, whole: bool, cx: &mut Context<Self>) {
        self.edit(cx, |review| {
            review.set_whole(path, whole);
            Ok(())
        });
    }

    pub fn hide_file(&mut self, path: String, cx: &mut Context<Self>) {
        self.edit(cx, |review| {
            review.hide_file(&path);
            Ok(())
        });
    }

    /// Undo what the comparison shows of `what`, in the agent's worktree.
    /// It goes through the same queue as a capture, so a revert never
    /// crosses a state being taken of the code.
    pub fn revert(&mut self, what: What, cx: &mut Context<Self>) {
        self.queue_revert(revert::Job::Do(what), cx);
    }

    /// Put back what the last revert took away, where nothing has been
    /// written to the file since. The offer is gone once it is taken up,
    /// or once it cannot be. See [`Self::reverted`].
    pub fn undo_revert(&mut self, cx: &mut Context<Self>) {
        let Some(effect) = self.reverted.clone() else {
            return;
        };
        self.queue_revert(revert::Job::Undo(Box::new(effect)), cx);
    }

    /// Ask for a revert `job`, and say no to it here rather than queue it,
    /// while there is no comparison for it to take its states and its
    /// numbered changes from: a job kept is a job that fires at whatever the
    /// next capture shows, long after the click that confirmed it.
    fn queue_revert(&mut self, job: revert::Job, cx: &mut Context<Self>) {
        if self.shown.is_none() {
            self.error = Some(NOTHING_COMPARED.to_string());
            cx.notify();
            return;
        }
        self.pending.revert = Some(job);
        self.notice = None;
        self.kick(cx);
    }

    /// What the last revert took away, to be put back, while that stands.
    pub fn reverted(&self) -> Option<&Effect> {
        self.reverted.as_ref()
    }

    /// Why nothing can be reverted now, if so: while a job is on its way,
    /// and with nothing compared to revert against.
    pub fn cannot_revert(&self, cx: &gpui::App) -> Option<&'static str> {
        if self.busy || self.pending.revert.is_some() {
            Some("the review is busy")
        } else if self.shown.is_none() {
            Some("nothing is compared yet")
        } else if self.info(cx).is_none() {
            Some("the agent is gone")
        } else {
            None
        }
    }

    /// Whether the agent is working on its code now: a revert then lands
    /// under a running session, which is worth saying before asking.
    pub fn working(&self, cx: &gpui::App) -> bool {
        matches!(
            self.info(cx).and_then(|info| info.activity),
            Some(Activity::Working)
        )
    }

    /// Say `text` to the agent as `reviewer`, for what was done to its code
    /// and cannot be seen otherwise. An agent that cannot hear it is not
    /// started for it: the revert stands, and the error says what did not
    /// reach it.
    fn tell(&self, reviewer: &str, text: String, cx: &mut Context<Self>) {
        let Some(info) = self.info(cx) else {
            return;
        };
        let message = ChannelMessage {
            msg_id: format!("revert-{}", uuid::Uuid::new_v4().simple()),
            from: FROM.into(),
            from_name: reviewer.into(),
            text,
            reply_to: None,
            to_name: Some(info.name.clone()),
        };
        let this = cx.entity().downgrade();
        self.shared.mcp.deliver(
            &info,
            message,
            Box::new(move |delivered, cx| {
                let Err(error) = delivered else { return };
                this.update(cx, |this, cx| {
                    this.error = Some(format!(
                        "the change stands, but the agent was not told: {error}"
                    ));
                    cx.notify();
                })
                .ok();
            }),
            cx,
        );
    }

    pub fn resolve(&mut self, id: ThreadId, cx: &mut Context<Self>) {
        self.edit(cx, |review| review.resolve(id));
    }

    pub fn reopen(&mut self, id: ThreadId, cx: &mut Context<Self>) {
        self.edit(cx, |review| review.reopen(id));
    }

    pub fn mark_seen(&mut self, id: ThreadId, cx: &mut Context<Self>) {
        let unseen = self
            .review
            .as_ref()
            .and_then(|review| review.thread(id))
            .is_some_and(|thread| thread.unseen() > 0);
        if unseen {
            self.edit(cx, |review| review.mark_seen(id));
        }
    }

    /// Why a question cannot be asked now, if it cannot.
    pub fn cannot_ask(&self, cx: &gpui::App) -> Option<&'static str> {
        let review = self.review.as_ref()?;
        if !review.commenting() {
            Some("comments are sent on a comparison to the current code")
        } else if !self.connected(cx) {
            Some("not connected")
        } else {
            None
        }
    }

    /// Ask `question`, with the code it suggests, at `at` right away: in a
    /// thread, or on a place a new one starts. It is added to the thread
    /// once the agent has it.
    pub fn ask(
        &mut self,
        at: Asking,
        question: String,
        suggestion: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.send_ask(at, question, suggestion, false, cx);
    }

    /// Send `question` now; `draft`, when it is a draft's text.
    fn send_ask(
        &mut self,
        at: Asking,
        question: String,
        suggestion: Option<String>,
        draft: bool,
        cx: &mut Context<Self>,
    ) {
        if self.cannot_ask(cx).is_some() {
            return;
        }
        let Some(info) = self.info(cx) else {
            return;
        };
        let Some(review) = &mut self.review else {
            return;
        };
        let id = match review.ask_in(at, &question, suggestion.as_deref()) {
            Ok(id) => id,
            Err(error) => {
                self.error = Some(format!("{error:#}"));
                cx.notify();
                return;
            }
        };
        let snapshot = review.clone();
        let known = self
            .shared
            .reviewers
            .borrow()
            .get(&info.project_path)
            .cloned();
        self.asking.insert(id);
        self.notice = None;
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let workdir = info.workdir.clone();
            let agent = info.id.clone();
            let (asked, suggested) = (question.clone(), suggestion.clone());
            let composed = cx
                .background_spawn(async move {
                    let reviewer = known.unwrap_or_else(|| repo::reviewer(&workdir));
                    let repo = repo::open(&workdir)?;
                    let states = state::states_dir(&repo, &agent);
                    let text = message::compose_ask(
                        &repo,
                        &states,
                        &snapshot,
                        id,
                        &asked,
                        suggested.as_deref(),
                        &reviewer,
                    )?;
                    anyhow::Ok((reviewer, text))
                })
                .await;
            this.update(cx, |this, cx| {
                this.deliver_ask(info, id, question, suggestion, draft, composed, cx)
            })
            .ok();
        })
        .detach();
    }

    fn deliver_ask(
        &mut self,
        info: AgentInfo,
        id: ThreadId,
        question: String,
        suggestion: Option<String>,
        draft: bool,
        composed: Result<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        let (reviewer, text) = match composed {
            Ok(composed) => composed,
            Err(error) => {
                self.asking.remove(&id);
                self.edit(cx, |review| {
                    review.drop_empty(id);
                    Ok(())
                });
                self.error = Some(format!("cannot write the comment: {error:#}"));
                return;
            }
        };
        self.shared
            .reviewers
            .borrow_mut()
            .insert(info.project_path.clone(), reviewer.clone());
        let message = ChannelMessage {
            msg_id: format!("question-{}", uuid::Uuid::new_v4().simple()),
            from: FROM.into(),
            from_name: reviewer.clone(),
            text,
            reply_to: None,
            to_name: Some(info.name.clone()),
        };
        let this = cx.entity().downgrade();
        self.shared.mcp.deliver(
            &info,
            message,
            Box::new(move |delivered, cx| {
                this.update(cx, |this, cx| match delivered {
                    Ok(()) => {
                        this.asking.remove(&id);
                        this.edit(cx, |review| {
                            if draft {
                                review.asked_draft(id, &question, suggestion, state_now())
                            } else {
                                review.asked(id, &question, suggestion, state_now())
                            }
                        });
                        this.notice = Some(format!("Commented in thread {}.", id.0));
                    }
                    Err(error) => {
                        this.asking.remove(&id);
                        this.edit(cx, |review| {
                            review.drop_empty(id);
                            Ok(())
                        });
                        this.error = Some(format!("not sent: {error}"));
                    }
                })
                .ok();
            }),
            cx,
        );
    }

    /// Whether the agent would get a review now.
    pub fn connected(&self, cx: &gpui::App) -> bool {
        self.shared.mcp.connected(&self.agent, cx)
    }

    /// Why Send cannot be pressed now, if it cannot.
    pub fn cannot_send(&self, cx: &gpui::App) -> Option<&'static str> {
        let review = self.review.as_ref()?;
        if self.sending {
            Some("sending")
        } else if !review.commenting() {
            Some("only a comparison to the current code can be sent")
        } else if self.shown.is_none() {
            Some("nothing is compared yet")
        } else if !self.connected(cx) {
            Some("not connected")
        } else {
            None
        }
    }

    /// Send the drafts as the next review, with `verdict` and `summary`,
    /// the message on the review as a whole.
    pub fn send(&mut self, verdict: Verdict, summary: String, cx: &mut Context<Self>) {
        if self.cannot_send(cx).is_some() {
            return;
        }
        let Some(info) = self.info(cx) else {
            return;
        };
        self.sending = true;
        self.notice = None;
        self.error = None;
        cx.notify();
        let known = self
            .shared
            .reviewers
            .borrow()
            .get(&info.project_path)
            .cloned();
        cx.spawn(async move |this, cx| {
            let workdir = info.workdir.clone();
            let reviewer = match known {
                Some(reviewer) => reviewer,
                None => {
                    cx.background_spawn(async move { repo::reviewer(&workdir) })
                        .await
                }
            };
            let Ok(prepared) = this.update(cx, |this, cx| {
                this.shared
                    .reviewers
                    .borrow_mut()
                    .insert(info.project_path.clone(), reviewer.clone());
                let prepared = this
                    .review
                    .as_ref()
                    .context("no review")
                    .and_then(|review| {
                        Ok((
                            review.prepare(reviewer, verdict, summary, state_now())?,
                            review.clone(),
                        ))
                    });
                if let Err(error) = &prepared {
                    this.sending = false;
                    this.error = Some(format!("{error:#}"));
                    cx.notify();
                }
                prepared.ok()
            }) else {
                return;
            };
            let Some((sent, snapshot)) = prepared else {
                return;
            };
            let agent = info.id.clone();
            let workdir = info.workdir.clone();
            let composing = sent.clone();
            let text = cx
                .background_spawn(async move {
                    let repo = repo::open(&workdir)?;
                    let states = state::states_dir(&repo, &agent);
                    message::compose(&repo, &states, &snapshot, &composing)
                })
                .await;
            this.update(cx, |this, cx| this.deliver(info, sent, text, cx))
                .ok();
        })
        .detach();
    }

    fn deliver(
        &mut self,
        info: AgentInfo,
        sent: store::SentReview,
        text: Result<String>,
        cx: &mut Context<Self>,
    ) {
        let text = match text {
            Ok(text) => text,
            Err(error) => {
                self.sending = false;
                self.error = Some(format!("cannot write the review: {error:#}"));
                cx.notify();
                return;
            }
        };
        let message = ChannelMessage {
            msg_id: format!("review-{}", uuid::Uuid::new_v4().simple()),
            from: FROM.into(),
            from_name: sent.reviewer.clone(),
            text,
            reply_to: None,
            to_name: Some(info.name.clone()),
        };
        let this = cx.entity().downgrade();
        self.shared.mcp.deliver(
            &info,
            message,
            Box::new(move |delivered, cx| {
                this.update(cx, |this, cx| this.delivered(sent, delivered, cx))
                    .ok();
            }),
            cx,
        );
    }

    fn delivered(
        &mut self,
        sent: store::SentReview,
        delivered: Result<(), String>,
        cx: &mut Context<Self>,
    ) {
        self.sending = false;
        let recorded = delivered
            .map_err(anyhow::Error::msg)
            .and_then(|()| self.review.as_mut().context("no review")?.record(sent));
        match recorded {
            Ok(id) => {
                self.notice = Some(format!("Review {} sent.", id.0));
                self.changed(cx);
            }
            Err(error) => {
                self.error = Some(format!("not sent: {error:#}"));
                cx.notify();
            }
        }
    }
}

fn state_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// What `review` compares now, with every comment placed in it.
pub fn show(review: &Review, workdir: &Path, agent: &str) -> Result<Option<Shown>> {
    let Some((from, to)) = review.compared() else {
        return Ok(None);
    };
    let repo = repo::open(workdir)?;
    let states = state::states_dir(&repo, agent);
    let mut loaded: HashMap<StateId, Option<State>> = HashMap::new();
    let mut load = |id: StateId| -> Result<Option<State>> {
        if let Some(state) = loaded.get(&id) {
            return Ok(state.clone());
        }
        let state = state::load(&states, id)?;
        loaded.insert(id, state.clone());
        Ok(state)
    };
    let gone = |id: StateId| anyhow::anyhow!("state {} is gone", id.0);
    let from_state = load(from)?.ok_or_else(|| gone(from))?;
    let to_state = load(to)?.ok_or_else(|| gone(to))?;
    let diff = diff::diff(&repo, &states, &from_state, &to_state, &review.whole_files)?;
    let changed: std::collections::HashSet<&str> = diff
        .files
        .iter()
        .flat_map(|file| std::iter::once(&file.path).chain(&file.renamed_from))
        .map(String::as_str)
        .collect();
    let mut in_full = Vec::new();
    for path in review.files_in_full() {
        if changed.contains(path.as_str()) {
            continue;
        }
        if let Some(text) = diff::text(&repo, &states, &to_state, &path)? {
            in_full.push((path, text));
        }
    }
    let paths = state::paths(&repo, &to_state)?.into();

    let mut anchors = Vec::new();
    let mut quotes = HashMap::new();
    let mut picked = HashMap::new();
    for thread in &review.threads {
        let written = match thread.target {
            Target::Lines { state, .. } => match load(state)? {
                Some(state) => Some(state),
                None => {
                    anchors.push((
                        thread.id,
                        Anchor::Outdated {
                            reason: Outdated::NotComparable,
                            near: None,
                            change: String::new(),
                        },
                    ));
                    continue;
                }
            },
            _ => None,
        };
        let placed = anchor(
            &repo,
            &states,
            &thread.target,
            written.as_ref(),
            &from_state,
            &to_state,
        )?;
        anchors.push((thread.id, placed));
        if let Ok(code) = message::quote_lines(&repo, &states, &thread.target) {
            if !code.is_empty() {
                quotes.insert(thread.id, code);
            }
        }
        if let Ok(Some(change)) = message::picked_change(&repo, &states, &thread.target) {
            picked.insert(thread.id, change);
        }
    }
    Ok(Some(Shown {
        from,
        to,
        diff,
        anchors,
        quotes,
        picked,
        taken: to_state.taken,
        paths,
        in_full,
    }))
}

/// One agent's review entity, made the first time anything needs it.
pub fn entity(
    reviews: &mut HashMap<AgentId, Entity<AgentReview>>,
    agent: &AgentId,
    shared: &Rc<Shared>,
    cx: &mut gpui::App,
) -> Entity<AgentReview> {
    reviews
        .entry(agent.clone())
        .or_insert_with(|| cx.new(|_| AgentReview::new(agent.clone(), shared.clone())))
        .clone()
}
