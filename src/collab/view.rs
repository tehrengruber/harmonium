//! The Messages tab and the settings section.

use std::collections::HashMap;

use gpui::{
    div, prelude::FluentBuilder as _, AnyView, App, AppContext as _, Context, Entity,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window,
};
use gpui_component::input::InputState;
use gpui_component::scroll::{Scrollbar, ScrollbarAxis, ScrollbarMode};
use gpui_component::ActiveTheme as _;

use super::store::{EntryKind, LoggedMessage, Settings};
use crate::extension::Host;
use crate::state::AgentId;
use crate::{theme, thread, ui};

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
    /// Threads folded by hand, by the `msg_id` they start with, and how
    /// many messages each had then: one that has more since is open again.
    folds: HashMap<String, usize>,
    scroll: ScrollHandle,
}

impl MessagesView {
    pub fn new(agent: AgentId, host: Host, log: Vec<LoggedMessage>) -> Self {
        Self {
            agent,
            host,
            requests: Vec::new(),
            log,
            folds: HashMap::new(),
            scroll: ScrollHandle::default(),
        }
    }
}

impl Render for MessagesView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut column = div()
            .id("collab-messages")
            .size_full()
            .flex()
            .flex_col()
            .gap_1()
            .px_2()
            .py_1()
            .track_scroll(&self.scroll)
            .overflow_y_scroll();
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
        if self.log.is_empty() && self.requests.is_empty() {
            column = column.child(
                div()
                    .text_color(theme::fg_dim())
                    .text_sm()
                    .child("No messages yet."),
            );
        }
        let ground = cx.theme().background;
        for indices in threads(&self.log, &self.agent) {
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
            let key = first.msg_id.clone();
            let count = indices.len();
            let folded = self.folds.get(&key) == Some(&count);
            let id = indices[0];
            let heading = thread::heading(
                format!("thread-{id}-fold"),
                "",
                folded,
                cx.listener(move |this, _, _, cx| {
                    if folded {
                        this.folds.remove(&key);
                    } else {
                        this.folds.insert(key.clone(), count);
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
                    .child(self.peer_name(
                        format!("thread-{id}-peer"),
                        peer,
                        peer_name,
                        reachable,
                        cx,
                    ))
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
            let mut card = thread::frame(theme::border(), Some(ground)).child(heading);
            if !folded {
                for index in indices {
                    let message = &self.log[index];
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
                                    .child(thread::markdown(
                                        ("message-text", index),
                                        message.text.clone(),
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_none()
                                    .gap_2()
                                    .text_xs()
                                    .text_color(theme::fg_dim())
                                    .when(message.rejected, |meta| {
                                        meta.child(
                                            div().text_color(theme::error()).child("rejected"),
                                        )
                                    })
                                    .child(clock(message.at)),
                            ),
                    );
                }
            }
            column = column.child(card);
        }
        // The bar sits in a still box over the scroller: inside it, it would
        // be laid out in content space and slide away with the threads.
        // Left out with no threads to scroll, where it would draw over the
        // empty space under a request.
        let threads = div()
            .relative()
            .flex_1()
            .min_h_0()
            .child(column)
            .when(!self.log.is_empty(), |threads| {
                threads.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .child(
                            Scrollbar::new(&self.scroll)
                                .id("collab-messages-scrollbar")
                                .axis(ScrollbarAxis::Vertical)
                                // Drawn only while the threads overflow.
                                .mode(ScrollbarMode::Always),
                        ),
                )
            });
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(requests)
            .child(threads)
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
            .child(div().text_color(theme::fg()).text_sm().mt_2().child("Collaboration"))
            .child(
                div()
                    .text_color(theme::fg_dim())
                    .text_xs()
                    .child("Agents with the harmonium environment can message each other and ask for new agents. The environment (listed under Environments) adds nothing to a command by itself: the command names what it provides — \"${HARMONIUM_MCP_CLAUDE_FLAGS[@]}\" among claude's arguments, and for claude-isol \"${HARMONIUM_CLAUDE_ISOL_FLAGS[@]}\" in front of its --, which mounts the control directory and can be changed there. The shipped presets already do, and extend the environment; a command of your own needs both. The first message from one agent to another asks you, and asks again once the allowance is this many hours old (0: every time)."),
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

    /// A reply to one peer's message sent to another is a conversation
    /// with that other one, and is shown as such.
    #[test]
    fn an_answer_to_someone_else_starts_a_thread_of_its_own() {
        let log = [to("b", "1", None), to("c", "2", Some("1"))];
        assert_eq!(threads(&log, "a"), vec![vec![1], vec![0]]);
    }
}
