//! The Review tab: what the agent changed, the comments on it, and Send.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    div, AnyElement, App, AppContext as _, ClickEvent, Context, Div, Entity, Focusable as _,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window,
};
use gpui_component::diff::{
    Diff, DiffAnnotation, DiffFile, DiffHunkSeparator, DiffLinePosition, DiffLineRange, DiffMode,
    DiffSide, DiffState,
};
use gpui_component::input::{InputEvent, InputState, TextareaState};
use gpui_component::radio::Radio;
use gpui_component::select::{Select, SelectDelegate, SelectEvent, SelectItem, SelectState};
use gpui_component::tab::TabBar;
use gpui_component::IndexPath;
use gpui_component::Sizable as _;
use std::ops::Not as _;

use super::agent::{AgentReview, CommentRef, Shown};
use super::anchor::{Anchor, Outdated};
use super::message::utc;
use super::repo::Base;
use super::store::{Comment, Point, Review, ReviewId, Side, Target, Verdict, View};
use crate::extension::TabLabel;
use crate::mcp::Mcp;
use crate::{theme, ui};

pub struct ReviewTab {
    review: Entity<AgentReview>,
    mcp: Mcp,
    diff: Entity<DiffState>,
    /// The version of what is shown that the diff holds.
    shown_version: u64,
    parse_error: Option<String>,
    split: bool,
    /// Which of the tab's pages is shown.
    page: Page,
    /// The review being submitted: the message on it as a whole, and what
    /// it decides.
    summary: Entity<TextareaState>,
    verdict: Verdict,
    /// How many reviews there were when one was submitted, until it is
    /// recorded: then the page goes back to the comparison.
    submitted: Option<usize>,
    clear_summary: bool,
    /// Past reviews folded or unfolded by hand; the rest follow
    /// [`Self::folded`]'s default.
    folds: HashMap<ReviewId, bool>,
    reference: Entity<InputState>,
    /// The two ends of the comparison.
    from: Entity<PointSelect>,
    to: Entity<PointSelect>,
    /// What the boxes offer and show, as last set: they are set again only
    /// when the review changes them.
    offered: (Vec<PointOption>, Vec<PointOption>, Option<View>),
    /// Narrows the diff to the files whose path has this in it.
    filter: Entity<InputState>,
    /// Every file the diff has, before the filter.
    files: Vec<DiffFile>,
    editor: Option<Editor>,
    /// Outdated comments opened to show what they were on.
    opened: HashSet<CommentRef>,
    /// The diffs drawn inside opened cards, by card and kind, with the text
    /// each was made from.
    snippets: HashMap<(CommentRef, &'static str), (String, Snippet)>,
    _subscriptions: Vec<Subscription>,
}

/// The tab's pages: the comparison, with the drafts written on it, and
/// the reviews sent so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Compare,
    Past,
    /// The review about to be sent: its message, its verdict, its comments.
    Submit,
}

/// A comment being written.
struct Editor {
    what: Writing,
    input: Entity<TextareaState>,
    _submit: Subscription,
}

#[derive(Clone, Debug, PartialEq)]
enum Writing {
    New { target: Target, place: Place },
    Edit(usize),
}

/// Where in the tab something is shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// Under this line of the diff.
    Line(DiffLinePosition),
    /// Under this file's header.
    File(SharedString),
    /// In the panel above the diff.
    Panel,
}

impl ReviewTab {
    pub fn new(
        review: Entity<AgentReview>,
        mcp: Mcp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let diff = cx.new(|cx| DiffState::new(Vec::<DiffFile>::new(), cx));
        let reference = cx.new(|cx| InputState::new(window, cx).placeholder("any ref, e.g. v1.2"));
        let summary = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("What to say about the change as a whole…")
                .auto_grow(3, 16)
                .soft_wrap(true)
        });
        let mut subscriptions = vec![cx.observe(&review, |this, review, cx| {
            this.sync(cx);
            // A submitted review recorded: back to the comparison, with a
            // fresh message for the next one.
            let recorded = review
                .read(cx)
                .review
                .as_ref()
                .map_or(0, |r| r.reviews.len());
            if this.submitted.is_some_and(|before| recorded > before) {
                this.submitted = None;
                this.page = Page::Compare;
                this.clear_summary = true;
            } else if this.submitted.is_some() && !review.read(cx).sending {
                // It failed; the page says why.
                this.submitted = None;
            }
            cx.notify();
        })];
        subscriptions.push(cx.subscribe(&reference, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.apply_reference(cx);
            }
        }));
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter files…"));
        subscriptions.push(cx.subscribe(&filter, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.show_files(cx);
                cx.notify();
            }
        }));
        let new_select = |window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| PointSelect::new(PointList::default(), None, window, cx).searchable(true))
        };
        let (from, to) = (new_select(window, cx), new_select(window, cx));
        for (select, is_from) in [(&from, true), (&to, false)] {
            subscriptions.push(cx.subscribe(
                select,
                move |this, _, event: &SelectEvent<PointList>, cx| {
                    let SelectEvent::Confirm(Some(point)) = event else {
                        return;
                    };
                    let point = point.clone();
                    this.review.update(cx, |review, cx| {
                        let Some(mut view) = review.review.as_ref().map(|r| r.view.clone()) else {
                            return;
                        };
                        if is_from {
                            view.from = point;
                            // What it is compared to has to come after it.
                            let order = |point: &Point| {
                                review.review.as_ref().map_or(0, |r| r.order(point))
                            };
                            if order(&view.to) <= order(&view.from) {
                                view.to = Point::Current;
                            }
                        } else {
                            view.to = point;
                        }
                        review.set_view(view, cx);
                    });
                },
            ));
        }
        let mut tab = Self {
            review,
            mcp,
            from,
            to,
            offered: (Vec::new(), Vec::new(), None),
            filter,
            files: Vec::new(),
            diff,
            shown_version: u64::MAX,
            parse_error: None,
            split: false,
            page: Page::Compare,
            summary,
            verdict: Verdict::RequestChanges,
            submitted: None,
            clear_summary: false,
            folds: HashMap::new(),
            reference,
            editor: None,
            opened: HashSet::new(),
            snippets: HashMap::new(),
            _subscriptions: subscriptions,
        };
        tab.sync(cx);
        tab
    }

    /// Take in what the review shows now, if it changed.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let review = self.review.read(cx);
        if review.shown_version == self.shown_version {
            return;
        }
        self.shown_version = review.shown_version;
        let patch = review
            .shown
            .as_ref()
            .map(|shown| shown.diff.patch.clone())
            .unwrap_or_default();
        let files = match DiffFile::parse(&patch) {
            Ok(files) => {
                self.parse_error = None;
                files
            }
            Err(error) => {
                self.parse_error = Some(format!("cannot show the diff: {}", error.message()));
                Vec::new()
            }
        };
        self.files = files;
        self.show_files(cx);
    }

    /// Give the diff the files the filter lets through.
    fn show_files(&mut self, cx: &mut Context<Self>) {
        let filter = ui::text(&self.filter, cx).to_lowercase();
        let files: Vec<DiffFile> = self
            .files
            .iter()
            .filter(|file| passes(file, &filter))
            .cloned()
            .collect();
        self.diff.update(cx, |diff, cx| diff.set_files(files, cx));
    }

    /// Whether past review `id` is folded away. The newest is open until
    /// said otherwise, the older ones folded.
    fn folded(&self, id: ReviewId, review: &Review) -> bool {
        self.folds
            .get(&id)
            .copied()
            .unwrap_or_else(|| review.reviews.last().map(|newest| newest.id) != Some(id))
    }

    fn toggle_fold(&mut self, id: ReviewId, cx: &mut Context<Self>) {
        let Some(review) = self.review.read(cx).review.clone() else {
            return;
        };
        let folded = self.folded(id, &review);
        self.folds.insert(id, !folded);
        cx.notify();
    }

    /// The review about to be sent: the message on it as a whole, whether it
    /// approves, and every draft that goes with it.
    fn submit_page(
        &mut self,
        review: &Review,
        quotes: &HashMap<CommentRef, Snippet>,
        row_height: gpui::Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if std::mem::take(&mut self.clear_summary) {
            self.summary
                .update(cx, |summary, cx| summary.set_value("", window, cx));
        }
        let agent = self.review.read(cx);
        let sending = agent.sending;
        let error = agent.error.clone();
        let summary = ui::text(&self.summary, cx);
        let empty = review.drafts.is_empty() && summary.is_empty();
        let blocked = agent.cannot_send(cx).or_else(|| {
            (self.verdict == Verdict::RequestChanges && empty)
                .then_some("say what to change: a message or a comment")
        });
        let this = cx.entity().downgrade();
        let pick = |verdict: Verdict| {
            let this = this.clone();
            move |_: &bool, _: &mut Window, cx: &mut App| {
                this.update(cx, |tab, cx| {
                    tab.verdict = verdict;
                    cx.notify();
                })
                .ok();
            }
        };
        let mut page = div()
            .id("submit-review")
            .px_2()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .child(label("Overall message"))
            .child(ui::field(&self.summary))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        Radio::new("verdict-approve")
                            .label("Approve: the agent may commit")
                            .checked(self.verdict == Verdict::Approve)
                            .on_click(pick(Verdict::Approve)),
                    )
                    .child(
                        Radio::new("verdict-changes")
                            .label("Request changes: another round before it commits")
                            .checked(self.verdict == Verdict::RequestChanges)
                            .on_click(pick(Verdict::RequestChanges)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(primary(
                        "submit-send",
                        if sending {
                            "Sending…".into()
                        } else {
                            "Submit".into()
                        },
                        blocked,
                        cx.listener(|this, _, _, cx| this.submit(cx)),
                    ))
                    .child(button("submit-cancel").child("Back").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.page = Page::Compare;
                            cx.notify();
                        },
                    ))),
            );
        if let Some(error) = error {
            page = page.child(div().text_sm().text_color(theme::error()).child(error));
        }
        page = page.child(label(match review.drafts.len() {
            0 => "No comments",
            _ => "Comments",
        }));
        for (index, comment) in review.drafts.iter().enumerate() {
            page = page.child(comment_card(
                SharedString::from(format!("submit-{index}")),
                comment,
                quotes.get(&CommentRef::Draft(index)),
                row_height,
            ));
        }
        page.into_any_element()
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let summary = ui::text(&self.summary, cx);
        let verdict = self.verdict;
        let before = self
            .review
            .read(cx)
            .review
            .as_ref()
            .map_or(0, |r| r.reviews.len());
        self.submitted = Some(before);
        self.review
            .update(cx, |review, cx| review.send(verdict, summary, cx));
        cx.notify();
    }

    /// Every review sent, newest first, each with all its comments as sent.
    fn past_reviews(
        &self,
        review: &Review,
        quotes: &HashMap<CommentRef, Snippet>,
        row_height: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut list = div()
            .id("past-reviews")
            .px_2()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2();
        if review.reviews.is_empty() {
            return list
                .child(
                    div()
                        .text_color(theme::fg_dim())
                        .child("No review has been sent yet."),
                )
                .into_any_element();
        }
        for (position, sent) in review.reviews.iter().enumerate().rev() {
            let id = sent.id;
            let folded = self.folded(id, review);
            let count = match sent.comments.len() {
                1 => "1 comment".to_string(),
                n => format!("{n} comments"),
            };
            let from_is = match review.reviews[..position]
                .iter()
                .rev()
                .find(|earlier| earlier.to == sent.from)
            {
                Some(earlier) => format!("review {}", earlier.id.0),
                None if sent.base_label.is_empty() => "the base".into(),
                None => format!("the base, {}", sent.base_label),
            };
            list = list.child(
                ui::control(SharedString::from(format!("fold-review-{}", id.0)))
                    .flex()
                    .gap_2()
                    .text_color(theme::fg_dim())
                    .hover(|s| s.bg(theme::hover_bg()))
                    .child(if folded { "▸" } else { "▾" })
                    .child(
                        div()
                            .text_color(theme::fg())
                            .child(format!("Review {}", id.0)),
                    )
                    .child(format!("{} · {} · {count}", sent.reviewer, utc(sent.sent)))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_fold(id, cx))),
            );
            if folded {
                continue;
            }
            let mut body = div().pl_4().flex().flex_col().gap_2().child(
                div().text_sm().text_color(theme::fg_dim()).child(format!(
                    "Compared state {} ({from_is}) with state {}.",
                    sent.from.0, sent.to.0
                )),
            );
            if let Some(verdict) = sent.verdict {
                body = body.child(
                    div()
                        .text_sm()
                        .text_color(theme::fg())
                        .child(match verdict {
                            Verdict::Approve => "Approved: the agent may commit.",
                            Verdict::RequestChanges => "Changes requested.",
                        }),
                );
            }
            if !sent.summary.is_empty() {
                body = body.child(div().text_sm().child(ui::selectable(
                    SharedString::from(format!("past-summary-{}", id.0)),
                    sent.summary.clone(),
                )));
            }
            for (index, comment) in sent.comments.iter().enumerate() {
                body = body.child(comment_card(
                    SharedString::from(format!("past-{}-{index}", id.0)),
                    comment,
                    quotes.get(&CommentRef::Sent(id, index)),
                    row_height,
                ));
            }
            list = list.child(body);
        }
        list.into_any_element()
    }

    /// Compare against the ref typed beside the Ref chip; without one, go
    /// type it.
    fn use_reference(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.apply_reference(cx) {
            window.focus(&self.reference.focus_handle(cx), cx);
        }
    }

    /// Whether there was a ref typed to use.
    fn apply_reference(&mut self, cx: &mut Context<Self>) -> bool {
        let text = ui::text(&self.reference, cx);
        if text.is_empty() {
            return false;
        }
        self.review
            .update(cx, |review, cx| review.set_base(Base::Ref(text), cx));
        true
    }

    /// Keep the compare boxes in step with the review: the points it has,
    /// and the two it compares.
    fn offer_points(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(review) = self.review.read(cx).review.clone() else {
            return;
        };
        let offered = (
            from_points(&review),
            to_points(&review),
            Some(review.view.clone()),
        );
        if offered == self.offered {
            return;
        }
        for (select, options, point) in [
            (&self.from, &offered.0, &review.view.from),
            (&self.to, &offered.1, &review.view.to),
        ] {
            select.update(cx, |select, cx| {
                select.set_items(PointList::new(options.clone()), window, cx);
                select.set_selected_value(point, window, cx);
            });
        }
        self.offered = offered;
    }

    fn start(&mut self, what: Writing, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let text = text.to_string();
        let input = cx.new(|cx| {
            let mut state = TextareaState::new(window, cx)
                .placeholder("Comment… (ctrl-enter saves)")
                .auto_grow(2, 12)
                .soft_wrap(true);
            if !text.is_empty() {
                state.set_value(text, window, cx);
            }
            state
        });
        let submit = cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
            if let InputEvent::PressEnter {
                secondary: true, ..
            } = event
            {
                this.save(cx);
            }
        });
        window.focus(&input.focus_handle(cx), cx);
        self.editor = Some(Editor {
            what,
            input,
            _submit: submit,
        });
        cx.notify();
    }

    /// Start a comment on the lines picked in the diff.
    fn on_lines(&mut self, range: &DiffLineRange, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown) = self.review.read(cx).shown.clone() else {
            return;
        };
        let files = self.diff.read(cx).files().to_vec();
        let Some((target, place)) = target_of(range, &files, &shown) else {
            return;
        };
        self.start(Writing::New { target, place }, "", window, cx);
    }

    fn on_file(&mut self, path: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        self.start(
            Writing::New {
                target: Target::File {
                    path: path.to_string(),
                },
                place: Place::File(path),
            },
            "",
            window,
            cx,
        );
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.take() else {
            return;
        };
        let body = ui::text(&editor.input, cx);
        if body.is_empty() {
            cx.notify();
            return;
        }
        self.review.update(cx, |review, cx| match editor.what {
            Writing::New { target, .. } => review.comment(target, body, cx),
            Writing::Edit(index) => review.edit_draft(index, body, cx),
        });
        cx.notify();
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        self.editor = None;
        cx.notify();
    }

    fn toolbar(&self, review: &Review, busy: bool, cx: &mut Context<Self>) -> Div {
        let base = &review.base.base;
        // Three groups that wrap as wholes, so no label is left on a line
        // without what it labels.
        let group = || div().flex().flex_none().items_center().gap_1();
        let mut row = group().child(label("Base"));
        // The default branch by its name, once a refresh has asked the
        // project what it is.
        let default_branch = self
            .review
            .read(cx)
            .default_branch
            .clone()
            .unwrap_or_else(|| "Default branch".into());
        for (id, title, choice) in [
            ("base-pr", "PR base".to_string(), Base::PullRequest),
            ("base-default", default_branch, Base::DefaultBranch),
            ("base-head", "HEAD".to_string(), Base::Head),
        ] {
            let picked = *base == choice;
            row = row.child(chip(id, picked).child(title).on_click(cx.listener(
                move |this, _, _, cx| {
                    let choice = choice.clone();
                    this.review
                        .update(cx, |review, cx| review.set_base(choice, cx));
                },
            )));
        }
        let is_ref = matches!(base, Base::Ref(_));
        row = row
            .child(
                chip("base-ref", is_ref)
                    .child(match base {
                        Base::Ref(reference) => format!("Ref {reference}"),
                        _ => "Ref".into(),
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.use_reference(window, cx))),
            )
            .child(div().w_32().child(ui::field(&self.reference)));

        let bases = row;
        let compare = group()
            .child(label("From"))
            .child(
                div()
                    .w_40()
                    .child(Select::new(&self.from).small().cleanable(false)),
            )
            .child(label("To"))
            .child(
                div()
                    .w_40()
                    .child(Select::new(&self.to).small().cleanable(false)),
            );
        let mut row = group().child(
            button("review-refresh")
                .child(if busy { "Refreshing…" } else { "Refresh" })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.review.update(cx, |review, cx| review.refresh(cx));
                })),
        );
        let split = self.split;
        row = row.child(
            button("review-split")
                .child(if split { "Unified" } else { "Split" })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.split = !this.split;
                    let mode = if this.split {
                        DiffMode::Split
                    } else {
                        DiffMode::Unified
                    };
                    this.diff.update(cx, |diff, cx| diff.set_mode(mode, cx));
                    cx.notify();
                })),
        );
        let title = match review.drafts.len() {
            0 => "Submit review…".to_string(),
            n => format!("Submit review ({n})…"),
        };
        let actions = row.child(primary(
            "review-submit",
            title,
            review
                .commenting()
                .not()
                .then_some("only a comparison to Current is reviewed"),
            cx.listener(|this, _, _, cx| {
                this.page = Page::Submit;
                cx.notify();
            }),
        ));
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x_4()
            .gap_y_1()
            .child(bases)
            .child(compare)
            .child(div().flex_1())
            .child(actions)
    }

    fn notes(&self, cx: &App) -> Vec<(SharedString, gpui::Hsla)> {
        let agent = self.review.read(cx);
        let mut notes = Vec::new();
        let mut say = |text: String, color| notes.push((SharedString::from(text), color));
        if let Some(error) = &agent.unreadable {
            say(
                format!("The saved review cannot be read, and is left as it is: {error}"),
                theme::error(),
            );
        }
        if let Some(error) = &agent.error {
            say(error.clone(), theme::error());
        }
        if let Some(error) = &self.parse_error {
            say(error.clone(), theme::error());
        }
        if let Some(error) = &agent.base_error {
            say(format!("No base: {error}"), theme::warn());
        }
        if let Some(note) = agent
            .review
            .as_ref()
            .and_then(|review| review.base.resolved.as_ref())
            .and_then(|base| base.note.clone())
        {
            say(note, theme::warn());
        }
        if !self.mcp.connected(&agent.agent, cx) {
            say(
                "Not connected: the agent receives reviews over harmonium's MCP server, which its \
                 session has not started. It needs the harmonium environment, a command that uses \
                 \"${HARMONIUM_MCP_CLAUDE_FLAGS[@]}\", and a running session."
                    .into(),
                theme::warn(),
            );
        }
        if let Some(shown) = &agent.shown {
            if !shown.diff.not_comparable.is_empty() {
                let paths: Vec<String> = shown
                    .diff
                    .not_comparable
                    .iter()
                    .map(|path| format!("{} ({})", path.path, reason(path.reason)))
                    .collect();
                say(
                    format!(
                        "Not compared, their content was not kept: {}",
                        paths.join(", ")
                    ),
                    theme::fg_dim(),
                );
            }
        }
        if let Some(notice) = &agent.notice {
            say(notice.clone(), theme::ok());
        }
        notes
    }
}

fn reason(reason: super::state::OmitReason) -> &'static str {
    match reason {
        super::state::OmitReason::TooLarge => "over 10 MB",
        super::state::OmitReason::NotAFile => "not a regular file",
    }
}

fn label(text: &'static str) -> Div {
    div().text_sm().text_color(theme::fg_dim()).child(text)
}

fn chip(id: impl Into<gpui::ElementId>, picked: bool) -> Stateful<Div> {
    ui::control(id)
        .bg(if picked {
            theme::accent()
        } else {
            theme::selected_bg()
        })
        .border_color(if picked {
            theme::accent()
        } else {
            theme::border()
        })
        .text_color(if picked {
            theme::panel_bg()
        } else {
            theme::fg()
        })
        .hover(|s| s.opacity(0.85))
}

/// A comment as a list shows it: where it is, the code it quotes, what it
/// says.
fn comment_card(
    id: SharedString,
    comment: &Comment,
    quote: Option<&Snippet>,
    row_height: gpui::Pixels,
) -> AnyElement {
    div()
        .p_2()
        .flex()
        .flex_col()
        .gap_1()
        .rounded(theme::CORNER_RADIUS)
        .border_1()
        .border_color(theme::border())
        .bg(theme::panel_bg())
        .child(
            div()
                .text_xs()
                .text_color(theme::fg())
                .child(location(&comment.target)),
        )
        .when_some(quote, |card, quote| {
            card.child(small_diff(quote, row_height))
        })
        .child(
            div()
                .text_sm()
                .child(ui::selectable(id, comment.body.clone())),
        )
        .into_any_element()
}

/// The button that does what the page is for, greyed out with the reason
/// when it cannot.
fn primary(
    id: &'static str,
    title: String,
    blocked: Option<&'static str>,
    click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let button = ui::control(id).px_3().child(title);
    match blocked {
        None => button
            .bg(theme::accent())
            .border_color(theme::accent())
            .text_color(theme::panel_bg())
            .hover(|s| s.opacity(0.9))
            .on_click(click),
        Some(why) => button
            .border_color(theme::border())
            .text_color(theme::fg_dim())
            .cursor_default()
            .tooltip(move |window, cx| {
                gpui_component::tooltip::Tooltip::new(why).build(window, cx)
            }),
    }
}

fn button(id: impl Into<gpui::ElementId>) -> Stateful<Div> {
    ui::control(id)
        .border_color(theme::border())
        .text_color(theme::fg())
        .hover(|s| s.bg(theme::hover_bg()))
}

/// A comment as the tab draws it.
#[derive(Clone)]
struct Card {
    at: CommentRef,
    heading: String,
    body: String,
    outdated: Option<(Outdated, Vec<String>, String)>,
    opened: bool,
    sent: bool,
    /// For an outdated comment opened: the lines it was on, and what
    /// became of them, each drawn as a diff.
    quoted: Option<Snippet>,
    change: Option<Snippet>,
    /// What the quote is drawn from: the file and where in it.
    target: Target,
}

/// A small diff drawn inside a card, and how many rows it has.
#[derive(Clone)]
struct Snippet {
    state: Entity<DiffState>,
    rows: usize,
}

/// What the cards and the editor need while the diff draws them.
struct Drawn {
    tab: WeakEntity<ReviewTab>,
    cards: HashMap<SharedString, Card>,
    row_height: gpui::Pixels,
    editor: Option<(Writing, Entity<TextareaState>)>,
}

impl Render for ReviewTab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.offer_points(window, cx);
        let agent = self.review.read(cx);
        let (review, busy, shown, unreadable) = (
            agent.review.clone(),
            agent.busy,
            agent.shown.clone(),
            agent.unreadable.is_some(),
        );
        let Some(review) = review else {
            let text = if unreadable {
                "The saved review cannot be read."
            } else {
                "Reading the review…"
            };
            return div()
                .size_full()
                .px_2()
                .py_1()
                .text_color(theme::fg_dim())
                .children(
                    self.notes(cx)
                        .into_iter()
                        .map(|(text, color)| div().text_sm().text_color(color).child(text)),
                )
                .child(text)
                .into_any_element();
        };
        let files = self.diff.read(cx).files().to_vec();
        let commenting = review.commenting();
        // A comment on a file the filter hides is hidden with it.
        let filter = ui::text(&self.filter, cx).to_lowercase();
        let all_files = &self.files;
        let names = |file: &DiffFile, path: &str| {
            file.path().as_ref() == path || file.original_path().is_some_and(|p| p.as_ref() == path)
        };
        let filtered_out = |target: &Target| match target {
            Target::Lines { path, .. } | Target::File { path } => {
                all_files.iter().any(|file| names(file, path))
                    && !all_files
                        .iter()
                        .any(|file| names(file, path) && passes(file, &filter))
            }
            Target::Overall => false,
        };
        let diff_state = self.diff.read(cx);
        let has_line = |position: &DiffLinePosition| diff_state.has_line(position);

        // Every comment, placed.
        let mut panel: Vec<(SharedString, Card)> = Vec::new();
        let mut cards: HashMap<SharedString, Card> = HashMap::new();
        let mut annotations = Vec::new();
        if let Some(shown) = &shown {
            for (at, anchor) in &shown.anchors {
                let Some((comment, heading, sent)) = describe(&review, *at) else {
                    continue;
                };
                // Of the reviews sent, only the one compared from: whether
                // what it asked for was done is what such a comparison is for.
                if let CommentRef::Sent(id, _) = at {
                    if compared_from(&review) != Some(*id) {
                        continue;
                    }
                }
                let editing = matches!(
                    self.editor.as_ref().map(|editor| &editor.what),
                    Some(Writing::Edit(index)) if CommentRef::Draft(*index) == *at
                );
                if editing {
                    // Drawn as the editor instead.
                    let placed = place(anchor, &comment.target, &files, &has_line);
                    push(
                        &mut annotations,
                        &mut panel,
                        &mut cards,
                        "editor".into(),
                        placed,
                        None,
                    );
                    continue;
                }
                let outdated = match anchor {
                    Anchor::Outdated { reason, change, .. } => {
                        Some((*reason, comment.code.clone(), change.clone()))
                    }
                    _ => None,
                };
                let card = Card {
                    at: *at,
                    heading,
                    body: comment.body.clone(),
                    outdated,
                    opened: self.opened.contains(at),
                    quoted: None,
                    change: None,
                    target: comment.target.clone(),
                    sent,
                };
                let id = SharedString::from(id_of(*at));
                let placed = place(anchor, &comment.target, &files, &has_line);
                if !shown_here(&placed, &comment.target, sent) || filtered_out(&comment.target) {
                    continue;
                }
                push(
                    &mut annotations,
                    &mut panel,
                    &mut cards,
                    id,
                    placed,
                    Some(card),
                );
            }
        }
        if let Some(Editor {
            what: Writing::New { place, .. },
            ..
        }) = &self.editor
        {
            let place = match place {
                Place::Line(position) if !has_line(position) => Place::Panel,
                other => other.clone(),
            };
            push(
                &mut annotations,
                &mut panel,
                &mut cards,
                "editor".into(),
                place,
                None,
            );
        }

        // The opened outdated comments' quotes and changes, as diffs: made
        // once per text and kept while the comment stays open.
        let mut kept = HashMap::new();
        for card in cards.values_mut() {
            let Some((_, code, change)) = card.outdated.clone().filter(|_| card.opened) else {
                continue;
            };
            let texts = [
                ("quoted", quote_patch(&card.target, &code)),
                ("change", Some(change).filter(|change| !change.is_empty())),
            ];
            for (kind, text) in texts {
                let Some(text) = text else {
                    continue;
                };
                let key = (card.at, kind);
                let snippet = match self.snippets.remove(&key) {
                    Some((held, snippet)) if held == text => snippet,
                    _ => snippet(&text, cx),
                };
                match kind {
                    "quoted" => card.quoted = Some(snippet.clone()),
                    _ => card.change = Some(snippet.clone()),
                }
                kept.insert(key, (text, snippet));
            }
        }
        // The quotes of the past reviews shown open, or of the drafts about
        // to be submitted, the same way.
        let mut past_quotes: HashMap<CommentRef, Snippet> = HashMap::new();
        if self.page == Page::Submit {
            for (index, comment) in review.drafts.iter().enumerate() {
                let Some(text) = quote_patch(&comment.target, &comment.code) else {
                    continue;
                };
                let at = CommentRef::Draft(index);
                let key = (at, "submit");
                let snippet = match self.snippets.remove(&key) {
                    Some((held, snippet)) if held == text => snippet,
                    _ => snippet(&text, cx),
                };
                past_quotes.insert(at, snippet.clone());
                kept.insert(key, (text, snippet));
            }
        }
        if self.page == Page::Past {
            for sent in &review.reviews {
                if self.folded(sent.id, &review) {
                    continue;
                }
                for (index, comment) in sent.comments.iter().enumerate() {
                    let Some(text) = quote_patch(&comment.target, &comment.code) else {
                        continue;
                    };
                    let at = CommentRef::Sent(sent.id, index);
                    let key = (at, "past");
                    let snippet = match self.snippets.remove(&key) {
                        Some((held, snippet)) if held == text => snippet,
                        _ => snippet(&text, cx),
                    };
                    past_quotes.insert(at, snippet.clone());
                    kept.insert(key, (text, snippet));
                }
            }
        }
        self.snippets = kept;
        let row_height = window.line_height();

        let drawn = Rc::new(Drawn {
            tab: cx.entity().downgrade(),
            cards,
            row_height,
            editor: self
                .editor
                .as_ref()
                .map(|editor| (editor.what.clone(), editor.input.clone())),
        });

        // The pages' tabs run edge to edge under the agent's, as a row of
        // the same kind; what is under them sits close, with little room
        // around it.
        let tabs = // Submitting is a step of the comparison, so its tab stays on.
            TabBar::new("review-pages")
                .underline()
                .small()
                .pl_2()
                .selected_index(match self.page {
                    Page::Compare | Page::Submit => 0,
                    Page::Past => 1,
                })
                .child(
                    TabLabel {
                        title: "Compare".into(),
                        ..TabLabel::default()
                    }
                    .tab(),
                )
                .child(
                    TabLabel {
                        title: "Past reviews".into(),
                        badge: u32::try_from(review.reviews.len()).ok().filter(|n| *n > 0),
                        attention: false,
                    }
                    .tab(),
                )
                .on_click(cx.listener(|this, index: &usize, _, cx| {
                    this.page = if *index == 1 {
                        Page::Past
                    } else {
                        Page::Compare
                    };
                    cx.notify();
                }));
        let page = |tabs, content: Div| {
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(tabs)
                // The line under the agent's tabs, under these too.
                .child(div().h_px().bg(theme::border()))
                .child(content)
                .into_any_element()
        };
        // Text and controls get room at the sides; the diff runs to the
        // edges.
        let mut column = div().flex_1().min_h_0().flex().flex_col().gap_1().pt_1();

        if self.page == Page::Past {
            let content = column.child(self.past_reviews(&review, &past_quotes, row_height, cx));
            return page(tabs, content);
        }
        if self.page == Page::Submit {
            let content =
                column.child(self.submit_page(&review, &past_quotes, row_height, window, cx));
            return page(tabs, content);
        }
        column = column.child(div().px_2().child(self.toolbar(&review, busy, cx)));
        for (text, color) in self.notes(cx) {
            column = column.child(div().px_2().text_sm().text_color(color).child(text));
        }

        // The panel above the diff: overall comments and those with
        // nowhere in it to go, the drafts first and then each review sent,
        // newest first, each folding away with its comments.
        let tab = cx.entity().downgrade();
        let mut top = div().flex().flex_col().gap_1().child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(label("Drafts"))
                .child(div().flex_1())
                .when(!commenting, |row| {
                    row.child(
                        div()
                            .text_sm()
                            .text_color(theme::fg_dim())
                            .child("Comments are written comparing to Current."),
                    )
                }),
        );
        for (id, card) in &panel {
            if let CommentRef::Draft(_) = card.at {
                top = top.child(draw(&drawn, id, false));
            }
        }
        // The review compared from: its comments with no place in the diff.
        if let Some(from) = compared_from(&review) {
            let rest: Vec<_> = panel
                .iter()
                .filter(|(_, card)| matches!(card.at, CommentRef::Sent(id, _) if id == from))
                .collect();
            if !rest.is_empty() {
                top = top.child(label("Review compared from"));
                for (id, _) in rest {
                    top = top.child(draw(&drawn, id, false));
                }
            }
        }
        column = column.child(top.px_2());

        let body: AnyElement = match &shown {
            None if busy => div()
                .px_2()
                .text_color(theme::fg_dim())
                .child("Comparing…")
                .into_any_element(),
            None => div()
                .px_2()
                .text_color(theme::fg_dim())
                .child("Nothing to compare yet: the base or the code has not been captured.")
                .into_any_element(),
            Some(shown) if shown.diff.patch.is_empty() => div()
                .px_2()
                .text_color(theme::fg_dim())
                .child(no_changes(&review, shown))
                .into_any_element(),
            Some(_) => {
                let annotate = drawn.clone();
                let on_file = tab.clone();
                let on_lines = tab.clone();
                let mut diff = Diff::new(&self.diff)
                    .annotations(annotations)
                    .render_annotation(move |annotation, _, _| {
                        draw(&annotate, annotation.id_string(), true)
                    });
                // Comments are written on the code the agent works on now.
                if commenting {
                    diff = diff
                        .on_add_annotation(move |range, window, cx| {
                            on_lines
                                .update(cx, |this, cx| this.on_lines(range, window, cx))
                                .ok();
                        })
                        .render_header_suffix(move |file, _, _| {
                            let path = file.path().clone();
                            let tab = on_file.clone();
                            // Part of the header line, not a control set on it.
                            div()
                                .id(SharedString::from(format!("comment-file-{path}")))
                                .px_1()
                                .text_xs()
                                .text_color(theme::fg_dim())
                                .cursor_pointer()
                                .hover(|s| s.text_color(theme::accent()))
                                .child("Comment")
                                .on_click(move |_: &ClickEvent, window, cx| {
                                    let path = path.clone();
                                    tab.update(cx, |this, cx| this.on_file(path, window, cx))
                                        .ok();
                                })
                        });
                }
                diff.into_any_element()
            }
        };
        let content = column
            .child(
                div()
                    .px_2()
                    .child(div().w_64().child(ui::field(&self.filter))),
            )
            .child(div().flex_1().min_h_0().overflow_hidden().child(body));
        page(tabs, content)
    }
}

fn no_changes(review: &Review, shown: &Shown) -> String {
    format!(
        "No changes from {} to {} (code as of {}).",
        point_label(review, &review.view.from).to_lowercase(),
        point_label(review, &review.view.to).to_lowercase(),
        utc(shown.taken)
    )
}

/// A point as the compare boxes name it.
fn point_label(review: &Review, point: &Point) -> String {
    match point {
        Point::Base => match &review.base.resolved {
            Some(base) => format!("Base ({})", base.label),
            None => "Base".into(),
        },
        Point::Ref(name) => format!("Ref {name}"),
        Point::Review(id) => format!("Review {}", id.0),
        Point::LastReview => match review.reviews.last() {
            Some(last) => format!("Last review (Review {})", last.id.0),
            None => "Last review".into(),
        },
        Point::Current => "Current".into(),
    }
}

fn option(review: &Review, point: Point) -> PointOption {
    PointOption {
        label: point_label(review, &point).into(),
        point,
    }
}

/// What the From box offers: the base, each review sent, newest first,
/// and the ref compared from, if one is. Not the current code: nothing
/// comes after it.
pub fn from_points(review: &Review) -> Vec<PointOption> {
    let mut points = vec![option(review, Point::Base)];
    // Whichever review is the newest: keeps the changes since the last
    // review in sight as reviews go on.
    if !review.reviews.is_empty() {
        points.push(option(review, Point::LastReview));
    }
    if let Point::Ref(_) = &review.view.from {
        points.push(option(review, review.view.from.clone()));
    }
    points.extend(
        review
            .reviews
            .iter()
            .rev()
            .map(|sent| option(review, Point::Review(sent.id))),
    );
    points
}

/// The review the comparison runs from, if it runs from one.
fn compared_from(review: &Review) -> Option<ReviewId> {
    match review.view.from {
        Point::Review(id) => Some(id),
        Point::LastReview => review.reviews.last().map(|last| last.id),
        _ => None,
    }
}

/// What the To box offers: the points after the one compared from, the
/// current code first.
pub fn to_points(review: &Review) -> Vec<PointOption> {
    let after = review.order(&review.view.from);
    let mut points = vec![option(review, Point::Current)];
    if let Point::Ref(_) = &review.view.to {
        points.push(option(review, review.view.to.clone()));
    }
    points.extend(
        review
            .reviews
            .iter()
            .rev()
            .map(|sent| Point::Review(sent.id))
            .filter(|point| review.order(point) > after)
            .map(|point| option(review, point)),
    );
    points
}

#[derive(Clone, Debug, PartialEq)]
pub struct PointOption {
    label: SharedString,
    point: Point,
}

impl SelectItem for PointOption {
    type Value = Point;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.point
    }
}

/// The points a compare box offers, narrowed by what is typed in its
/// search, which is also offered as a ref of its own.
#[derive(Clone, Debug, Default, PartialEq)]
struct PointList {
    all: Vec<PointOption>,
    shown: Vec<PointOption>,
}

impl PointList {
    fn new(all: Vec<PointOption>) -> Self {
        Self {
            shown: all.clone(),
            all,
        }
    }
}

/// `all` narrowed to what `query` names, led by `query` itself as a ref.
pub fn matching(all: &[PointOption], query: &str) -> Vec<PointOption> {
    let query = query.trim();
    if query.is_empty() {
        return all.to_vec();
    }
    let lower = query.to_lowercase();
    let mut shown: Vec<PointOption> = all
        .iter()
        .filter(|option| option.label.to_lowercase().contains(&lower))
        .cloned()
        .collect();
    let typed = Point::Ref(query.to_string());
    if !shown.iter().any(|option| option.point == typed) {
        shown.insert(
            0,
            PointOption {
                label: format!("Ref {query}").into(),
                point: typed,
            },
        );
    }
    shown
}

impl SelectDelegate for PointList {
    type Item = PointOption;

    fn items_count(&self, _: usize) -> usize {
        self.shown.len()
    }

    fn item(&self, ix: IndexPath) -> Option<&Self::Item> {
        self.shown.get(ix.row)
    }

    fn position<V>(&self, value: &V) -> Option<IndexPath>
    where
        Self::Item: SelectItem<Value = V>,
        V: PartialEq,
    {
        self.shown
            .iter()
            .position(|option| option.value() == value)
            .map(|ix| IndexPath::default().row(ix))
    }

    fn perform_search(&mut self, query: &str, _: &mut Window, _: &mut App) -> gpui::Task<()> {
        self.shown = matching(&self.all, query);
        gpui::Task::ready(())
    }
}

type PointSelect = SelectState<PointList>;

fn push(
    annotations: &mut Vec<DiffAnnotation>,
    panel: &mut Vec<(SharedString, Card)>,
    cards: &mut HashMap<SharedString, Card>,
    id: SharedString,
    place: Place,
    card: Option<Card>,
) {
    match place {
        Place::Line(position) => annotations.push(DiffAnnotation::line(id.clone(), position)),
        Place::File(path) => annotations.push(DiffAnnotation::file(id.clone(), path)),
        Place::Panel => panel.push((id.clone(), card.clone().unwrap_or_else(placeholder))),
    }
    if let Some(card) = card {
        cards.insert(id, card);
    }
}

fn placeholder() -> Card {
    Card {
        at: CommentRef::Draft(usize::MAX),
        heading: String::new(),
        body: String::new(),
        outdated: None,
        opened: false,
        sent: false,
        quoted: None,
        change: None,
        target: Target::Overall,
    }
}

trait IdString {
    fn id_string(&self) -> SharedString;
}

impl IdString for DiffAnnotation {
    fn id_string(&self) -> SharedString {
        match self.id() {
            gpui::ElementId::Name(name) => name.clone(),
            other => other.to_string().into(),
        }
    }
}

fn id_of(at: CommentRef) -> String {
    match at {
        CommentRef::Draft(index) => format!("draft-{index}"),
        CommentRef::Sent(review, index) => format!("sent-{}-{index}", review.0),
    }
}

/// The comment at `at`, where it is, and whether it was sent.
fn describe(review: &Review, at: CommentRef) -> Option<(Comment, String, bool)> {
    let (comment, sent) = match at {
        CommentRef::Draft(index) => (review.drafts.get(index)?, false),
        CommentRef::Sent(id, index) => (review.review(id)?.comments.get(index)?, true),
    };
    Some((comment.clone(), location(&comment.target), sent))
}

/// Where a comment is, as its card heads it: the file, and the lines in it.
fn location(target: &Target) -> String {
    match target {
        Target::Lines {
            path, start, end, ..
        } if start == end => format!("{path}:{start}"),
        Target::Lines {
            path, start, end, ..
        } => format!("{path}:{start}–{end}"),
        Target::File { path } => path.clone(),
        Target::Overall => "Overall".into(),
    }
}

/// What a card or the editor sits in. In the diff, nothing of its own: it
/// runs on in the diff's background, marked by a bar on its left. Elsewhere,
/// a box.
fn frame(card: Div, in_diff: bool, mark: gpui::Hsla) -> Div {
    let card = card.flex().flex_col().gap_1();
    if in_diff {
        card.pl_2().pr_1().py_1().border_l_2().border_color(mark)
    } else {
        card.p_2()
            .rounded(theme::CORNER_RADIUS)
            .border_1()
            .border_color(mark)
            .bg(theme::panel_bg())
    }
}

/// A card or the editor, as the diff or the panel shows it. A sent comment
/// in the diff says which review it was in; under its review in the panel
/// it need not.
fn draw(drawn: &Rc<Drawn>, id: impl AsRef<str>, in_diff: bool) -> AnyElement {
    let id = id.as_ref();
    if id == "editor" {
        let Some((_, input)) = &drawn.editor else {
            return div().into_any_element();
        };
        let (save, cancel) = (drawn.tab.clone(), drawn.tab.clone());
        return frame(div(), in_diff, theme::accent())
            .child(ui::field(input))
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(
                        button("editor-save")
                            .child("Save")
                            .on_click(move |_, _, cx| {
                                save.update(cx, |this, cx| this.save(cx)).ok();
                            }),
                    )
                    .child(
                        button("editor-cancel")
                            .child("Cancel")
                            .on_click(move |_, _, cx| {
                                cancel.update(cx, |this, cx| this.cancel(cx)).ok();
                            }),
                    ),
            )
            .into_any_element();
    }
    let Some(card) = drawn.cards.get(id) else {
        return div().into_any_element();
    };
    let mut heading = div()
        .flex()
        .items_center()
        .gap_2()
        .text_xs()
        .text_color(theme::fg_dim())
        .when_some(
            match card.at {
                CommentRef::Sent(review, _) if in_diff => Some(review),
                _ => None,
            },
            |heading, review| heading.child(format!("review {}", review.0)),
        )
        .child(div().text_color(theme::fg()).child(card.heading.clone()));
    if let Some((reason, _, _)) = &card.outdated {
        heading = heading.child(div().text_color(theme::warn()).child(match reason {
            Outdated::Changed => "outdated: the lines changed",
            Outdated::FileGone => "outdated: the file is gone",
            Outdated::NotComparable => "outdated: the file is not compared",
        }));
    }
    heading = heading.child(div().flex_1());
    let at = card.at;
    if card.outdated.is_some() {
        let tab = drawn.tab.clone();
        heading = heading.child(
            button(SharedString::from(format!("{id}-open")))
                .child(if card.opened { "Hide" } else { "Show" })
                .on_click(move |_, _, cx| {
                    tab.update(cx, |this, cx| {
                        if !this.opened.remove(&at) {
                            this.opened.insert(at);
                        }
                        cx.notify();
                    })
                    .ok();
                }),
        );
    }
    if let CommentRef::Draft(index) = at {
        let (edit, delete) = (drawn.tab.clone(), drawn.tab.clone());
        let body = card.body.clone();
        heading = heading
            .child(
                button(SharedString::from(format!("{id}-edit")))
                    .child("Edit")
                    .on_click(move |_, window, cx| {
                        let body = body.clone();
                        edit.update(cx, |this, cx| {
                            this.start(Writing::Edit(index), &body, window, cx)
                        })
                        .ok();
                    }),
            )
            .child(
                button(SharedString::from(format!("{id}-delete")))
                    .child("Delete")
                    .on_click(move |_, _, cx| {
                        delete
                            .update(cx, |this, cx| {
                                this.review
                                    .update(cx, |review, cx| review.delete_draft(index, cx));
                            })
                            .ok();
                    }),
            );
    }
    let mark = if card.sent {
        theme::border()
    } else {
        theme::accent()
    };
    let mut card_box = frame(div(), in_diff, mark)
        .when(card.sent, |card| card.opacity(0.7))
        .child(heading)
        .child(div().text_sm().child(ui::selectable(
            SharedString::from(format!("{id}-body")),
            card.body.clone(),
        )));
    if card.opened {
        for (title, snippet) in [
            ("Commented on", &card.quoted),
            ("Changed since", &card.change),
        ] {
            if let Some(snippet) = snippet {
                card_box = card_box
                    .child(label(title))
                    .child(small_diff(snippet, drawn.row_height));
            }
        }
    }
    card_box.into_any_element()
}

/// A small diff of `patch`, for inside a card.
fn snippet(patch: &str, cx: &mut Context<ReviewTab>) -> Snippet {
    let files = DiffFile::parse(patch).unwrap_or_default();
    // A file's rows: its hunks' lines and their headers, the most a card
    // shows before it scrolls.
    let rows = patch
        .lines()
        .skip_while(|line| !line.starts_with("@@"))
        .count();
    let state = cx.new(|cx| DiffState::new(files, cx).with_context_lines(None));
    Snippet { state, rows }
}

fn small_diff(snippet: &Snippet, row_height: gpui::Pixels) -> AnyElement {
    let rows = snippet.rows.clamp(1, 16) as f32;
    div()
        .h(row_height * (rows + 0.5))
        .rounded(theme::CORNER_RADIUS)
        .border_1()
        .border_color(theme::border())
        .overflow_hidden()
        .child(
            Diff::new(&snippet.state)
                .header_visible(false)
                .sticky_header(false)
                .hunk_separator(DiffHunkSeparator::Simple),
        )
        .into_any_element()
}

/// The lines a comment quotes as a diff of unchanged lines, numbered as
/// they were and highlighted as the file's language is.
fn quote_patch(target: &Target, code: &[String]) -> Option<String> {
    let Target::Lines { path, start, .. } = target else {
        return None;
    };
    if code.is_empty() {
        return None;
    }
    let count = code.len();
    let mut patch = format!(
        "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -{start},{count} +{start},{count} @@\n"
    );
    for line in code {
        patch.push(' ');
        patch.push_str(line);
        patch.push('\n');
    }
    Some(patch)
}

/// Whether `file` is one the filter `lower`, in lower case, lets through:
/// its path, or the one it had before a rename, has it in it.
pub fn passes(file: &DiffFile, lower: &str) -> bool {
    [
        Some(file.path()),
        file.original_path(),
        file.modified_path(),
    ]
    .into_iter()
    .flatten()
    .any(|path| path.to_lowercase().contains(lower))
}

/// Whether a comment placed at `place` is shown in this comparison. One
/// sent about code the comparison does not have is left out: it is shown
/// where its code is. A draft always is, because it waits on the user, and
/// so is a comment on the whole change.
pub fn shown_here(place: &Place, target: &Target, sent: bool) -> bool {
    !sent || *place != Place::Panel || *target == Target::Overall
}

/// Where a comment goes in the tab: under its line or file when the diff
/// has them, else in the panel above it.
pub fn place(
    anchor: &Anchor,
    target: &Target,
    files: &[DiffFile],
    has_line: &dyn Fn(&DiffLinePosition) -> bool,
) -> Place {
    let file = |path: &str| -> Option<SharedString> {
        files
            .iter()
            .find(|file| {
                file.path().as_ref() == path
                    || file.original_path().is_some_and(|p| p.as_ref() == path)
                    || file.modified_path().is_some_and(|p| p.as_ref() == path)
            })
            .map(|file| file.path().clone())
    };
    let line = |side: Side, path: &str, line: u32| -> Place {
        let Some(found) = file(path) else {
            return Place::Panel;
        };
        let position = DiffLinePosition::new(found.clone(), side_of(side), line as usize);
        if has_line(&position) {
            Place::Line(position)
        } else {
            Place::File(found)
        }
    };
    let written = match target {
        Target::Lines { path, .. } | Target::File { path } => Some(path.as_str()),
        Target::Overall => None,
    };
    match anchor {
        Anchor::Overall => Place::Panel,
        Anchor::File { path } => file(path).map_or(Place::Panel, Place::File),
        Anchor::Lines {
            side, path, end, ..
        } => line(*side, path, *end),
        Anchor::Outdated {
            near: Some(near), ..
        } => line(near.side, &near.path, near.line),
        Anchor::Outdated { near: None, .. } => {
            written.and_then(file).map_or(Place::Panel, Place::File)
        }
    }
}

fn side_of(side: Side) -> DiffSide {
    match side {
        Side::Old => DiffSide::Original,
        Side::New => DiffSide::Modified,
    }
}

/// What a comment on lines picked in the diff is on: the state shown on
/// the side its end is on, and the path that side has.
pub fn target_of(
    range: &DiffLineRange,
    files: &[DiffFile],
    shown: &Shown,
) -> Option<(Target, Place)> {
    let side = range.end_side();
    let (start, end) = if range.side() == side {
        (
            range.start().min(range.end()),
            range.start().max(range.end()),
        )
    } else {
        (range.end(), range.end())
    };
    let file = files.iter().find(|file| file.path() == range.path())?;
    let (state, ours, path) = match side {
        DiffSide::Modified => (
            shown.to,
            Side::New,
            file.modified_path().unwrap_or(file.path()).to_string(),
        ),
        DiffSide::Original => (
            shown.from,
            Side::Old,
            file.original_path().unwrap_or(file.path()).to_string(),
        ),
    };
    let position = DiffLinePosition::new(range.path().clone(), side, end);
    Some((
        Target::Lines {
            state,
            side: ours,
            path,
            start: u32::try_from(start.max(1)).ok()?,
            end: u32::try_from(end.max(1)).ok()?,
        },
        Place::Line(position),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::anchor::Near;
    use crate::review::diff::Diff as Patch;
    use crate::review::state::StateId;

    const PATCH: &str = "diff --git a/old.rs b/new.rs\nrename from old.rs\nrename to new.rs\n--- a/old.rs\n+++ b/new.rs\n@@ -1,3 +1,3 @@\n one\n-two\n+TWO\n three\ndiff --git a/lib.rs b/lib.rs\n--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1 @@\n-a\n+b\n";

    fn files() -> Vec<DiffFile> {
        DiffFile::parse(PATCH).unwrap()
    }

    fn shown() -> Shown {
        Shown {
            from: StateId(1),
            to: StateId(2),
            diff: Patch::default(),
            anchors: Vec::new(),
            taken: 0,
        }
    }

    fn on(path: &str) -> Target {
        Target::Lines {
            state: StateId(2),
            side: Side::New,
            path: path.into(),
            start: 1,
            end: 1,
        }
    }

    #[test]
    fn comments_go_under_their_line_their_file_or_the_panel() {
        let files = files();
        let all = |_: &DiffLinePosition| true;
        let none = |_: &DiffLinePosition| false;
        let lines = Anchor::Lines {
            side: Side::New,
            path: "new.rs".into(),
            start: 2,
            end: 2,
        };
        assert_eq!(
            place(&lines, &on("new.rs"), &files, &all),
            Place::Line(DiffLinePosition::new("new.rs", DiffSide::Modified, 2))
        );
        assert_eq!(
            place(&lines, &on("new.rs"), &files, &none),
            Place::File("new.rs".into()),
            "a line the diff does not show"
        );
        let removed = Anchor::Lines {
            side: Side::Old,
            path: "old.rs".into(),
            start: 2,
            end: 2,
        };
        assert_eq!(
            place(&removed, &on("old.rs"), &files, &all),
            Place::Line(DiffLinePosition::new("new.rs", DiffSide::Original, 2)),
            "the file by its name before the rename"
        );
        assert_eq!(
            place(
                &Anchor::File {
                    path: "lib.rs".into()
                },
                &on("lib.rs"),
                &files,
                &all
            ),
            Place::File("lib.rs".into())
        );
        assert_eq!(
            place(
                &Anchor::File {
                    path: "gone.rs".into()
                },
                &on("gone.rs"),
                &files,
                &all
            ),
            Place::Panel
        );
        assert_eq!(
            place(&Anchor::Overall, &Target::Overall, &files, &all),
            Place::Panel
        );
        let near = Anchor::Outdated {
            reason: Outdated::Changed,
            near: Some(Near {
                side: Side::New,
                path: "lib.rs".into(),
                line: 1,
            }),
            change: String::new(),
        };
        assert_eq!(
            place(&near, &on("lib.rs"), &files, &all),
            Place::Line(DiffLinePosition::new("lib.rs", DiffSide::Modified, 1))
        );
        let gone = Anchor::Outdated {
            reason: Outdated::FileGone,
            near: None,
            change: String::new(),
        };
        assert_eq!(
            place(&gone, &on("lib.rs"), &files, &all),
            Place::File("lib.rs".into())
        );
        assert_eq!(place(&gone, &on("other.rs"), &files, &all), Place::Panel);
    }

    #[test]
    fn a_quote_is_drawn_as_its_lines_numbered_as_they_were() {
        let target = Target::Lines {
            state: StateId(1),
            side: Side::New,
            path: "src/lib.rs".into(),
            start: 40,
            end: 41,
        };
        let code = vec!["let a = 1;".to_string(), "let b = 2;".to_string()];
        let patch = quote_patch(&target, &code).unwrap();
        let files = DiffFile::parse(&patch).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path().as_ref(), "src/lib.rs");
        let lines: Vec<(usize, String)> = files[0]
            .source_lines()
            .map(|(position, text)| (position.line(), text.to_string()))
            .collect();
        assert_eq!(
            lines,
            [(40, "let a = 1;".into()), (41, "let b = 2;".into())]
        );
        assert_eq!(quote_patch(&Target::Overall, &code), None);
        assert_eq!(quote_patch(&target, &[]), None);
    }

    fn reviewed(sent: u32) -> Review {
        let mut review = Review::default();
        for id in 1..=sent {
            review.reviews.push(crate::review::store::SentReview {
                id: ReviewId(id),
                sent: 0,
                from: StateId(1),
                to: StateId(id + 1),
                base_label: "main".into(),
                reviewer: "T".into(),
                verdict: None,
                summary: String::new(),
                comments: Vec::new(),
            });
        }
        review
    }

    fn titles(options: &[PointOption]) -> Vec<String> {
        options
            .iter()
            .map(|option| option.label.to_string())
            .collect()
    }

    #[test]
    fn to_offers_only_what_comes_after_from_and_from_never_the_current_code() {
        let mut review = reviewed(3);
        assert_eq!(
            titles(&from_points(&review)),
            [
                "Base",
                "Last review (Review 3)",
                "Review 3",
                "Review 2",
                "Review 1"
            ]
        );
        assert_eq!(
            titles(&to_points(&review)),
            ["Current", "Review 3", "Review 2", "Review 1"]
        );
        review.view.from = Point::Review(ReviewId(2));
        assert_eq!(titles(&to_points(&review)), ["Current", "Review 3"]);
        review.view.from = Point::LastReview;
        assert_eq!(
            titles(&to_points(&review)),
            ["Current"],
            "after the newest review"
        );
        review.view.from = Point::Ref("v1".into());
        review.view.to = Point::Ref("v2".into());
        assert_eq!(
            titles(&from_points(&review)),
            [
                "Base",
                "Last review (Review 3)",
                "Ref v1",
                "Review 3",
                "Review 2",
                "Review 1"
            ]
        );
        assert_eq!(titles(&to_points(&review))[..2], ["Current", "Ref v2"]);
    }

    #[test]
    fn what_is_typed_in_a_compare_box_is_offered_as_a_ref_first() {
        let review = reviewed(2);
        let all = from_points(&review);
        assert_eq!(titles(&matching(&all, "")), titles(&all));
        assert_eq!(
            titles(&matching(&all, "review 2")),
            ["Ref review 2", "Last review (Review 2)", "Review 2"]
        );
        let typed = matching(&all, " origin/main ");
        assert_eq!(typed[0].point, Point::Ref("origin/main".into()));
        assert_eq!(typed.len(), 1);
    }

    #[test]
    fn sent_comments_on_code_not_compared_are_left_out() {
        let file = Target::File {
            path: "gone.rs".into(),
        };
        assert!(
            !shown_here(&Place::Panel, &file, true),
            "sent, nowhere to go"
        );
        assert!(
            shown_here(&Place::Panel, &file, false),
            "a draft waits on the user"
        );
        assert!(
            shown_here(&Place::Panel, &Target::Overall, true),
            "on the whole change"
        );
        assert!(shown_here(&Place::File("gone.rs".into()), &file, true));
    }

    #[test]
    fn lines_picked_are_on_the_state_shown_on_their_side() {
        let files = files();
        let after = DiffLineRange::new("new.rs", DiffSide::Modified, 3, 2);
        let (target, place) = target_of(&after, &files, &shown()).unwrap();
        assert_eq!(
            target,
            Target::Lines {
                state: StateId(2),
                side: Side::New,
                path: "new.rs".into(),
                start: 2,
                end: 3
            }
        );
        assert_eq!(
            place,
            Place::Line(DiffLinePosition::new("new.rs", DiffSide::Modified, 3)),
            "under the last line picked"
        );
        let before = DiffLineRange::new("new.rs", DiffSide::Original, 2, 2);
        let (target, _) = target_of(&before, &files, &shown()).unwrap();
        assert_eq!(
            target,
            Target::Lines {
                state: StateId(1),
                side: Side::Old,
                path: "old.rs".into(),
                start: 2,
                end: 2
            },
            "the file as the state before names it"
        );
        let across = DiffLineRange::new("new.rs", DiffSide::Original, 2, 3)
            .with_end_side(DiffSide::Modified);
        let (target, _) = target_of(&across, &files, &shown()).unwrap();
        assert!(
            matches!(
                target,
                Target::Lines {
                    side: Side::New,
                    start: 3,
                    end: 3,
                    ..
                }
            ),
            "{target:?}"
        );
        assert!(target_of(
            &DiffLineRange::new("nowhere.rs", DiffSide::Modified, 1, 1),
            &files,
            &shown()
        )
        .is_none());
    }

    #[test]
    fn the_tab_counts_drafts_in_its_badge() {
        assert_eq!(super::super::label(0).badge, None);
        assert_eq!(super::super::label(3).badge, Some(3));
        assert_eq!(super::super::label(3).title.as_ref(), "Review");
    }
}
