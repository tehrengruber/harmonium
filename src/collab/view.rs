//! The Messages tab and the settings section.

use gpui::{
    div, prelude::FluentBuilder as _, AnyView, App, AppContext as _, Context, Entity,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window,
};
use gpui_component::input::InputState;

use super::store::{EntryKind, LoggedMessage, Settings};
use crate::extension::Host;
use crate::state::AgentId;
use crate::{theme, ui};

/// Something an agent asked for that waits on the user.
pub struct Request {
    pub key: u64,
    pub view: AnyView,
}

/// One agent's tab: what it is waiting on the user for, then what it has
/// sent and received.
pub struct MessagesView {
    agent: AgentId,
    host: Host,
    pub requests: Vec<Request>,
    pub log: Vec<LoggedMessage>,
}

impl MessagesView {
    pub fn new(agent: AgentId, host: Host, log: Vec<LoggedMessage>) -> Self {
        Self {
            agent,
            host,
            requests: Vec::new(),
            log,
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
            .overflow_y_scroll();
        for request in &self.requests {
            column = column.child(
                div()
                    .p_2()
                    .rounded(theme::CORNER_RADIUS)
                    .border_1()
                    .border_color(theme::accent())
                    .bg(theme::panel_bg())
                    .child(request.view.clone()),
            );
        }
        if self.log.is_empty() && self.requests.is_empty() {
            column = column.child(
                div()
                    .text_color(theme::fg_dim())
                    .text_sm()
                    .child("No messages yet."),
            );
        }
        for (index, message) in self.log.iter().enumerate().rev() {
            let (arrow, peer, peer_name, peer_project) = if message.from == self.agent {
                ("→", &message.to, &message.to_name, &message.to_project)
            } else {
                ("←", &message.from, &message.from_name, &message.from_project)
            };
            let peer_name = SharedString::from(peer_name.clone());
            // A link while there is an agent to go to; a removed one is
            // only a name, and a request for a new agent has none yet.
            let peer = if message.kind == EntryKind::SpawnRequest {
                div().child("new agent").into_any_element()
            } else if self.host.has_agent(peer, cx) {
                let peer = peer.clone();
                div()
                    .id(("message-peer", index))
                    .cursor_pointer()
                    .text_color(theme::accent())
                    .hover(|s| s.underline())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.host.select_agent(&peer, window, cx);
                    }))
                    .child(peer_name)
                    .into_any_element()
            } else {
                div().child(peer_name).into_any_element()
            };
            let header = div()
                .flex()
                .items_center()
                .gap_1()
                .text_xs()
                .text_color(theme::fg_dim())
                .child(SharedString::from(format!("{} UTC {arrow}", clock(message.at))))
                .child(peer)
                .when(!peer_project.is_empty(), |header| {
                    header.child(SharedString::from(format!("in {peer_project}")))
                })
                .when(message.rejected, |header| {
                    header.child(
                        div()
                            .ml_1()
                            .px_1()
                            .rounded(theme::CORNER_RADIUS)
                            .border_1()
                            .border_color(theme::error())
                            .text_color(theme::error())
                            .child("rejected"),
                    )
                });
            // Each in a box of its own, so where one ends and the next
            // begins is never a question.
            column = column.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .rounded(theme::CORNER_RADIUS)
                    .border_1()
                    .border_color(theme::border())
                    .bg(theme::panel_bg())
                    .child(header)
                    .child(
                        div()
                            .text_sm()
                            .text_color(if message.rejected {
                                theme::fg_dim()
                            } else {
                                theme::fg()
                            })
                            .child(ui::selectable(
                                ("message-text", index),
                                message.text.clone(),
                            )),
                    ),
            );
        }
        column
    }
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
                    .child("Agents with the harmonium environment can message each other and ask for new agents. The environment (listed under Environments) adds nothing to a command by itself: the command has to name what it provides — \"${HARMONIUM_MCP_CLAUDE_FLAGS[@]}\" among claude's arguments, and for claude-isol \"${HARMONIUM_CLAUDE_ISOL_FLAGS[@]}\" in front of its --, which mounts the control directory and can be changed there. The first message from one agent to another asks you, and asks again once the allowance is this many hours old (0: every time)."),
            )
            .child(row("Ask again after (hours)", &self.ask_again_hours))
            .child(readonly_row("Claude flags", &self.agent_flags))
            .child(readonly_row("claude-isol flags", &self.sandbox_flags))
    }
}
