//! The right side of the window: the selected agent's tab bar, its
//! terminal or a contributed view, and the status line under them.

use super::panes::PaneView;
use super::*;

use gpui_component::menu::PopupMenuItem;
use gpui_component::tab::{Tab, TabBar};
use gpui_component::Sizable as _;

impl Workspace {
    /// The tab row of `agent`'s pane `view`: its tabs as drawn, the one it
    /// shows selected, and a "+" for another shell there. A tab's context
    /// menu splits it off into a pane of its own. The grip at its head, of
    /// the `panes` there is more than one, moves the whole pane.
    fn render_tabs(
        &self,
        agent: &AgentRecord,
        view: &PaneView,
        panes: usize,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let (pane, tabs, shown) = (view.index, &view.tabs, view.showing.as_deref());
        let mut extension_tabs: Vec<_> = self.extension_tabs(&agent.id, cx).collect();
        // The tabs drawn, and their ids, for the selection and the menu.
        let mut ids: Vec<String> = Vec::new();
        let mut row: Vec<Tab> = Vec::new();
        for tab_id in tabs {
            let tab = if *tab_id == agent.id {
                let (owner, show) = (agent.id.clone(), agent.id.clone());
                let label = TabLabel {
                    title: "Agent".into(),
                    ..TabLabel::default()
                };
                let tab = label
                    .tab()
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.show_tab(owner.clone(), show.clone(), window, cx);
                    }))
                    .debug_selector(|| "tab:agent".into());
                Self::draggable_tab(tab, label, &agent.id, tab_id, pane, cx)
            } else if let Some(kind) = tab_id.strip_prefix(EXTENSION_TAB_PREFIX) {
                let Some(at) = extension_tabs
                    .iter()
                    .position(|(tab, _)| tab.id.as_ref() == kind)
                else {
                    continue;
                };
                let (_, label) = extension_tabs.swap_remove(at);
                let (owner, show) = (agent.id.clone(), tab_id.clone());
                let selector = format!("tab:{tab_id}");
                let tab = label
                    .tab()
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.show_tab(owner.clone(), show.clone(), window, cx);
                    }))
                    .debug_selector(move || selector.clone());
                Self::draggable_tab(tab, label, &agent.id, tab_id, pane, cx)
            } else if let Some(opened) = self.opened_tab(&agent.id, tab_id) {
                self.render_opened_tab(&agent.id, opened, pane, cx)
            } else if let Some(record) = agent.terminals.iter().find(|tab| tab.id == *tab_id) {
                let target = EditTarget::Tab {
                    agent: agent.id.clone(),
                    tab: record.id.clone(),
                };
                // Being renamed: the field stands in for the label, the way it
                // stands in for a sidebar row.
                match self
                    .inline_edit
                    .as_ref()
                    .filter(|edit| edit.target == target)
                {
                    Some(edit) => Tab::new().px_1p5().child(Self::render_tab_edit(edit, cx)),
                    None => self.render_shell_tab(&agent.id, record, pane, cx),
                }
            } else {
                continue;
            };
            ids.push(tab_id.clone());
            row.push(tab);
        }

        let (add_agent, beside) = (agent.id.clone(), view.base.first().cloned());
        let add = div()
            .id("add-terminal-tab")
            .px_2()
            .cursor_pointer()
            .text_color(theme::accent())
            .hover(|s| s.bg(theme::hover_bg()))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.add_next_shell_tab(add_agent.clone(), beside.clone(), window, cx);
            }))
            .debug_selector(move || {
                if pane == 0 {
                    "add-terminal-tab".into()
                } else {
                    format!("add-terminal-tab:{pane}")
                }
            })
            .child("+");
        let selected = shown
            .and_then(|shown| ids.iter().position(|id| id == shown))
            .unwrap_or(usize::MAX);
        // The grip the settings' lists reorder with, at the head of the row:
        // dragged, it moves this whole pane across the ones it is held over.
        // Only a split view has an order to change.
        let prefix = if panes > 1 {
            let (agent, pane) = (agent.id.clone(), view.pane);
            div()
                .id(("pane-grip", pane))
                .px_1()
                .flex_none()
                .self_stretch()
                .flex()
                .items_center()
                .rounded(theme::CORNER_RADIUS)
                .text_color(theme::fg_dim())
                .cursor_grab()
                .hover(|s| s.bg(theme::selected_bg()).text_color(theme::fg()))
                .tooltip(|window, cx| {
                    gpui_component::tooltip::Tooltip::new("Drag to reorder").build(window, cx)
                })
                .debug_selector(move || format!("pane-grip:{pane}"))
                .child(crate::reorder::GRIP)
                .on_drag(PaneDrag { agent, pane }, |_, _, _, cx| {
                    cx.new(|_| DragGhost)
                })
                .into_any_element()
        } else {
            // Nothing to grab where one pane fills the view: no order to
            // change.
            div().into_any_element()
        };
        let (workspace, menu_agent, menu_ids) =
            (cx.entity().downgrade(), agent.id.clone(), ids.clone());
        TabBar::new(("agent-tabs", pane))
            .underline()
            .small()
            // Off the sidebar's edge, as the terminal under it is.
            .pl_2()
            .prefix(prefix)
            .max_width(theme::rem_size(cx) * 8.75)
            // The overflow menu also makes the bar draw `last_empty_space`,
            // which is where "+" goes: right after the last tab.
            .menu(true)
            .last_empty_space(add)
            .selected_index(selected)
            .children(row)
            .context_menu(move |index, mut menu, _, _| {
                let Some(tab) = menu_ids.get(index) else {
                    return menu;
                };
                for (label, right) in [("Split right", true), ("Split left", false)] {
                    let (workspace, agent, tab) =
                        (workspace.clone(), menu_agent.clone(), tab.clone());
                    // Small, like the review's menus: its own text, not
                    // the menu's larger one.
                    let item = PopupMenuItem::element(move |_, _| div().text_xs().child(label))
                        .accessibility_label(label)
                        .on_click(move |_, window, cx| {
                            workspace
                                .update(cx, |this, cx| {
                                    this.split_tab(&agent, &tab, right, window, cx)
                                })
                                .ok();
                        });
                    menu = menu.item(item);
                }
                menu
            })
            .into_any_element()
    }

    /// A tab an extension opened: selected by a click, closed by its ×
    /// without asking, since closing it loses nothing.
    fn render_opened_tab(
        &self,
        agent_id: &AgentId,
        opened: &OpenedTab,
        pane: usize,
        cx: &Context<Self>,
    ) -> Tab {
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
        let label = TabLabel {
            title: opened.title.clone(),
            badge: None,
            attention: opened.unseen,
        };
        let tab = label
            .closable_tab(close)
            .debug_selector(move || selector.clone())
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.show_tab(select_agent.clone(), select_tab.clone(), window, cx);
            }));
        Self::draggable_tab(tab, label, agent_id, &opened.id, pane, cx)
    }

    /// A shell tab: selected by a click, renamed by a double-click, closed by
    /// its ×, and dragged like any other tab.
    fn render_shell_tab(
        &self,
        agent_id: &AgentId,
        record: &state::TerminalTabRecord,
        pane: usize,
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
        let label = TabLabel {
            title: record.name.clone().into(),
            ..TabLabel::default()
        };
        let tab = label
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
        Self::draggable_tab(tab, label, agent_id, &tab_id, pane, cx)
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
            Some(agent) => pane = pane.child(self.render_panes(&agent, cx)),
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

    /// `agent`'s panes side by side, each its row of tabs over the tab it
    /// shows, with a tab being dragged drawn where it would land.
    fn render_panes(&self, agent: &AgentRecord, cx: &Context<Self>) -> gpui::AnyElement {
        let views = self.pane_views(agent, cx);
        let panes = (views.iter())
            .map(|pane| (self.render_pane(agent, pane, views.len(), cx), pane.share))
            .collect();
        div()
            .id("panes")
            .flex()
            .flex_1()
            .min_h_0()
            .on_drop(cx.listener(|this, _: &TabDrag, window, cx| {
                this.apply_drag_target(window, cx);
            }))
            .child(self.pane_row(&agent.id, panes, cx))
            .into_any_element()
    }

    /// One of `agent`'s panes: its row of tabs over the tab it shows, and a
    /// column a dragged pane can be dropped onto — of the `panes` there are.
    fn render_pane(
        &self,
        agent: &AgentRecord,
        pane: &PaneView,
        panes: usize,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let index = pane.index;
        let bar = self.render_tabs(agent, pane, panes, cx);
        let content = match &pane.showing {
            Some(tab) => self.render_tab_content(agent, tab, cx),
            None => div().into_any_element(),
        };
        let (owner, touched) = (agent.id.clone(), pane.showing.clone());
        // Where this column is in the layout, and what a drag held over it
        // would put there.
        let (place, pane_agent) = (pane.pane, agent.id.clone());
        div()
            .id(("pane", index))
            .size_full()
            .min_w_0()
            .flex()
            .flex_col()
            // A pane the pointer of a dragged pane is over: it takes the
            // dragged one's place once the pointer is past this one's middle,
            // as a dragged row of the sidebar and a dragged tab do. Every
            // column hears every move of the drag, so this one checks the
            // pointer is along its own width — the axis a row of panes is put
            // in order on.
            .on_drag_move(
                cx.listener(move |this, event: &gpui::DragMoveEvent<PaneDrag>, _, cx| {
                    let drag = event.drag(cx);
                    if drag.agent != pane_agent {
                        return;
                    }
                    let position = event.event.position;
                    if position.x < event.bounds.left() || position.x >= event.bounds.right() {
                        return;
                    }
                    // Over its own column the preview is left alone: taking the
                    // place it is drawn in would flip the columns back.
                    if place == drag.pane {
                        return;
                    }
                    let pending = match &this.drag_target {
                        Some(DragTarget::Pane { from, to, .. }) => Some((*from, *to)),
                        _ => None,
                    };
                    let shown_before = Self::shown_before(panes, pending, place, drag.pane);
                    let middle = event.bounds.origin.x + event.bounds.size.width / 2.;
                    if !Self::past_middle(shown_before, middle, position.x) {
                        return;
                    }
                    this.set_drag_target(
                        DragTarget::Pane {
                            agent: drag.agent.clone(),
                            from: drag.pane,
                            to: place,
                        },
                        cx,
                    );
                }),
            )
            .on_drop(cx.listener(|this, _: &PaneDrag, window, cx| {
                this.apply_drag_target(window, cx);
            }))
            // A press anywhere in a pane puts the keyboard there. Before
            // what is pressed reacts, so that a field pressed in it keeps
            // the keyboard it takes.
            .capture_any_mouse_down(cx.listener(move |this, _, window, cx| {
                if let Some(tab) = &touched {
                    if this.active_tab(&owner, cx) != *tab {
                        this.show_tab(owner.clone(), tab.clone(), window, cx);
                    }
                }
            }))
            .child(
                Self::snapping_row(bar, &agent.id, index, pane.base.clone(), cx).when_some(
                    pane.marked,
                    |row, marked| {
                        row.border_t_2()
                            .border_color(if marked {
                                theme::accent()
                            } else {
                                gpui::transparent_black()
                            })
                            .when(marked, |row| {
                                row.debug_selector(move || format!("focused-pane:{index}"))
                            })
                    },
                ),
            )
            .child(div().h_px().bg(theme::border()))
            .child(self.drop_target(content, &agent.id, index, cx))
            .into_any_element()
    }

    /// What tab `tab` of `agent`'s shows: its terminal, or the view an
    /// extension gave it, or why there is neither.
    fn render_tab_content(
        &self,
        agent: &AgentRecord,
        tab: &str,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let id = &agent.id;
        let contributed = match tab.strip_prefix(EXTENSION_TAB_PREFIX) {
            Some(kind) => Some(self.extension_view(id, kind, cx)),
            None => tab
                .starts_with(OPENED_TAB_PREFIX)
                .then(|| self.opened_tab(id, tab).map(|opened| opened.view.clone())),
        };
        if let Some(view) = contributed {
            // A view not opened yet is, before the next draw: see
            // `ready_shown_tabs`.
            return div()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .children(view)
                .into_any_element();
        }
        let terminal = self.terminals.get(tab);
        if let Some(outgoing) = self.outgoing_terminals.get(tab) {
            // A resume is in progress: show the superseded terminal's
            // last screen. The live terminal is still laid out (so it
            // gets a size) but invisible until its first output
            // removes this entry.
            return div()
                .flex_1()
                .overflow_hidden()
                .relative()
                .child(outgoing.clone())
                .children(terminal.map(|view| {
                    div()
                        .absolute()
                        .inset_0()
                        .overflow_hidden()
                        .invisible()
                        .child(view.clone())
                }))
                .into_any_element();
        }
        if let Some(view) = terminal {
            return div()
                .flex_1()
                .overflow_hidden()
                .child(view.clone())
                .into_any_element();
        }
        if self.starting.contains(id) {
            // Its environment is being resolved and its setups run.
            return div()
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .text_color(theme::fg_dim())
                .child("Starting the session…")
                .into_any_element();
        }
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
            .child(Self::resume_button(id.clone(), cx))
            .into_any_element()
    }
}
