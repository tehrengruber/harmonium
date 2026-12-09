//! The Messages tab and the settings section.

use std::collections::HashMap;
use std::path::PathBuf;

use gpui::{
    div, list, prelude::FluentBuilder as _, px, AnyElement, AnyView, App, AppContext as _, Context,
    Entity, InteractiveElement as _, IntoElement, ListAlignment, ListOffset, ListState,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window,
};
use gpui_component::input::InputState;
use gpui_component::scroll::{Scrollbar, ScrollbarAxis, ScrollbarMode};
use gpui_component::ActiveTheme as _;

use super::store::{
    self, Direction, EntryKind, Lasts, LoggedMessage, Permission, Permissions, Settings, Target,
};
use crate::extension::{AgentPicker, Host, PickerHooks, PickerRow};
use crate::state::AgentId;
use crate::{theme, thread, ui};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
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
}

/// What a thread's drawing depends on, by the log index it starts at.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Shown {
    id: usize,
    count: usize,
    folded: bool,
}

impl MessagesView {
    pub fn new(agent: AgentId, host: Host, log: Vec<LoggedMessage>) -> Self {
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
        // scrolled with them: each card may shrink to what the tab has room
        // for, and the request inside scrolls its own body, so its buttons
        // are always on screen however long what it shows is.
        let requests = div()
            .flex()
            .flex_col()
            .min_h_0()
            .gap_1()
            .px_2()
            .when(!self.requests.is_empty(), |requests| requests.pt_1())
            .children(self.requests.iter().map(|request| {
                div()
                    .id(("collab-request", request.key as usize))
                    .flex()
                    .flex_col()
                    .min_h_0()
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
        div()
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
    /// What to write in a command, as fields so it can be selected and
    /// copied.
    agent_flags: Entity<InputState>,
    sandbox_flags: Entity<InputState>,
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
            agent_flags: field(crate::mcp::AGENT_FLAGS.to_string(), window, cx),
            sandbox_flags: field(crate::mcp::SANDBOX_FLAGS.to_string(), window, cx),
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
        let readonly_row = |text: &'static str, input: &Entity<InputState>| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(label(text))
                .child(div().flex_1().min_w_0().child(ui::readonly_field(input)))
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_color(theme::fg_dim())
                    .text_xs()
                    .child("Agents with the harmonium environment can message each other and ask for new agents. The environment (listed under Environments) adds nothing to a command by itself: the command names what it provides — \"${HARMONIUM_MCP_CLAUDE_FLAGS[@]}\" among claude's arguments, and for claude-isol \"${HARMONIUM_CLAUDE_ISOL_FLAGS[@]}\" in front of its --, which mounts the agent's own share of the control directory and can be changed there. The shipped presets already do, and extend the environment; a command of your own needs both. The first message from one agent to another asks you, and asks again once the allowance is this many hours old (0: every time). It is also how long what an agent may message under Messaging in its form lasts, unless picked otherwise there."),
            )
            .child(row("Ask again after (hours)", &self.ask_again_hours))
            .child(readonly_row("Claude flags", &self.agent_flags))
            .child(readonly_row("claude-isol flags", &self.sandbox_flags))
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
        let view = cx.new(|_| MessagesView::new("a".into(), host, log));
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
        let view = cx.new(|_| MessagesView::new("a".into(), host, vec![message("1", None)]));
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

/// Who an agent may message without the user being asked, picked from the
/// sidebar's list in the form that spawns or edits it, and for how long.
pub struct PermissionsView {
    host: Host,
    /// The agent they are for; `None` for a task not spawned yet.
    agent: Option<AgentId>,
    pub held: Permissions,
    /// How long a project's permissions last unless picked otherwise:
    /// [`Settings::project_lasts`].
    default: Lasts,
    picker: Entity<AgentPicker>,
}

/// What a permission can be picked to last, the project's aside.
const LASTING: [Lasts; 5] = [
    Lasts::Hours(1),
    Lasts::Hours(8),
    Lasts::Hours(24),
    Lasts::Hours(7 * 24),
    Lasts::Always,
];

fn lasting(lasts: Lasts) -> String {
    match lasts {
        Lasts::Hours(hours) if hours % 24 == 0 && hours > 24 => format!("{} days", hours / 24),
        Lasts::Hours(0) => "ask each time".into(),
        Lasts::Hours(hours) => format!("{hours} h"),
        Lasts::Always => "always".into(),
        Lasts::Project => "project's".into(),
    }
}

impl PermissionsView {
    /// Unfolded at `project`, the one the agent is in. What has run out is
    /// not shown as picked: it no longer permits anything.
    pub fn new(
        host: &Host,
        agent: Option<AgentId>,
        project: PathBuf,
        mut held: Permissions,
        default: Lasts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let now = store::now();
        let live: Vec<bool> = held
            .picked
            .iter()
            .map(|picked| held.live(picked, default, now))
            .collect();
        let mut live = live.into_iter();
        held.picked.retain(|_| live.next().unwrap_or(false));
        let this = cx.entity().downgrade();
        let (picked, clicked, trailing) = (this.clone(), this.clone(), this);
        let hooks = PickerHooks {
            picked: Box::new(move |row, cx| {
                picked
                    .upgrade()
                    .is_some_and(|view| view.read(cx).picked(row).is_some())
            }),
            // The row is the arrow's shorthand: messaging one way is the
            // usual thing to allow, and both ways the deliberate one.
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
            picker: host.agent_picker(Some(project), hooks, window, cx),
            agent,
            held,
            default,
        }
    }

    /// What picking `row` permits, if it can be picked: an agent cannot be
    /// given leave to message itself.
    fn target(&self, row: &PickerRow) -> Option<Target> {
        Some(match row {
            PickerRow::Project { path } => Target::Project { path: path.clone() },
            PickerRow::Group { project, name } => Target::Group {
                project: project.clone(),
                name: name.clone(),
            },
            PickerRow::Agent { id, .. } if self.agent.as_ref() == Some(id) => return None,
            PickerRow::Agent { id, project } => Target::Agent {
                id: id.clone(),
                project: project.clone(),
            },
        })
    }

    fn picked(&self, row: &PickerRow) -> Option<&Permission> {
        let target = self.target(row)?;
        self.held
            .picked
            .iter()
            .find(|permission| permission.target == target)
    }

    /// The way the project or group around `row` is picked, which `row`
    /// is then too, the widest first.
    fn inherited(&self, row: &PickerRow, cx: &App) -> Option<Direction> {
        let (project, group) = match row {
            PickerRow::Project { .. } => return None,
            PickerRow::Group { project, .. } => (project.clone(), None),
            PickerRow::Agent { id, project } => (
                project.clone(),
                self.host.agent(id, cx).and_then(|agent| agent.group),
            ),
        };
        let mut around = vec![Target::Project {
            path: project.clone(),
        }];
        around.extend(group.map(|name| Target::Group { project, name }));
        let directions = self
            .held
            .picked
            .iter()
            .filter(|permission| around.contains(&permission.target))
            .map(|permission| permission.direction);
        directions.max_by_key(|direction| *direction == Direction::Both)
    }

    /// Pick `row` to be messaged `direction`, or unpick it if it already
    /// is. Turning it the other way keeps how long it lasts.
    pub(super) fn toggle(&mut self, row: &PickerRow, direction: Direction, cx: &mut Context<Self>) {
        let Some(target) = self.target(row) else {
            return;
        };
        let held = &mut self.held.picked;
        match held
            .iter()
            .position(|permission| permission.target == target)
        {
            Some(at) if held[at].direction == direction => {
                held.remove(at);
            }
            Some(at) => held[at].direction = direction,
            None => held.push(Permission {
                target,
                direction,
                lasts: Lasts::Project,
                since: store::now(),
            }),
        }
        cx.notify();
    }

    /// A click on the row: picks it one way, or unpicks it whichever way
    /// it was picked.
    fn click(&mut self, row: &PickerRow, cx: &mut Context<Self>) {
        let direction = self
            .picked(row)
            .map_or(Direction::To, |picked| picked.direction);
        self.toggle(row, direction, cx);
    }

    /// Have `row` last `lasts` from now — a project, and what in it takes
    /// the project's, all of it.
    fn set_lasts(&mut self, row: &PickerRow, lasts: Lasts, cx: &mut Context<Self>) {
        let Some(target) = self.target(row) else {
            return;
        };
        let now = store::now();
        match &target {
            Target::Project { path } => {
                if lasts == self.default {
                    self.held.projects.remove(path);
                } else {
                    self.held.projects.insert(path.clone(), lasts);
                }
                for picked in &mut self.held.picked {
                    let takes_projects = matches!(picked.target, Target::Project { .. })
                        || picked.lasts == Lasts::Project;
                    if takes_projects && picked.target.project() == path.as_path() {
                        picked.since = now;
                    }
                }
            }
            _ => {
                if let Some(picked) = self
                    .held
                    .picked
                    .iter_mut()
                    .find(|permission| permission.target == target)
                {
                    picked.lasts = lasts;
                    picked.since = now;
                }
            }
        }
        cx.notify();
    }

    /// How long `row` lasts, as a menu to pick from: on a project, always,
    /// since what is in it may take the project's; elsewhere once picked.
    fn lasts_menu(
        &self,
        row: &PickerRow,
        key: &str,
        view: &Entity<Self>,
    ) -> Option<gpui::AnyElement> {
        let target = self.target(row)?;
        let project = self.held.project_lasts(target.project(), self.default);
        // The default is offered wherever it falls, to go back to.
        let mut choices = LASTING.to_vec();
        if !choices.contains(&self.default) {
            let at = choices
                .iter()
                .position(|lasts| match (lasts, self.default) {
                    (Lasts::Hours(hours), Lasts::Hours(default)) => *hours > default,
                    _ => true,
                })
                .unwrap_or(choices.len());
            choices.insert(at, self.default);
        }
        let (current, options) = match row {
            PickerRow::Project { .. } => (project, choices),
            _ => {
                let picked = self.picked(row)?;
                let mut options = vec![Lasts::Project];
                options.extend(choices);
                (picked.lasts, options)
            }
        };
        let label = match current {
            Lasts::Project => format!("{} (project)", lasting(project)),
            lasts => lasting(lasts),
        };
        let (view, row) = (view.clone(), row.clone());
        let button = Button::new(SharedString::from(format!("lasts{key}")))
            .ghost()
            .xsmall()
            .label(label)
            .tooltip("How long this lasts from when it was picked")
            .dropdown_menu(move |mut menu, _, _| {
                for lasts in &options {
                    let lasts = *lasts;
                    let label = match lasts {
                        Lasts::Project => format!("As the project: {}", lasting(project)),
                        lasts => lasting(lasts),
                    };
                    let (view, row) = (view.clone(), row.clone());
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .checked(lasts == current)
                            .on_click(move |_, _, cx| {
                                view.update(cx, |view, cx| view.set_lasts(&row, lasts, cx));
                            }),
                    );
                }
                menu
            });
        Some(
            div()
                .flex()
                .flex_none()
                .justify_end()
                .w(gpui::px(LASTS_WIDTH))
                // Or the row hears the click too, and picks itself.
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_up(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(button)
                .into_any_element(),
        )
    }

    /// How long it lasts, then the two arrows, at the end of a row that can
    /// be picked.
    fn controls(&self, row: &PickerRow, view: &Entity<Self>, cx: &App) -> Option<gpui::AnyElement> {
        let target = self.target(row)?;
        let picked = self.picked(row).map(|picked| picked.direction);
        let inherited = self.inherited(row, cx);
        let key = match &target {
            Target::Project { path } => format!("p:{}", path.display()),
            Target::Group { project, name } => format!("g:{}:{name}", project.display()),
            Target::Agent { id, .. } => format!("a:{id}"),
        };
        let arrow = |direction: Direction, glyph: &'static str, help: &'static str| {
            let on = picked == Some(direction);
            let implied = !on && inherited == Some(direction);
            let (view, row) = (view.clone(), row.clone());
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
                .tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new(help).build(window, cx)
                })
                .on_click(move |_, _, cx| {
                    // Or the row hears the click too, and undoes it.
                    cx.stop_propagation();
                    view.update(cx, |view, cx| view.toggle(&row, direction, cx));
                })
                .child(glyph)
        };
        Some(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_0p5()
                .child(
                    self.lasts_menu(row, &key, view)
                        .unwrap_or_else(|| div().w(gpui::px(LASTS_WIDTH)).into_any_element()),
                )
                .child(arrow(
                    Direction::To,
                    "→",
                    "May message it without asking you. Clicking the row does the same.",
                ))
                .child(arrow(
                    Direction::Both,
                    "⇄",
                    "May message it, and be messaged by it, without asking you.",
                ))
                .into_any_element(),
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
                "Who this agent may message without asking you: click a project, group \
                 or agent, or ⇄ to let it message this agent too, and pick how long it \
                 lasts. A project's lasts 24 h unless changed, and what is picked inside \
                 it lasts as the project's unless given its own. Anyone else is asked \
                 for as before.",
            ))
    }
}
