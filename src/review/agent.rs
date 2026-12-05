//! One agent's review as harmonium runs it: read on first use, kept up to
//! date off the UI thread one job at a time, saved after every change, and
//! sent.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context as _, Result};
use gpui::{AppContext as _, Context, Entity};
use serde_json::Value;

use super::anchor::{anchor, Anchor, Outdated};
use super::diff::{self, Diff};
use super::message;
use super::repo::{self, Base};
use super::state::{self, State, StateId};
use super::store::{self, Review, ReviewId, Target, Verdict, View};
use super::tools::{self, Request, FROM};
use crate::extension::{AgentInfo, Host};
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

/// A comment, by where the review keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CommentRef {
    Draft(usize),
    Sent(ReviewId, usize),
}

/// What the review compares now, worked out for the tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub from: StateId,
    pub to: StateId,
    pub diff: Diff,
    pub anchors: Vec<(CommentRef, Anchor)>,
    /// When the code compared to was captured.
    pub taken: u64,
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
    pub busy: bool,
    pending: Pending,
    /// Bumped with every change to the review, so a job that started from
    /// an older one knows its comments' places are out of date.
    generation: u64,
    /// Calls waiting for the review to be read.
    waiting_calls: Vec<(Request, Reply)>,
}

#[derive(Default)]
struct Pending {
    refresh: bool,
    show: bool,
    captures: VecDeque<(Request, Reply)>,
}

/// A job's outcome, taken in on the UI thread.
enum Done {
    Refreshed {
        refreshed: store::Refreshed,
        shown: Option<Shown>,
    },
    Shown(Option<Shown>),
    Captured {
        refreshed: store::Refreshed,
        shown: Option<Shown>,
        reply: Reply,
        answer: Result<Value, String>,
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
            busy: false,
            pending: Pending::default(),
            generation: 0,
            waiting_calls: Vec::new(),
        }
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
        // Reads only states the review keeps, which no job removes.
        let Some(info) = self.info(cx) else {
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
        let work: Box<dyn FnOnce() -> Result<Done> + Send> = if let Some((request, reply)) =
            self.pending.captures.pop_front()
        {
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
                let refreshed = store::refresh(&review, &workdir, &agent, &default_branch, true)?;
                let mut after = review;
                after.apply(refreshed.clone());
                let shown = show(&after, &workdir, &agent)?;
                Ok(Done::Refreshed { refreshed, shown })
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
                    Done::Refreshed { refreshed, shown } => {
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

    pub fn set_base(&mut self, base: Base, cx: &mut Context<Self>) {
        let Some(review) = &mut self.review else {
            return;
        };
        if review.base.base == base {
            return;
        }
        review.set_base(base);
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

    /// Add a draft on `target`. One on lines quotes them, read off the
    /// state they are in.
    pub fn comment(&mut self, target: Target, body: String, cx: &mut Context<Self>) {
        let Some(info) = self.info(cx) else {
            return;
        };
        let agent = self.agent.clone();
        let quoted = target.clone();
        cx.spawn(async move |this, cx| {
            let code = cx
                .background_spawn(async move { quote(&info.workdir, &agent, &quoted) })
                .await;
            this.update(cx, |this, cx| {
                let Some(review) = &mut this.review else {
                    return;
                };
                let now = state_now();
                match review.comment(target, code.unwrap_or_default(), body, now) {
                    Ok(()) => this.changed(cx),
                    Err(error) => {
                        this.error = Some(format!("{error:#}"));
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn edit_draft(&mut self, index: usize, body: String, cx: &mut Context<Self>) {
        let Some(review) = &mut self.review else {
            return;
        };
        match review.edit_draft(index, body) {
            Ok(()) => self.changed(cx),
            Err(error) => self.error = Some(format!("{error:#}")),
        }
    }

    pub fn delete_draft(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(review) = &mut self.review else {
            return;
        };
        match review.delete_draft(index) {
            Ok(()) => self.changed(cx),
            Err(error) => self.error = Some(format!("{error:#}")),
        }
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
                            review.reviews.clone(),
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
            let Some((sent, earlier)) = prepared else {
                return;
            };
            let agent = info.id.clone();
            let workdir = info.workdir.clone();
            let composing = sent.clone();
            let text = cx
                .background_spawn(async move {
                    let repo = repo::open(&workdir)?;
                    let states = state::states_dir(&repo, &agent);
                    message::compose(&repo, &states, &earlier, &composing)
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
    let diff = diff::diff(&repo, &states, &from_state, &to_state)?;

    let comments = review
        .drafts
        .iter()
        .enumerate()
        .map(|(index, comment)| (CommentRef::Draft(index), comment))
        .chain(review.reviews.iter().flat_map(|sent| {
            sent.comments
                .iter()
                .enumerate()
                .map(move |(index, comment)| (CommentRef::Sent(sent.id, index), comment))
        }));
    let mut anchors = Vec::new();
    for (place, comment) in comments {
        let written = match comment.target {
            Target::Lines { state, .. } => match load(state)? {
                Some(state) => Some(state),
                None => {
                    anchors.push((
                        place,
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
            &comment.target,
            written.as_ref(),
            &from_state,
            &to_state,
        )?;
        anchors.push((place, placed));
    }
    Ok(Some(Shown {
        from,
        to,
        diff,
        anchors,
        taken: to_state.taken,
    }))
}

/// The lines a comment on `target` is about, as the state it names has
/// them; none for anything else, or for lines not text.
pub fn quote(workdir: &Path, agent: &str, target: &Target) -> Result<Vec<String>> {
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
    let repo = repo::open(workdir)?;
    let states = state::states_dir(&repo, agent);
    let state = state::load(&states, *state)?.context("the state is gone")?;
    let tree = state::tree_entries(&repo, &state.tree, &[path])?;
    let found = state::entry(&repo, &state, &states, tree.get(path.as_str()), path)?;
    let Some(content) = diff::content(&repo, &found)? else {
        return Ok(Vec::new());
    };
    let text = String::from_utf8_lossy(&content.bytes);
    Ok(text
        .lines()
        .skip(*start as usize - 1)
        .take((*end - *start + 1) as usize)
        .map(str::to_string)
        .collect())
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
