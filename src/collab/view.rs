//! The Messages tab and the settings section.

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use gpui::{
    div, list, prelude::FluentBuilder as _, px, AnyElement, AnyView, App, AppContext as _, Context,
    Entity, FocusHandle, InteractiveElement as _, IntoElement, ListAlignment, ListOffset,
    ListState, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window,
};
use gpui_component::input::InputState;
use gpui_component::scroll::{Scrollbar, ScrollbarAxis, ScrollbarMode};
use gpui_component::ActiveTheme as _;

use super::store::{
    self, Direction, Edits, EntryKind, Lasts, LoggedMessage, Period, Settings, Target,
};
use crate::extension::{AgentPicker, Host, PickerHooks, PickerRow};
use crate::paging;
use crate::state::AgentId;
use crate::{theme, thread, ui};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_component::Sizable as _;

/// Something an agent asked for that waits on the user.
pub struct Request {
    pub key: u64,
    pub view: AnyView,
}

/// One agent's tab: what it is waiting on the user for, then what it has
/// sent and received, in threads drawn as a review draws its own.
pub struct MessagesView {
    agent: AgentId,
    host: Host,
    pub requests: Vec<Request>,
    pub log: Vec<LoggedMessage>,
    /// Threads folded by hand, by the log index they start at, and how
    /// many messages each had then: one that has more since is open again.
    folds: HashMap<usize, usize>,
    texts: thread::Texts,
    /// The threads as the list was last told of them.
    threads: Vec<Vec<usize>>,
    shown: Vec<Shown>,
    /// Where the reader is, as a thread and how far into it rather than in
    /// pixels: a message moves its thread to the top, and everything
    /// between there and where it was moves with it.
    list: ListState,
    /// Held while the tab is shown, for Page Up and Page Down.
    pub focus: FocusHandle,
}

/// What a thread's drawing depends on, by the log index it starts at.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Shown {
    id: usize,
    count: usize,
    folded: bool,
}

impl MessagesView {
    pub fn new(
        agent: AgentId,
        host: Host,
        log: Vec<LoggedMessage>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            agent,
            host,
            requests: Vec::new(),
            log,
            folds: HashMap::new(),
            texts: thread::Texts::default(),
            threads: Vec::new(),
            shown: Vec::new(),
            list: ListState::new(0, ListAlignment::Top, px(200.)).measure_all(),
            focus: cx.focus_handle(),
        }
    }

    /// Bring the list up to the log and folds, keeping the reader where
    /// they were: on the newest thread when at the top, else on the thread
    /// they were in, wherever it has moved to.
    fn sync(&mut self) {
        let threads = threads(&self.log, &self.agent);
        let shown: Vec<Shown> = threads
            .iter()
            .map(|indices| Shown {
                id: indices[0],
                count: indices.len(),
                folded: self.folds.get(&indices[0]) == Some(&indices.len()),
            })
            .collect();
        self.threads = threads;
        if shown == self.shown {
            return;
        }
        let top = self.list.logical_scroll_top();
        let at_top = top == ListOffset::default();
        let anchor = self.shown.get(top.item_ix).copied();
        let (removed, inserted) = splices(&self.shown, &shown);
        for &ix in removed.iter().rev() {
            self.list.splice(ix..ix + 1, 0);
        }
        for &ix in &inserted {
            self.list.splice(ix..ix, 1);
        }
        self.shown = shown;
        if at_top {
            self.list.scroll_to(ListOffset::default());
        } else if let Some(anchor) = anchor.filter(|anchor| !self.shown.contains(anchor)) {
            // The thread read in changed, so the list let go of it.
            if let Some(item_ix) = self.shown.iter().position(|s| s.id == anchor.id) {
                self.list.scroll_to(ListOffset {
                    item_ix,
                    offset_in_item: top.offset_in_item,
                });
            }
        }
    }
}

impl Render for MessagesView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync();
        // What waits on the user is held above the threads rather than
        // scrolled with them. Each card is as tall as what it shows: a form
        // that scrolled inside a card shrunk to the tab hid what it said
        // below its fields, such as why a spawn failed. The cards scroll
        // together instead, when they are taller than the tab.
        let requests = div()
            .id("collab-requests")
            .flex()
            .flex_col()
            .min_h_0()
            .overflow_y_scroll()
            .gap_1()
            .px_2()
            .when(!self.requests.is_empty(), |requests| requests.pt_1())
            .children(self.requests.iter().map(|request| {
                div()
                    .id(("collab-request", request.key as usize))
                    .debug_selector(|| "collab-request".into())
                    .flex()
                    .flex_col()
                    .flex_none()
                    .p_2()
                    .rounded(theme::CORNER_RADIUS)
                    .border_1()
                    .border_color(theme::accent())
                    .bg(theme::raised())
                    .child(request.view.clone())
            }));
        let threads = if self.log.is_empty() {
            div().when(self.requests.is_empty(), |empty| {
                empty.px_2().py_1().child(
                    div()
                        .text_color(theme::fg_dim())
                        .text_sm()
                        .child("No messages yet."),
                )
            })
        } else {
            // The bar sits in a still box over the list: it is drawn only
            // while the threads overflow.
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(
                    list(
                        self.list.clone(),
                        cx.processor(|this, ix, _window, cx| this.thread(ix, cx)),
                    )
                    .size_full()
                    .pb_1(),
                )
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .child(
                            Scrollbar::new(&self.list)
                                .id("collab-messages-scrollbar")
                                .axis(ScrollbarAxis::Vertical)
                                .mode(ScrollbarMode::Always),
                        ),
                )
        };
        paging::pages(
            div().track_focus(&self.focus),
            self.list.clone(),
            cx.entity_id(),
        )
        .size_full()
        .flex()
        .flex_col()
        .child(requests)
        .child(threads)
    }
}

impl MessagesView {
    /// The card of the `ix`th thread, newest first.
    fn thread(&mut self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(indices) = self.threads.get(ix) else {
            return div().into_any_element();
        };
        let first = &self.log[indices[0]];
        let (peer, peer_name, peer_project) = if first.from == self.agent {
            (&first.to, &first.to_name, &first.to_project)
        } else {
            (&first.from, &first.from_name, &first.from_project)
        };
        // The peer's name leads to it while there is an agent to go to;
        // a removed one is only a name, and a request for a new agent
        // has none yet.
        let reachable = first.kind != EntryKind::SpawnRequest && self.host.has_agent(peer, cx);
        let id = indices[0];
        let count = indices.len();
        let folded = self.folds.get(&id) == Some(&count);
        let heading = thread::heading(
            format!("thread-{id}-fold"),
            "",
            folded,
            cx.listener(move |this, _, _, cx| {
                if folded {
                    this.folds.remove(&id);
                } else {
                    this.folds.insert(id, count);
                }
                cx.notify();
            }),
        );
        let who = if first.kind == EntryKind::SpawnRequest {
            div().text_color(theme::fg()).child("A new agent")
        } else {
            div()
                .text_color(if reachable {
                    theme::accent()
                } else {
                    theme::fg()
                })
                .child(self.peer_name(format!("thread-{id}-peer"), peer, peer_name, reachable, cx))
        };
        let heading = heading.child(
            div()
                .flex()
                .gap_1()
                .child(who)
                .when(!peer_project.is_empty(), |who| {
                    who.child(format!("· {peer_project}"))
                }),
        );
        let ground = cx.theme().background;
        let mut card = thread::frame(theme::border(), Some(ground)).child(heading);
        if !folded {
            for &index in indices {
                let message = &self.log[index];
                let text = SharedString::from(format!("message-text-{index}"));
                self.texts.keep(text.clone(), &message.text, cx);
                // Who wrote it is in the arrow alone: a thread is only
                // ever between this agent and the one its heading names.
                let (arrow, arrow_color) = if message.from == self.agent {
                    ("→", theme::fg_dim())
                } else {
                    ("←", theme::accent())
                };
                card = card.child(
                    div()
                        .flex()
                        .items_start()
                        .gap_2()
                        .px_1()
                        .text_sm()
                        .child(div().text_color(arrow_color).child(arrow))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(if message.rejected {
                                    theme::fg_dim()
                                } else {
                                    theme::fg()
                                })
                                .child(self.texts.markdown(text, message.text.clone())),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .gap_2()
                                .text_xs()
                                .text_color(theme::fg_dim())
                                .when(message.rejected, |meta| {
                                    meta.child(div().text_color(theme::error()).child("rejected"))
                                })
                                .child(clock(message.at)),
                        ),
                );
            }
        }
        // Spaced by the gap above each card; the list pads below the last.
        div().px_2().pt_1().child(card).into_any_element()
    }
}

impl MessagesView {
    /// `name` of `peer`: a link to it where `reachable`.
    fn peer_name(
        &self,
        id: String,
        peer: &AgentId,
        name: &str,
        reachable: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let name = SharedString::from(name.to_string());
        if !reachable {
            return name.into_any_element();
        }
        let peer = peer.clone();
        div()
            .id(SharedString::from(id))
            .cursor_pointer()
            .hover(|s| s.underline())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.host.select_agent(&peer, window, cx);
            }))
            .child(name)
            .into_any_element()
    }
}

/// `agent`'s log in threads: each message in the thread of the one it
/// answers, where that one is in the log and was with the same peer, else
/// starting one of its own. Each thread as its indices in the log, oldest
/// first; the thread spoken in last first.
fn threads(log: &[LoggedMessage], agent: &str) -> Vec<Vec<usize>> {
    let peer = |message: &LoggedMessage| {
        if message.from == agent {
            message.to.clone()
        } else {
            message.from.clone()
        }
    };
    let mut thread_of: HashMap<&str, usize> = HashMap::new();
    let mut threads: Vec<Vec<usize>> = Vec::new();
    for (index, message) in log.iter().enumerate() {
        let thread = message
            .reply_to
            .as_deref()
            .and_then(|answered| thread_of.get(answered).copied())
            .filter(|&thread| peer(&log[threads[thread][0]]) == peer(message))
            .unwrap_or_else(|| {
                threads.push(Vec::new());
                threads.len() - 1
            });
        threads[thread].push(index);
        thread_of.insert(&message.msg_id, thread);
    }
    threads.sort_by_key(|thread| std::cmp::Reverse(thread.last().copied()));
    threads
}

/// How to turn a list of `old` items into `new`: the old positions to
/// remove and then the new positions to insert, each ascending. An item
/// kept as it was is left in place, so the list keeps its measure, and the
/// reader's place if it is there; the kept ones are in the same order in
/// both, as threads sorted by their last message are.
fn splices(old: &[Shown], new: &[Shown]) -> (Vec<usize>, Vec<usize>) {
    let removed = (0..old.len())
        .filter(|&ix| !new.contains(&old[ix]))
        .collect();
    let inserted = (0..new.len())
        .filter(|&ix| !old.contains(&new[ix]))
        .collect();
    (removed, inserted)
}

/// `HH:MM` of epoch seconds, UTC like harmonium's log.
fn clock(secs: u64) -> String {
    let day = secs % 86_400;
    format!("{:02}:{:02}", day / 3600, (day % 3600) / 60)
}

/// The collaboration part of the settings dialog.
pub struct SettingsSection {
    ask_again_hours: Entity<InputState>,
}

impl SettingsSection {
    pub fn new(settings: &Settings, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let field = |value: String, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let mut state = InputState::new(window, cx);
                state.set_value(value, window, cx);
                state
            })
        };
        Self {
            ask_again_hours: field(settings.ask_again_hours.to_string(), window, cx),
        }
    }

    /// What the fields say, falling back to `current` for what doesn't parse.
    pub fn values(&self, current: &Settings, cx: &App) -> Settings {
        let hours = self.ask_again_hours.read(cx).value();
        Settings {
            ask_again_hours: hours.trim().parse().unwrap_or(current.ask_again_hours),
        }
    }
}

impl Render for SettingsSection {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let label = |text: &'static str| {
            div()
                .w_24()
                .flex_none()
                .text_color(theme::fg_dim())
                .text_xs()
                .child(text)
        };
        let row = |text: &'static str, input: &Entity<InputState>| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(label(text))
                .child(div().flex_1().min_w_0().child(ui::field(input)))
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_color(theme::fg_dim())
                    .text_xs()
                    .child("Agents with the harmonium environment can message each other and ask for new agents. The environment (listed under Environments) adds nothing to a command by itself: each agent takes what it provides its own way, which the shipped presets for that agent already spell out, extending the environments that do it. A command of your own needs the same. A message from one agent to another it may not message yet asks you, and allowing it lets one message through each way unless you pick otherwise. These hours are how long what an agent may message under Messaging in its form lasts as its project's, unless picked otherwise there (0: not at all)."),
            )
            .child(row("Project's permissions last (hours)", &self.ask_again_hours))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(msg_id: &str, reply_to: Option<&str>) -> LoggedMessage {
        to("b", msg_id, reply_to)
    }

    fn to(peer: &str, msg_id: &str, reply_to: Option<&str>) -> LoggedMessage {
        LoggedMessage {
            at: 0,
            msg_id: msg_id.into(),
            from: "a".into(),
            from_name: "A".into(),
            from_project: String::new(),
            to: peer.into(),
            to_name: peer.to_uppercase(),
            to_project: String::new(),
            text: String::new(),
            reply_to: reply_to.map(Into::into),
            rejected: false,
            kind: EntryKind::Message,
        }
    }

    /// A spawn request's form is drawn whole, its error under the task
    /// included, in a tab too short for it: the requests scroll together,
    /// not the form inside its card.
    #[gpui::test]
    fn a_spawn_form_keeps_its_height_and_its_error_in_a_short_tab(cx: &mut gpui::TestAppContext) {
        use crate::dialogs::{NewAgentForm, Offered, Placement};
        use crate::state::SettingsRecord;

        struct ShortTab(Entity<MessagesView>);
        impl Render for ShortTab {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .h(px(200.))
                    .flex()
                    .flex_col()
                    .debug_selector(|| "short-tab".into())
                    .child(self.0.clone())
            }
        }
        cx.update(|cx| {
            gpui_component::init(cx);
            crate::dialogs::init(cx);
        });
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let form = cx.new(|cx| {
                let mut form = NewAgentForm::new(
                    "/repo".into(),
                    None,
                    None,
                    &SettingsRecord::default(),
                    Offered::fixed(Vec::new(), Vec::new()),
                    window,
                    cx,
                );
                form.placement = Placement::Card;
                form
            });
            let view = cx.new(|cx| {
                let mut view = MessagesView::new(
                    "a".into(),
                    Host::new(gpui::WeakEntity::new_invalid()),
                    Vec::new(),
                    cx,
                );
                view.requests.push(Request {
                    key: 0,
                    view: form.clone().into(),
                });
                view
            });
            *keep.borrow_mut() = Some(form);
            let tab = cx.new(|_| ShortTab(view));
            gpui_component::Root::new(gpui::AnyView::from(tab), window, cx)
        });
        let form = holder.borrow().clone().expect("the form was built");
        form.update(cx, |form, cx| {
            form.fail("planner: usage limit reached".into(), false, cx)
        });
        cx.run_until_parked();
        let tab = cx.debug_bounds("short-tab").expect("the tab is drawn");
        let card = cx
            .debug_bounds("collab-request")
            .expect("the card is drawn");
        let error = cx
            .debug_bounds("new-agent-error")
            .expect("the error is drawn");
        assert!(
            card.bottom() > tab.bottom(),
            "the card {card:?} keeps the form's height in a tab {tab:?} too short for it"
        );
        assert!(
            card.top() <= error.top() && error.bottom() <= card.bottom(),
            "the error {error:?} is laid out in the card {card:?}, not scrolled away in it"
        );
    }

    #[test]
    fn an_answer_joins_the_thread_of_what_it_answers() {
        let log = [
            message("1", None),
            message("2", None),
            message("3", Some("1")),
            message("4", Some("3")),
            message("5", Some("not in this log")),
        ];
        assert_eq!(threads(&log, "a"), vec![vec![4], vec![0, 2, 3], vec![1]]);
    }

    fn shown(id: usize, count: usize) -> Shown {
        Shown {
            id,
            count,
            folded: false,
        }
    }

    /// Applies `splices` the way `sync` hands them to the list.
    fn apply(old: &[Shown], new: &[Shown]) -> Vec<Shown> {
        let (removed, inserted) = splices(old, new);
        let mut list = old.to_vec();
        for &ix in removed.iter().rev() {
            list.remove(ix);
        }
        for &ix in &inserted {
            list.insert(ix, new[ix]);
        }
        list
    }

    /// A message to a thread further down takes that one thread out and
    /// puts it on top; the threads between stay as they were measured.
    #[test]
    fn an_answer_moves_only_its_thread() {
        let old = [shown(5, 1), shown(2, 2), shown(0, 1)];
        let new = [shown(2, 3), shown(5, 1), shown(0, 1)];
        assert_eq!(splices(&old, &new), (vec![1], vec![0]));
        assert_eq!(apply(&old, &new), new);
        let new = [shown(6, 1), shown(5, 1), shown(2, 2), shown(0, 1)];
        assert_eq!(splices(&old, &new), (vec![], vec![0]));
        let mut folded = old;
        folded[2].folded = true;
        assert_eq!(splices(&old, &folded), (vec![2], vec![2]));
    }

    /// Reading a thread down the tab, an answer to another one, and then
    /// to the one being read, leave the reader where they were.
    #[gpui::test]
    fn the_reader_stays_with_their_thread(cx: &mut gpui::TestAppContext) {
        let host = Host::new(gpui::WeakEntity::new_invalid());
        let log = vec![message("1", None), message("2", None), message("3", None)];
        let view = cx.new(|cx| MessagesView::new("a".into(), host, log, cx));
        view.update(cx, |view, _| {
            view.sync();
            // Threads 3, 2, 1; reading 10px into 1.
            view.list.scroll_to(ListOffset {
                item_ix: 2,
                offset_in_item: px(10.),
            });
            view.log.push(message("4", Some("2")));
            view.sync();
            assert_eq!(
                view.list.logical_scroll_top(),
                ListOffset {
                    item_ix: 2,
                    offset_in_item: px(10.)
                },
                "2 moved past from above: 1 is still third"
            );
            view.log.push(message("5", Some("1")));
            view.sync();
            assert_eq!(
                view.list.logical_scroll_top(),
                ListOffset {
                    item_ix: 0,
                    offset_in_item: px(10.)
                },
                "1 is answered: it is on top, and still being read"
            );
        });
    }

    /// At the top, the newest thread is what is read: one that starts
    /// shows up there rather than pushing the reader down.
    #[gpui::test]
    fn the_top_follows_new_threads(cx: &mut gpui::TestAppContext) {
        let host = Host::new(gpui::WeakEntity::new_invalid());
        let view = cx.new(|cx| MessagesView::new("a".into(), host, vec![message("1", None)], cx));
        view.update(cx, |view, _| {
            view.sync();
            view.log.push(message("2", None));
            view.sync();
            assert_eq!(view.list.logical_scroll_top(), ListOffset::default());
        });
    }

    /// A reply to one peer's message sent to another is a conversation
    /// with that other one, and is shown as such.
    #[test]
    fn an_answer_to_someone_else_starts_a_thread_of_its_own() {
        let log = [to("b", "1", None), to("c", "2", Some("1"))];
        assert_eq!(threads(&log, "a"), vec![vec![1], vec![0]]);
    }
}

/// Who an agent may message, and be messaged by, without the user being
/// asked, picked from the sidebar's list in the form that spawns or edits
/// it, and for how long. It reads the store through its [`Edits`], the
/// picks not saved yet. A link between two agents is stored once, so both
/// agents' forms show it.
pub struct PermissionsView {
    host: Host,
    collab: Entity<super::Collab>,
    /// The agent the form is for: for a task not spawned yet, as it will be.
    me: store::Member,
    pub(super) edits: Edits,
    picker: Entity<AgentPicker>,
    /// Redraws the form when the store changes under it.
    _observe: Subscription,
}

/// What a link can be picked to last, the project's aside.
const PERIODS: [Period; 6] = [
    Period::Once,
    Period::Hours(1),
    Period::Hours(8),
    Period::Hours(24),
    Period::Hours(7 * 24),
    Period::Always,
];

fn period_text(period: Period) -> String {
    match period {
        Period::Hours(hours) if hours % 24 == 0 && hours > 24 => format!("{} days", hours / 24),
        Period::Hours(0) => "ask each time".into(),
        Period::Hours(hours) => format!("{hours} h"),
        Period::Once => "one message".into(),
        Period::Always => "always".into(),
    }
}

impl PermissionsView {
    /// For `me`, with the list unfolded at `project`, the one it is in.
    pub fn new(
        host: &Host,
        collab: Entity<super::Collab>,
        me: store::Member,
        project: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let this = cx.entity().downgrade();
        let (picked, clicked, trailing) = (this.clone(), this.clone(), this);
        let hooks = PickerHooks {
            picked: Box::new(move |row, cx| {
                picked
                    .upgrade()
                    .is_some_and(|view| view.read(cx).picked(row, cx).is_some())
            }),
            click: Box::new(move |row, _, cx| {
                let _ = clicked.update(cx, |view, cx| view.click(row, cx));
            }),
            trailing: Box::new(move |row, cx| {
                let view = trailing.upgrade()?;
                view.read(cx).controls(row, &view, cx)
            }),
        };
        Self {
            host: host.clone(),
            _observe: cx.observe(&collab, |_, _, cx| cx.notify()),
            collab,
            me,
            edits: Edits::default(),
            picker: host.agent_picker(Some(project), hooks, window, cx),
        }
    }

    /// What `row` stands for, if it can be picked: an agent cannot be given
    /// leave to message itself.
    fn target(&self, row: &PickerRow) -> Option<Target> {
        Some(match row {
            PickerRow::Project { path } => Target::Project { path: path.clone() },
            PickerRow::Group { project, id } => Target::Group {
                project: project.clone(),
                id: id.clone(),
            },
            PickerRow::Agent { id, .. } if self.me.agent.is_agent(id) => return None,
            PickerRow::Agent { id, project } => Target::Agent {
                id: id.clone(),
                project: project.clone(),
            },
        })
    }

    fn picked(&self, row: &PickerRow, cx: &App) -> Option<Direction> {
        let target = self.target(row)?;
        let store = &self.collab.read(cx).store;
        self.edits
            .over(store)
            .picked(&self.me.agent, &target, store::now())
    }

    /// How this agent and the agent `row` may message each other with
    /// every link counted, those picked on groups and projects too: see
    /// [`store::Links::between`]. `None` for a group or project row.
    fn effective(&self, row: &PickerRow, cx: &App) -> Option<Direction> {
        let PickerRow::Agent { id, .. } = row else {
            return None;
        };
        let other = super::member(&self.host.agent(id, cx)?);
        let store = &self.collab.read(cx).store;
        self.edits
            .over(store)
            .between(&self.me, &other, store::now())
    }

    /// Sets `row` to `direction`, or unsets it: see [`Edits::toggle`].
    pub(super) fn toggle(&mut self, row: &PickerRow, direction: Direction, cx: &mut Context<Self>) {
        let Some(target) = self.target(row) else {
            return;
        };
        let store = &self.collab.read(cx).store;
        self.edits
            .toggle(store, &self.me.agent, &target, direction, store::now());
        cx.notify();
    }

    /// A click on the row: unsets it whichever way it is set, or sets it
    /// one way, from this agent.
    fn click(&mut self, row: &PickerRow, cx: &mut Context<Self>) {
        let direction = self.picked(row, cx).unwrap_or(Direction::To);
        self.toggle(row, direction, cx);
    }

    /// Applies the edits to the store: see [`store::Store::apply`].
    pub(super) fn save(&self, cx: &mut Context<Self>) {
        // What is still there, for edits made while an agent, group or
        // project was being removed.
        let agents: Vec<AgentId> = self.host.agents(cx).into_iter().map(|a| a.id).collect();
        let projects = self.host.projects(cx);
        let exists = |end: &Target| match end {
            Target::Agent { id, .. } => agents.contains(id),
            Target::Group { project, id } => projects
                .iter()
                .any(|p| &p.path == project && p.groups.contains(id)),
            Target::Project { path } => projects.iter().any(|p| &p.path == path),
        };
        self.collab.update(cx, |collab, _| {
            collab.store.apply(&self.edits, exists);
            collab.save();
        });
    }

    /// Has `row` last `lasts`: a project row only ever as a [`Period`],
    /// which is then how long this agent has the project last.
    fn set_lasts(&mut self, row: &PickerRow, lasts: Lasts, cx: &mut Context<Self>) {
        let Some(target) = self.target(row) else {
            return;
        };
        let Target::Agent { id, .. } = &self.me.agent else {
            return;
        };
        let store = &self.collab.read(cx).store;
        let now = store::now();
        match (&target, lasts) {
            (Target::Project { path }, Lasts::For(period)) => {
                self.edits.set_project_period(store, id, path, period, now);
            }
            (Target::Project { .. }, Lasts::Project) => return,
            _ => self
                .edits
                .set_lasts(store, &self.me.agent, &target, lasts, now),
        }
        cx.notify();
    }

    /// How long `row` lasts, as a menu to pick from: on a project, always,
    /// since what is in it may take the project's; elsewhere once picked.
    /// It shows how long this agent may message the other; where being
    /// messaged by it lasts otherwise, that comes second, to go left of it.
    fn lasts_menu(
        &self,
        row: &PickerRow,
        key: &str,
        view: &Entity<Self>,
        cx: &App,
    ) -> Option<(gpui::AnyElement, Option<gpui::AnyElement>)> {
        let target = self.target(row)?;
        let Target::Agent { id, .. } = &self.me.agent else {
            return None;
        };
        let store = &self.collab.read(cx).store;
        let links = self.edits.over(store);
        let project = links.project_period(id, target.project());
        let periods = period_options(links.default_period())
            .into_iter()
            .map(Lasts::For);
        let mut back_way = None;
        let (label, current, options) = match row {
            PickerRow::Project { .. } => {
                let lasts = Lasts::For(project);
                (lasts_text(lasts, project), Some(lasts), periods.collect())
            }
            _ => {
                // Lasting as the project's, the way back takes the other
                // agent's period for this agent's project.
                let back_project = match &target {
                    Target::Agent { id, .. } => links.project_period(id, self.me.agent.project()),
                    _ => project,
                };
                let (label, current) = match links.lasts(&self.me.agent, &target, store::now())? {
                    [Some(to), back] => {
                        let to_text = lasts_text(to, project);
                        back_way = back
                            .map(|back| lasts_text(back, back_project))
                            .filter(|back| *back != to_text);
                        (to_text, Some(to))
                    }
                    [None, Some(back)] => (lasts_text(back, back_project), Some(back)),
                    [None, None] => return None,
                };
                let options = std::iter::once(Lasts::Project).chain(periods).collect();
                (label, current, options)
            }
        };
        let back = back_way.map(|text| self.back_way(row, key, text, view));
        let (view, row) = (view.clone(), row.clone());
        let pick = Rc::new(move |lasts, cx: &mut App| {
            view.update(cx, |view, cx| view.set_lasts(&row, lasts, cx));
        });
        let button = lasts_button(
            format!("lasts{key}"),
            label,
            current,
            project,
            options,
            pick,
        );
        let menu = div()
            .flex()
            .flex_none()
            .justify_end()
            .w(gpui::px(LASTS_WIDTH))
            // Or the row hears the click too, and picks itself.
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(button)
            .into_any_element();
        Some((menu, back))
    }

    /// How long being messaged by the agent `row` lasts, `text`, where it
    /// lasts otherwise than messaging it: lighter, left of the menu, with a
    /// right-click menu to take it away, saved with the form.
    fn back_way(
        &self,
        row: &PickerRow,
        key: &str,
        text: String,
        view: &Entity<Self>,
    ) -> gpui::AnyElement {
        let (view, row) = (view.clone(), row.clone());
        let id = SharedString::from(format!("back{key}"));
        div()
            .id(id.clone())
            .debug_selector(move || format!("permission{id}"))
            .flex_none()
            .px_1()
            .text_xs()
            .text_color(theme::fg_dim())
            .child(format!("← {text}"))
            .tooltip(|window, cx| {
                gpui_component::tooltip::Tooltip::new(
                    "Recipient (←) has a permission of its own. Right-click to remove it.",
                )
                .build(window, cx)
            })
            // Or the row hears the click too, and picks itself.
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .context_menu(move |menu, _, _| {
                let (view, row) = (view.clone(), row.clone());
                // As wide as its one item, not a menu's usual width.
                menu.min_w(gpui::px(0.))
                    .item(PopupMenuItem::new("Remove").on_click(move |_, _, cx| {
                        view.update(cx, |view, cx| view.remove_back(&row, cx));
                    }))
            })
            .into_any_element()
    }

    /// Takes away the permission `row` has to message this agent, until
    /// the form is saved: see [`Edits::remove_way`].
    fn remove_back(&mut self, row: &PickerRow, cx: &mut Context<Self>) {
        let Some(target) = self.target(row) else {
            return;
        };
        let store = &self.collab.read(cx).store;
        self.edits
            .remove_way(store, &self.me.agent, &target, &target);
        cx.notify();
    }

    /// How long it lasts, then the three arrows, at the end of a row that
    /// can be picked.
    fn controls(&self, row: &PickerRow, view: &Entity<Self>, cx: &App) -> Option<gpui::AnyElement> {
        // Only a row that can be picked has them.
        self.target(row)?;
        let picked = self.picked(row, cx);
        let effective = self.effective(row, cx);
        let key = match row {
            PickerRow::Project { path } => format!("p:{}", path.display()),
            PickerRow::Group { id, .. } => format!("g:{id}"),
            PickerRow::Agent { id, .. } => format!("a:{id}"),
        };
        let arrow = |direction: Direction| {
            let on = picked == Some(direction);
            let implied = !on && effective == Some(direction);
            let (view, row) = (view.clone(), row.clone());
            direction_arrow(direction, &key, on, implied, move |cx| {
                view.update(cx, |view, cx| view.toggle(&row, direction, cx));
            })
        };
        Some(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_0p5()
                .map(|controls| match self.lasts_menu(row, &key, view, cx) {
                    Some((menu, back)) => controls.children(back).child(menu),
                    None => controls.child(div().w(gpui::px(LASTS_WIDTH))),
                })
                .children(DIRECTIONS.map(arrow))
                .into_any_element(),
        )
    }
}

const DIRECTIONS: [Direction; 3] = [Direction::To, Direction::From, Direction::Both];

/// The arrow that picks `direction`, seen from the agent whose form or
/// request it is in; `key` tells it apart from the other rows' arrows.
/// `implied`: it is not picked, but other links let messages go that way.
fn direction_arrow(
    direction: Direction,
    key: &str,
    on: bool,
    implied: bool,
    click: impl Fn(&mut App) + 'static,
) -> impl IntoElement {
    let (glyph, help) = match direction {
        Direction::To => (
            "→",
            "May message it without asking you. Clicking the row does the same.",
        ),
        Direction::From => ("←", "May be messaged by it without asking you."),
        Direction::Both => (
            "⇄",
            "May message it, and be messaged by it, without asking you.",
        ),
    };
    let id = SharedString::from(format!("{glyph}{key}"));
    div()
        .id(id.clone())
        .debug_selector(move || format!("permission{id}"))
        .flex_none()
        .px_1()
        .rounded(theme::CORNER_RADIUS)
        .border_1()
        .text_sm()
        .border_color(if on {
            theme::accent()
        } else {
            gpui::transparent_black()
        })
        .text_color(if on || implied {
            theme::accent()
        } else {
            theme::fg_dim()
        })
        .hover(|s| s.bg(theme::hover_bg()).text_color(theme::fg()))
        .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(help).build(window, cx))
        .on_click(move |_, _, cx| {
            // In a form, or the row hears the click too, and undoes it.
            cx.stop_propagation();
            click(cx);
        })
        .child(glyph)
}

/// What a link can be picked to last, with `default`, the period of a
/// project not picked otherwise, wherever it falls, to go back to.
fn period_options(default: Period) -> Vec<Period> {
    let mut periods = PERIODS.to_vec();
    if !periods.contains(&default) {
        let at = periods
            .iter()
            .position(|period| *period > default)
            .unwrap_or(periods.len());
        periods.insert(at, default);
    }
    periods
}

/// `lasts` in words; `project` is what lasting as the project's comes to.
fn lasts_text(lasts: Lasts, project: Period) -> String {
    match lasts {
        Lasts::Project => format!("{} (project)", period_text(project)),
        Lasts::For(period) => period_text(period),
    }
}

/// A menu to pick how long something lasts from `options`, labelled
/// `label`, with `current` ticked if it is one; `project` is what lasting
/// as the project's comes to.
fn lasts_button(
    id: String,
    label: String,
    current: Option<Lasts>,
    project: Period,
    options: Vec<Lasts>,
    pick: Rc<dyn Fn(Lasts, &mut App)>,
) -> impl IntoElement {
    Button::new(SharedString::from(id))
        .ghost()
        .xsmall()
        .label(label)
        .tooltip(
            "How long this lasts from when it was picked, or for one message \
             each way it goes",
        )
        .dropdown_menu(move |mut menu, _, _| {
            for &lasts in &options {
                let label = match lasts {
                    Lasts::Project => format!("As the project: {}", period_text(project)),
                    Lasts::For(period) => period_text(period),
                };
                let pick = pick.clone();
                menu = menu.item(
                    PopupMenuItem::new(label)
                        .checked(Some(lasts) == current)
                        .on_click(move |_, _, cx| pick(lasts, cx)),
                );
            }
            menu
        })
}

/// What allowing an agent's message lets it and the agent it messages do
/// from then on, picked in the request with the arrows and menu an agent's
/// form has: message each other, for one message each way, unless picked
/// otherwise. See [`store::Store::allow`].
pub struct Allowance {
    collab: Entity<super::Collab>,
    /// The agent that sent the message, as a [`Target::Agent`].
    from: Target,
    from_name: SharedString,
    to_name: SharedString,
    to_project: PathBuf,
    pub direction: Direction,
    pub lasts: Lasts,
}

impl Allowance {
    pub fn new(
        collab: Entity<super::Collab>,
        from: Target,
        from_name: SharedString,
        to_name: SharedString,
        to_project: PathBuf,
    ) -> Self {
        Self {
            collab,
            from,
            from_name,
            to_name,
            to_project,
            direction: Direction::Both,
            lasts: Lasts::For(Period::Once),
        }
    }
}

impl Render for Allowance {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Target::Agent { id, .. } = &self.from else {
            return div();
        };
        let links = self.collab.read(cx).store.links();
        let project = links.project_period(id, &self.to_project);
        let options = std::iter::once(Lasts::Project)
            .chain(
                period_options(links.default_period())
                    .into_iter()
                    .map(Lasts::For),
            )
            .collect();
        let this = cx.entity().downgrade();
        let pick = Rc::new(move |lasts, cx: &mut App| {
            let _ = this.update(cx, |this, cx| {
                this.lasts = lasts;
                cx.notify();
            });
        });
        let (from, to) = (&self.from_name, &self.to_name);
        let lets = match self.direction {
            Direction::To => format!("Allowing it lets {from} message {to}:"),
            Direction::From => format!("Allowing it lets {to} message {from}:"),
            Direction::Both => format!("Allowing it lets {from} and {to} message each other:"),
        };
        let arrow = |direction: Direction| {
            let this = cx.entity().downgrade();
            direction_arrow(
                direction,
                "allow",
                self.direction == direction,
                false,
                move |cx| {
                    let _ = this.update(cx, |this, cx| {
                        this.direction = direction;
                        cx.notify();
                    });
                },
            )
        };
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .text_color(theme::fg_dim())
            .text_xs()
            .child(lets)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_0p5()
                    .child(lasts_button(
                        "allow-lasts".into(),
                        lasts_text(self.lasts, project),
                        Some(self.lasts),
                        project,
                        options,
                        pick,
                    ))
                    .children(DIRECTIONS.map(arrow)),
            )
    }
}

/// Room for the longest of how long a row lasts, so the arrows after it
/// line up down the list.
const LASTS_WIDTH: f32 = 130.;

impl Render for PermissionsView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(self.picker.clone())
            .child(div().text_color(theme::fg_dim()).text_xs().child(
                "Who this agent may message, or be messaged by, without asking you: \
                 click a project, group or agent for →, or pick ← or ⇄. The other \
                 agent's form shows the same, and either can change it. Pick how long \
                 each lasts, or have it let one message each way it goes: a project's as long as the Collaboration setting says \
                 unless changed, and what is picked inside it as the project's unless \
                 given its own. Anyone else is asked for as before.",
            ))
    }
}
