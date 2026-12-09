//! The right side of the window: the selected agent's tab bar, its
//! terminal or a contributed view, and the status line under them.

use super::*;

use gpui_component::tab::{Tab, TabBar};
use gpui_component::Sizable as _;

impl Workspace {
    /// The agent's tab row: its session, always first, then its shell tabs
    /// and the tabs extensions give it, in the order they were dragged into,
    /// and a "+" for another shell.
    pub(super) fn render_tabs(&self, agent: &AgentRecord, cx: &Context<Self>) -> gpui::AnyElement {
        let active_id = self
            .active_tabs
            .get(&agent.id)
            .cloned()
            .unwrap_or_else(|| agent.id.clone());
        // Tab ids in the order they are shown, for the bar's selection.
        let mut ids: Vec<String> = Vec::new();
        let mut tabs: Vec<Tab> = Vec::new();

        // The session tab, always first.
        let agent_id = agent.id.clone();
        ids.push(agent.id.clone());
        tabs.push(
            TabLabel {
                title: "Agent".into(),
                ..TabLabel::default()
            }
            .tab()
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.show_tab(agent_id.clone(), agent_id.clone(), window, cx);
            }))
            .debug_selector(|| "tab:agent".into()),
        );

        // The rest, in the order a hovering drag would leave them.
        let order = self.tab_order(agent, cx);
        let (from, to) = match &self.drag_target {
            Some(DragTarget::Tab {
                agent: dragged_agent,
                from,
                to,
            }) if *dragged_agent == agent.id => (
                order.iter().position(|id| id == from),
                order.iter().position(|id| id == to),
            ),
            _ => (None, None),
        };
        let mut extension_tabs: Vec<_> = self.extension_tabs(&agent.id, cx).collect();
        for index in Self::preview_order(order.len(), from, to) {
            let tab_id = &order[index];
            if let Some(kind) = tab_id.strip_prefix(EXTENSION_TAB_PREFIX) {
                let Some(at) = extension_tabs
                    .iter()
                    .position(|(tab, _)| tab.id.as_ref() == kind)
                else {
                    continue;
                };
                let (_, label) = extension_tabs.swap_remove(at);
                ids.push(tab_id.clone());
                let (owner_id, show_id) = (agent.id.clone(), tab_id.clone());
                let selector = format!("tab:{tab_id}");
                let tab = label
                    .tab()
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.show_tab(owner_id.clone(), show_id.clone(), window, cx);
                    }))
                    .debug_selector(move || selector.clone());
                tabs.push(Self::draggable_tab(tab, &agent.id, tab_id, cx));
                continue;
            }
            let Some(tab_record) = agent.terminals.iter().find(|tab| tab.id == *tab_id) else {
                continue;
            };
            ids.push(tab_id.clone());
            let target = EditTarget::Tab {
                agent: agent.id.clone(),
                tab: tab_record.id.clone(),
            };
            // Being renamed: the field stands in for the label, the way it
            // stands in for a sidebar row.
            if let Some(edit) = self
                .inline_edit
                .as_ref()
                .filter(|edit| edit.target == target)
            {
                tabs.push(Tab::new().px_1p5().child(Self::render_tab_edit(edit, cx)));
                continue;
            }
            tabs.push(self.render_shell_tab(&agent.id, tab_record, cx));
        }

        // Tabs an extension opened for a file come after the rest, in the
        // order they were opened; they are not part of the dragged order.
        for opened in self.opened_tabs.get(&agent.id).into_iter().flatten() {
            ids.push(opened.id.clone());
            tabs.push(self.render_opened_tab(&agent.id, opened, cx));
        }

        let add_agent_id = agent.id.clone();
        let add = div()
            .id("add-terminal-tab")
            .px_2()
            .cursor_pointer()
            .text_color(theme::accent())
            .hover(|s| s.bg(theme::hover_bg()))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.add_next_shell_tab(add_agent_id.clone(), window, cx);
            }))
            .debug_selector(|| "add-terminal-tab".into())
            .child("+");

        TabBar::new("agent-tabs")
            .underline()
            .small()
            // Off the sidebar's edge, as the terminal under it is.
            .pl_2()
            .max_width(theme::rem_size(cx) * 8.75)
            // The overflow menu also makes the bar draw `last_empty_space`,
            // which is where "+" goes: right after the last tab.
            .menu(true)
            .last_empty_space(add)
            .selected_index(ids.iter().position(|id| *id == active_id).unwrap_or(0))
            .children(tabs)
            .into_any_element()
    }

    /// A tab an extension opened: selected by a click, closed by its ×
    /// without asking, since closing it loses nothing.
    fn render_opened_tab(&self, agent_id: &AgentId, opened: &OpenedTab, cx: &Context<Self>) -> Tab {
        let (select_agent, select_tab) = (agent_id.clone(), opened.id.clone());
        let (close_agent, close_tab) = (agent_id.clone(), opened.id.clone());
        let close = div()
            .id(SharedString::from(format!("close-{}", opened.id)))
            .text_color(theme::fg_dim())
            .hover(|s| s.text_color(theme::error()))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.close_opened_tab(&close_agent, &close_tab, cx);
            }))
            .debug_selector({
                let selector = format!("close:{}", opened.id);
                move || selector.clone()
            })
            .child("×");
        let selector = format!("tab:{}", opened.id);
        TabLabel {
            title: opened.title.clone(),
            badge: None,
            attention: opened.unseen,
        }
        .closable_tab(close)
        .debug_selector(move || selector.clone())
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            this.show_tab(select_agent.clone(), select_tab.clone(), window, cx);
        }))
    }

    /// A shell tab: selected by a click, renamed by a double-click, closed by
    /// its ×, and moved by dragging it along the row.
    fn render_shell_tab(
        &self,
        agent_id: &AgentId,
        record: &state::TerminalTabRecord,
        cx: &Context<Self>,
    ) -> Tab {
        let tab_id = record.id.clone();
        let (select_agent, select_tab) = (agent_id.clone(), tab_id.clone());
        let (close_agent, close_tab) = (agent_id.clone(), tab_id.clone());
        let close_label = record.name.clone();
        let close = div()
            .id(SharedString::from(format!("close-{tab_id}")))
            .text_color(theme::fg_dim())
            .hover(|s| s.text_color(theme::error()))
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                let owner = close_agent.clone();
                let tab = close_tab.clone();
                this.confirm(
                    format!("Close terminal “{close_label}”?"),
                    Some("Its scrollback is discarded.".into()),
                    "Close",
                    move |this, _, cx| this.remove_terminal_tab(owner.clone(), tab.clone(), cx),
                    window,
                    cx,
                );
            }))
            .debug_selector({
                let selector = format!("close:{tab_id}");
                move || selector.clone()
            })
            .child("×");
        let selector = format!("tab:{tab_id}");
        let tab = TabLabel {
            title: record.name.clone().into(),
            ..TabLabel::default()
        }
        .tab()
        .debug_selector(move || selector.clone())
        .suffix(close)
        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
            if event.click_count() >= 2 {
                this.start_tab_edit(select_agent.clone(), select_tab.clone(), window, cx);
            } else {
                this.show_tab(select_agent.clone(), select_tab.clone(), window, cx);
            }
        }));
        Self::draggable_tab(tab, agent_id, &tab_id, cx)
    }

    /// `tab`, made to move along the row by dragging it: tab `tab_id` of
    /// `agent_id`, which is any of its tabs but its session's.
    fn draggable_tab(tab: Tab, agent_id: &AgentId, tab_id: &str, cx: &Context<Self>) -> Tab {
        let (move_agent, move_id) = (agent_id.clone(), tab_id.to_string());
        let (drop_agent, drop_id) = (agent_id.clone(), tab_id.to_string());
        tab.on_drag(
            TabDrag {
                agent: agent_id.clone(),
                id: tab_id.to_string(),
            },
            |_, _, _, cx| cx.new(|_| DragGhost),
        )
        .on_drag_move(
            cx.listener(move |this, event: &gpui::DragMoveEvent<TabDrag>, _, cx| {
                if !Self::spans_column(event.bounds, event.event.position) {
                    return;
                }
                let drag = event.drag(cx);
                if drag.agent != move_agent || drag.id == move_id {
                    return;
                }
                let Some(order) = this
                    .state
                    .agent(&move_agent)
                    .map(|record| this.tab_order(record, cx))
                else {
                    return;
                };
                let index = |id: &str| order.iter().position(|tab| tab == id);
                let (Some(hovered), Some(dragged)) = (index(&move_id), index(&drag.id)) else {
                    return;
                };
                let pending = match &this.drag_target {
                    Some(DragTarget::Tab { from, to, .. }) => index(from).zip(index(to)),
                    _ => None,
                };
                let shown_before = Self::shown_before(order.len(), pending, hovered, dragged);
                let middle = event.bounds.origin.x + event.bounds.size.width / 2.;
                if !Self::past_middle(shown_before, middle, event.event.position.x) {
                    return;
                }
                let target = DragTarget::Tab {
                    agent: move_agent.clone(),
                    from: drag.id.clone(),
                    to: move_id.clone(),
                };
                this.set_drag_target(target, cx);
            }),
        )
        .on_drop(cx.listener(move |this, drag: &TabDrag, _, cx| {
            if this.apply_drag_target(cx) {
                return;
            }
            if drag.agent == drop_agent {
                this.move_tab(&drop_agent, &drag.id, &drop_id, cx);
            }
        }))
    }

    /// The rename field, in place of a tab's label. As wide as a label is
    /// ever allowed to get, rather than as wide as this one happens to be: a
    /// field that shrink-wrapped a short name would leave nowhere to type a
    /// longer one.
    pub(super) fn render_tab_edit(edit: &InlineEdit, cx: &Context<Self>) -> gpui::AnyElement {
        div()
            .w(gpui::rems(8.75))
            // Escape abandons the rename. A dialog gets this from its
            // overlay; an inline edit has no overlay, so the field owns the key.
            .on_key_down(
                cx.listener(|this, event: &gpui::KeyDownEvent, _window, cx| {
                    if event.keystroke.key == "escape" {
                        this.cancel_inline_edit(cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .child(ui::field(&edit.input))
            .into_any_element()
    }

    pub(super) fn resume_button(id: AgentId, cx: &Context<Self>) -> Stateful<Div> {
        ui::control("resume-agent")
            .px_3()
            .bg(theme::selected_bg())
            .border_color(theme::border())
            .text_color(theme::accent())
            .hover(|s| s.bg(theme::hover_bg()))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.resume_agent(id.clone(), false, cx);
            }))
            .child("Resume session")
    }

    pub(super) fn render_main_pane(&self, cx: &Context<Self>) -> impl IntoElement {
        let selected = self
            .selected
            .as_ref()
            .and_then(|id| self.state.agent(id).cloned());

        let mut pane = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme::surface());

        let draft = self.shown_draft().map(|draft| draft.form.clone());
        match selected {
            None if draft.is_some() => {
                pane = pane.child(div().flex().flex_1().min_h_0().children(draft));
            }
            None => {
                pane = pane.child(
                    div()
                        .flex()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .text_color(theme::fg_dim())
                        .child("Select an agent, or spawn one with + next to a project."),
                );
            }
            Some(agent) => {
                let id = agent.id.clone();
                let resume_id = id.clone();
                pane = pane
                    .child(self.render_tabs(&agent, cx))
                    .child(div().h_px().bg(theme::border()));
                let active_tab_id = self
                    .active_tabs
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| id.clone());
                let contributed = match active_tab_id.strip_prefix(EXTENSION_TAB_PREFIX) {
                    Some(kind) => Some(self.extension_view(&id, kind, cx)),
                    None => active_tab_id.starts_with(OPENED_TAB_PREFIX).then(|| {
                        self.opened_tab(&id, &active_tab_id)
                            .map(|opened| opened.view.clone())
                    }),
                };
                if let Some(contributed) = contributed {
                    // A tab that has since gone away shows the session.
                    let view = contributed
                        .or_else(|| self.terminals.get(&id).map(|view| view.clone().into()));
                    pane = pane.child(div().flex_1().min_h_0().overflow_hidden().children(view));
                } else if let Some(outgoing) = self.outgoing_terminals.get(&active_tab_id) {
                    // A resume is in progress: show the superseded terminal's
                    // last screen. The live terminal is still laid out (so it
                    // gets a size) but invisible until its first output
                    // removes this entry.
                    let mut stack = div()
                        .flex_1()
                        .overflow_hidden()
                        .relative()
                        .child(outgoing.clone());
                    if let Some(view) = self.active_terminal(&id) {
                        stack = stack.child(
                            div()
                                .absolute()
                                .inset_0()
                                .overflow_hidden()
                                .invisible()
                                .child(view.clone()),
                        );
                    }
                    pane = pane.child(stack);
                } else if let Some(view) = self.active_terminal(&id) {
                    pane = pane.child(div().flex_1().overflow_hidden().child(view.clone()));
                } else if self.starting.contains(&id) {
                    // Its environment is being resolved and its setups run.
                    pane = pane.child(
                        div()
                            .flex()
                            .flex_1()
                            .items_center()
                            .justify_center()
                            .text_color(theme::fg_dim())
                            .child("Starting the session…"),
                    );
                } else {
                    pane = pane.child(
                        div()
                            .flex()
                            .flex_1()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_color(theme::fg_dim())
                                    .child("No live session for this agent."),
                            )
                            .child(Self::resume_button(resume_id.clone(), cx)),
                    );
                }
            }
        }

        if self.state.settings.log_panel_open {
            pane = pane.child(self.render_log_panel(cx));
        }

        if let Some(Status { message, level }) = &self.status {
            let tint = if *level == log::Level::Error {
                theme::error()
            } else {
                theme::fg_dim()
            };
            pane = pane.child(
                div()
                    .flex()
                    .items_start()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .border_t_1()
                    .border_color(theme::border())
                    .text_xs()
                    .text_color(tint)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(ui::selectable("status-message", message.clone())),
                    )
                    // Dismissable, because the line stays until something
                    // else replaces it — and the thing it is reporting is
                    // often the last thing that happens for a while.
                    .child(
                        Self::row_action(
                            "dismiss-status",
                            tint,
                            theme::fg(),
                            "×",
                            |this, _window, cx| this.dismiss_status(cx),
                            cx,
                        )
                        .text_xs()
                        // Tagged so a test can assert the line comes with a
                        // way out of it, not just with a message.
                        .debug_selector(|| "dismiss-status".into()),
                    ),
            );
        }

        pane
    }
}
