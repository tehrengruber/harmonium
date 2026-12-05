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
    Diff, DiffAnnotation, DiffFile, DiffLinePosition, DiffLineRange, DiffMode, DiffSide, DiffState,
};
use gpui_component::input::{InputEvent, InputState, TextareaState};
use gpui_component::select::{SearchableVec, Select, SelectEvent, SelectItem, SelectState};
use gpui_component::Sizable as _;

use super::agent::{AgentReview, CommentRef, Shown};
use super::anchor::{Anchor, Outdated};
use super::message::utc;
use super::repo::Base;
use super::store::{Comment, Point, Review, ReviewId, Side, Target, View};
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
    /// Sent reviews folded or unfolded by hand; the rest follow
    /// [`Self::folded`]'s default.
    folds: HashMap<ReviewId, bool>,
    reference: Entity<InputState>,
    /// The two ends of the comparison.
    from: Entity<PointSelect>,
    to: Entity<PointSelect>,
    /// What the boxes offer and show, as last set: they are set again only
    /// when the review changes them.
    offered: (Vec<PointOption>, Option<View>),
    editor: Option<Editor>,
    /// Outdated comments opened to show what they were on.
    opened: HashSet<CommentRef>,
    _subscriptions: Vec<Subscription>,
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
        let mut subscriptions = vec![cx.observe(&review, |this, _, cx| {
            this.sync(cx);
            cx.notify();
        })];
        subscriptions.push(cx.subscribe(&reference, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.apply_reference(cx);
            }
        }));
        let new_select = |window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| PointSelect::new(SearchableVec::from(Vec::new()), None, window, cx))
        };
        let (from, to) = (new_select(window, cx), new_select(window, cx));
        for (select, is_from) in [(&from, true), (&to, false)] {
            subscriptions.push(cx.subscribe(
                select,
                move |this, _, event: &SelectEvent<SearchableVec<PointOption>>, cx| {
                    let SelectEvent::Confirm(Some(point)) = event else {
                        return;
                    };
                    let point = *point;
                    this.review.update(cx, |review, cx| {
                        let Some(mut view) = review.review.as_ref().map(|r| r.view) else {
                            return;
                        };
                        if is_from {
                            view.from = point;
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
            offered: (Vec::new(), None),
            diff,
            shown_version: u64::MAX,
            parse_error: None,
            split: false,
            folds: HashMap::new(),
            reference,
            editor: None,
            opened: HashSet::new(),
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
        self.diff.update(cx, |diff, cx| diff.set_files(files, cx));
    }

    /// Whether sent review `id` is folded away: its comments hidden, in the
    /// panel and in the diff alike. The newest is open until said
    /// otherwise, the older ones folded.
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
        let offered = (points(&review), Some(review.view));
        if offered == self.offered {
            return;
        }
        for (select, point) in [(&self.from, review.view.from), (&self.to, review.view.to)] {
            select.update(cx, |select, cx| {
                select.set_items(SearchableVec::from(offered.0.clone()), window, cx);
                select.set_selected_value(&point, window, cx);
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

    fn on_overall(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start(
            Writing::New {
                target: Target::Overall,
                place: Place::Panel,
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
        let mut row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .child(label("Base"));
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

        row = row
            .child(div().w_3())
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
        row = row.child(div().flex_1());
        row = row.child(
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
        let drafts = review.drafts.len();
        let blocked = self.review.read(cx).cannot_send(cx);
        let title = match drafts {
            0 => "Send".to_string(),
            1 => "Send 1 comment".to_string(),
            n => format!("Send {n} comments"),
        };
        let send = ui::control("review-send").px_3().child(title);
        row.child(match blocked {
            None => send
                .bg(theme::accent())
                .border_color(theme::accent())
                .text_color(theme::panel_bg())
                .hover(|s| s.opacity(0.9))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.review.update(cx, |review, cx| review.send(cx));
                })),
            Some(why) => send
                .border_color(theme::border())
                .text_color(theme::fg_dim())
                .cursor_default()
                .tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new(why).build(window, cx)
                }),
        })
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
}

/// What the cards and the editor need while the diff draws them.
struct Drawn {
    tab: WeakEntity<ReviewTab>,
    cards: HashMap<SharedString, Card>,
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
                .p_3()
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
                if let CommentRef::Sent(id, _) = at {
                    if self.folded(*id, &review) {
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
                    sent,
                };
                let id = SharedString::from(id_of(*at));
                let placed = place(anchor, &comment.target, &files, &has_line);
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

        let drawn = Rc::new(Drawn {
            tab: cx.entity().downgrade(),
            cards,
            editor: self
                .editor
                .as_ref()
                .map(|editor| (editor.what.clone(), editor.input.clone())),
        });

        let mut column = div().size_full().flex().flex_col().gap_2().p_3();
        column = column.child(self.toolbar(&review, busy, cx));
        for (text, color) in self.notes(cx) {
            column = column.child(div().text_sm().text_color(color).child(text));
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
                .child(
                    button("review-overall")
                        .child("+ Overall")
                        .on_click(cx.listener(|this, _, window, cx| this.on_overall(window, cx))),
                ),
        );
        let in_group = |group: Option<ReviewId>| {
            panel.iter().filter(move |(_, card)| match card.at {
                CommentRef::Draft(_) => group.is_none(),
                CommentRef::Sent(id, _) => group == Some(id),
            })
        };
        for (id, _) in in_group(None) {
            top = top.child(draw(&drawn, id, false));
        }
        for sent in review.reviews.iter().rev() {
            let id = sent.id;
            let folded = self.folded(id, &review);
            let count = match sent.comments.len() {
                1 => "1 comment".to_string(),
                n => format!("{n} comments"),
            };
            top = top.child(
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
            let mut any = false;
            for (card, _) in in_group(Some(id)) {
                any = true;
                top = top.child(div().pl_4().child(draw(&drawn, card, false)));
            }
            if !any && !sent.comments.is_empty() {
                top = top.child(
                    div()
                        .pl_4()
                        .text_sm()
                        .text_color(theme::fg_dim())
                        .child("Its comments are shown in the diff."),
                );
            }
        }
        column = column.child(top);

        let body: AnyElement = match &shown {
            None if busy => div()
                .text_color(theme::fg_dim())
                .child("Comparing…")
                .into_any_element(),
            None => div()
                .text_color(theme::fg_dim())
                .child("Nothing to compare yet: the base or the code has not been captured.")
                .into_any_element(),
            Some(shown) if shown.diff.patch.is_empty() => div()
                .text_color(theme::fg_dim())
                .child(no_changes(&review, shown))
                .into_any_element(),
            Some(_) => {
                let annotate = drawn.clone();
                let on_file = tab.clone();
                let on_lines = tab.clone();
                Diff::new(&self.diff)
                    .annotations(annotations)
                    .render_annotation(move |annotation, _, _| {
                        draw(&annotate, annotation.id_string(), true)
                    })
                    .on_add_annotation(move |range, window, cx| {
                        on_lines
                            .update(cx, |this, cx| this.on_lines(range, window, cx))
                            .ok();
                    })
                    .render_header_suffix(move |file, _, _| {
                        let path = file.path().clone();
                        let tab = on_file.clone();
                        button(SharedString::from(format!("comment-file-{path}")))
                            .child("+ Comment file")
                            .on_click(move |_: &ClickEvent, window, cx| {
                                let path = path.clone();
                                tab.update(cx, |this, cx| this.on_file(path, window, cx))
                                    .ok();
                            })
                    })
                    .into_any_element()
            }
        };
        column
            .child(div().flex_1().min_h_0().overflow_hidden().child(body))
            .into_any_element()
    }
}

fn no_changes(review: &Review, shown: &Shown) -> String {
    format!(
        "No changes from {} to {} (code as of {}).",
        point_label(review, review.view.from).to_lowercase(),
        point_label(review, review.view.to).to_lowercase(),
        utc(shown.taken)
    )
}

/// A point as the compare boxes name it.
fn point_label(review: &Review, point: Point) -> String {
    match point {
        Point::Base => match &review.base.resolved {
            Some(base) => format!("Base ({})", base.label),
            None => "Base".into(),
        },
        Point::Review(id) => format!("Review {}", id.0),
        Point::Current => "Current".into(),
    }
}

/// Every point the review can compare at: the base, each review sent,
/// newest first, and the code now.
fn points(review: &Review) -> Vec<PointOption> {
    std::iter::once(Point::Base)
        .chain(
            review
                .reviews
                .iter()
                .rev()
                .map(|sent| Point::Review(sent.id)),
        )
        .chain(std::iter::once(Point::Current))
        .map(|point| PointOption {
            label: point_label(review, point).into(),
            point,
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
struct PointOption {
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

type PointSelect = SelectState<SearchableVec<PointOption>>;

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
        return div()
            .m_1()
            .p_2()
            .flex()
            .flex_col()
            .gap_1()
            .rounded(theme::CORNER_RADIUS)
            .border_1()
            .border_color(theme::accent())
            .bg(theme::panel_bg())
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
    let mut card_box = div()
        .m_1()
        .p_2()
        .flex()
        .flex_col()
        .gap_1()
        .rounded(theme::CORNER_RADIUS)
        .border_1()
        .border_color(if card.sent {
            theme::border()
        } else {
            theme::accent()
        })
        .bg(theme::panel_bg())
        .when(card.sent, |card| card.opacity(0.7))
        .child(heading)
        .child(div().text_sm().child(ui::selectable(
            SharedString::from(format!("{id}-body")),
            card.body.clone(),
        )));
    if let (Some((_, code, change)), true) = (&card.outdated, card.opened) {
        let mono = |text: String| {
            div()
                .p_1()
                .bg(theme::bg())
                .font(theme::terminal_font())
                .text_xs()
                .child(text)
        };
        if !code.is_empty() {
            card_box = card_box
                .child(label("Commented on"))
                .child(mono(code.join("\n")));
        }
        if !change.is_empty() {
            card_box = card_box
                .child(label("Changed since"))
                .child(mono(change.clone()));
        }
    }
    card_box.into_any_element()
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
