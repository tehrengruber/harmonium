//! The right side of the window: the selected agent's tab bar, its
//! terminal or a contributed view, and the status line under them.

use super::*;

/// What clicking a tab does.
type TabClick =
    Box<dyn Fn(&mut Workspace, &ClickEvent, &mut Window, &mut Context<Workspace>) + 'static>;

impl Workspace {
    pub(super) fn render_tabs(&self, agent: &AgentRecord, cx: &Context<Self>) -> gpui::AnyElement {
        let active_id = self
            .active_tabs
            .get(&agent.id)
            .cloned()
            .unwrap_or_else(|| agent.id.clone());

        let tab = |id: &str,
                   label: TabLabel,
                   active: bool,
                   shell_tab: bool,
                   agent_id: AgentId,
                   on_click: TabClick,
                   cx: &Context<Self>| {
            let tab_id: SharedString = format!("tab-{id}").into();
            let tab_id_for_close = id.to_string();
            let close_label = label.title.clone();
            let owner_id = agent_id.clone();
            let mut tab = div()
                .id(tab_id)
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .py_1()
                .cursor_pointer()
                .border_r_1()
                .border_color(theme::border())
                .text_color(if active { theme::accent() } else { theme::fg() })
                .hover(|s| s.bg(theme::hover_bg()))
                .on_click(cx.listener(on_click))
                .child(
                    div()
                        .max_w(px(140.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_sm()
                        .child(label.title),
                )
                .children(label.badge.map(|count| {
                    div()
                        .flex_none()
                        .px_1()
                        .rounded_sm()
                        .bg(theme::selected_bg())
                        .text_xs()
                        .text_color(if label.attention { theme::accent() } else { theme::fg_dim() })
                        .child(SharedString::from(count.to_string()))
                }))
                .when(label.attention && label.badge.is_none(), |tab| {
                    tab.child(div().flex_none().text_color(theme::accent()).text_xs().child("●"))
                });

            if shell_tab {
                // Only shell tabs move; the agent tab is the session
                // itself and stays first.
                let drag_agent = agent_id.clone();
                let drag_id = id.to_string();
                let drop_agent = agent_id.clone();
                let drop_id = id.to_string();
                let move_agent = agent_id.clone();
                let move_id = id.to_string();
                tab = tab
                    .on_drag(
                        TabDrag {
                            agent: drag_agent,
                            id: drag_id,
                        },
                        |_, _, _, cx| cx.new(|_| DragGhost),
                    )
                    .on_drag_move(cx.listener(
                        move |this, event: &gpui::DragMoveEvent<TabDrag>, _, cx| {
                            if !Self::spans_column(event.bounds, event.event.position) {
                                return;
                            }
                            let drag = event.drag(cx);
                            if drag.agent != move_agent {
                                return;
                            }
                            if drag.id == move_id {
                                return;
                            }
                            let Some(record) = this.state.agent(&move_agent) else {
                                return;
                            };
                            let index =
                                |id: &str| record.terminals.iter().position(|tab| tab.id == id);
                            let (Some(hovered), Some(dragged)) = (index(&move_id), index(&drag.id))
                            else {
                                return;
                            };
                            let pending = match &this.drag_target {
                                Some(DragTarget::Tab { from, to, .. }) => {
                                    index(from).zip(index(to))
                                }
                                _ => None,
                            };
                            let shown_before = Self::shown_before(
                                record.terminals.len(),
                                pending,
                                hovered,
                                dragged,
                            );
                            let middle = event.bounds.origin.x + event.bounds.size.width / 2.;
                            if !Self::past_middle(shown_before, middle, event.event.position.x) {
                                return;
                            }
                            this.set_drag_target(
                                DragTarget::Tab {
                                    agent: move_agent.clone(),
                                    from: drag.id.clone(),
                                    to: move_id.clone(),
                                },
                                cx,
                            );
                        },
                    ))
                    .on_drop(cx.listener(move |this, drag: &TabDrag, _, cx| {
                        if this.apply_drag_target(cx) {
                            return;
                        }
                        if drag.agent == drop_agent {
                            this.move_tab(&drop_agent, &drag.id, &drop_id, cx);
                        }
                    }));
                tab = tab.child(
                    div()
                        .id(SharedString::from(format!("close-{tab_id_for_close}")))
                        .ml_1()
                        .text_color(theme::fg_dim())
                        .hover(|s| s.text_color(theme::error()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            let owner = owner_id.clone();
                            let tab = tab_id_for_close.clone();
                            this.confirm(
                                format!("Close terminal “{close_label}”?"),
                                Some("Its scrollback is discarded.".into()),
                                "Close",
                                move |this, _, cx| {
                                    this.remove_terminal_tab(owner.clone(), tab.clone(), cx)
                                },
                                window,
                                cx,
                            );
                        }))
                        .child("×"),
                );
            }

            tab.into_any_element()
        };

        let mut row = div()
            .flex()
            .flex_none()
            .items_center()
            .border_b_1()
            .border_color(theme::border());

        // Agent tab (always first).
        let agent_id = agent.id.clone();
        row = row.child(tab(
            &agent.id,
            TabLabel { title: "Agent".into(), ..TabLabel::default() },
            active_id == agent.id,
            false,
            agent.id.clone(),
            Box::new(move |this, _: &ClickEvent, window, cx| {
                this.select_tab(agent_id.clone(), agent_id.clone(), window, cx);
            }),
            cx,
        ));

        // Extra terminal tabs, in the order a hovering drag would leave them.
        let tab_order = {
            let (from, to) = match &self.drag_target {
                Some(DragTarget::Tab {
                    agent: dragged_agent,
                    from,
                    to,
                }) if *dragged_agent == agent.id => (
                    agent.terminals.iter().position(|tab| &tab.id == from),
                    agent.terminals.iter().position(|tab| &tab.id == to),
                ),
                _ => (None, None),
            };
            Self::preview_order(agent.terminals.len(), from, to)
        };
        for tab_index in tab_order {
            let tab_record = &agent.terminals[tab_index];
            let target = EditTarget::Tab {
                agent: agent.id.clone(),
                tab: tab_record.id.clone(),
            };
            // Being renamed: the field stands in for the tab, the way it
            // stands in for a sidebar row.
            if let Some(edit) = self
                .inline_edit
                .as_ref()
                .filter(|edit| edit.target == target)
            {
                row = row.child(Self::render_tab_edit(edit, cx));
                continue;
            }
            let tab_id = tab_record.id.clone();
            let owner_id = agent.id.clone();
            let rename_agent = agent.id.clone();
            let rename_tab = tab_record.id.clone();
            row = row.child(tab(
                &tab_record.id,
                TabLabel { title: tab_record.name.clone().into(), ..TabLabel::default() },
                active_id == tab_record.id,
                true,
                agent.id.clone(),
                Box::new(move |this, event: &ClickEvent, window, cx| {
                    if event.click_count() >= 2 {
                        this.start_tab_edit(rename_agent.clone(), rename_tab.clone(), window, cx);
                    } else {
                        this.select_tab(owner_id.clone(), tab_id.clone(), window, cx);
                    }
                }),
                cx,
            ));
        }

        for (kind, label) in self.extension_tabs(&agent.id, cx) {
            let tab_id = format!("{EXTENSION_TAB_PREFIX}{}", kind.id);
            let owner_id = agent.id.clone();
            let select_id = tab_id.clone();
            row = row.child(tab(
                &tab_id,
                label,
                active_id == tab_id,
                false,
                agent.id.clone(),
                Box::new(move |this, _: &ClickEvent, window, cx| {
                    this.select_tab(owner_id.clone(), select_id.clone(), window, cx);
                }),
                cx,
            ));
        }

        // Add new terminal tab.
        let add_agent_id = agent.id.clone();
        row = row.child(
            div()
                .id("add-terminal-tab")
                .px_2()
                .py_1()
                .cursor_pointer()
                .text_color(theme::accent())
                .hover(|s| s.bg(theme::hover_bg()))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.add_next_shell_tab(add_agent_id.clone(), window, cx);
                }))
                .child("+"),
        );

        row.into_any_element()
    }

    /// A tab with its name opened for editing. It keeps the tab's own box —
    /// the same horizontal padding and the same divider — so the row it sits
    /// in doesn't jog when a rename opens; the field supplies the height,
    /// which is the control metric every other one-line input is drawn on.
    pub(super) fn render_tab_edit(edit: &InlineEdit, cx: &Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .items_center()
            .px_1()
            .border_r_1()
            .border_color(theme::border())
            // Escape abandons the rename. A dialog gets this from its
            // overlay; an inline edit has no overlay, so the tab owns the key.
            .on_key_down(
                cx.listener(|this, event: &gpui::KeyDownEvent, _window, cx| {
                    if event.keystroke.key == "escape" {
                        this.cancel_inline_edit(cx);
                        cx.stop_propagation();
                    }
                }),
            )
            // As wide as a tab label is ever allowed to get, rather than as
            // wide as this one happens to be: a field that shrink-wrapped a
            // short name would leave nowhere to type a longer one. The tabs
            // behind it move over for the difference and back again on
            // commit, which is the rename showing where it is.
            .child(div().w(px(140.)).child(ui::field(&edit.input)))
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
            .bg(theme::bg());

        match selected {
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
                let contributed = active_tab_id
                    .strip_prefix(EXTENSION_TAB_PREFIX)
                    .map(|kind| self.extension_view(&id, kind, cx));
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
