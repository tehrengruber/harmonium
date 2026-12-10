//! The sidebar: projects, their groups and agents, the filter over them,
//! and dragging rows and tabs into a new order.

use super::*;
use gpui::{actions, KeyBinding};

/// Key context of the filter field. Deeper than the window root, so the keys
/// bound here outrank its tab/shift-tab focus traversal; the field itself
/// passes enter, tab and escape on, being single-line.
const FILTER_CONTEXT: &str = "SidebarFilter";

actions!(
    sidebar_filter,
    [NextMatch, PreviousMatch, OpenMatch, LeaveFilter]
);

/// Call after the component library's own `init`, whose root bindings these
/// override.
pub(crate) fn init(cx: &mut App) {
    cx.bind_keys([
        // Into the filter from wherever the keyboard is — the terminal leaves
        // ctrl-shift chords to the app. Not from another text field, whose
        // dialog would be left behind without the keyboard.
        KeyBinding::new(
            crate::platform::keys::FOCUS_FILTER,
            crate::FocusFilter,
            Some("!Input"),
        ),
        KeyBinding::new("tab", NextMatch, Some(FILTER_CONTEXT)),
        KeyBinding::new("shift-tab", PreviousMatch, Some(FILTER_CONTEXT)),
        KeyBinding::new("enter", OpenMatch, Some(FILTER_CONTEXT)),
        KeyBinding::new("escape", LeaveFilter, Some(FILTER_CONTEXT)),
    ]);
}

impl Workspace {
    /// Move `from` to sit where `to` currently is, the usual list-drag
    /// behaviour. Indices out of range leave the list as it is.
    pub(super) fn reorder<T>(items: &mut Vec<T>, from: usize, to: usize) {
        if from == to || from >= items.len() || to >= items.len() {
            return;
        }
        let item = items.remove(from);
        items.insert(to, item);
    }

    /// A drag only tracks the axis it moves along: leaving the row sideways —
    /// out of the sidebar, or below the tab bar — should not stop the list
    /// from following the pointer.
    pub(super) fn spans_row(bounds: Bounds<Pixels>, position: Point<Pixels>) -> bool {
        position.y >= bounds.origin.y && position.y < bounds.origin.y + bounds.size.height
    }

    pub(super) fn spans_column(bounds: Bounds<Pixels>, position: Point<Pixels>) -> bool {
        position.x >= bounds.origin.x && position.x < bounds.origin.x + bounds.size.width
    }

    /// A row/tab claims the drag once the pointer is past its middle, rather
    /// than clear of it: half a row of travel is enough to land in the slot,
    /// and the remaining half is the hysteresis that stops it oscillating.
    pub(super) fn past_middle(shown_before: bool, middle: Pixels, position: Pixels) -> bool {
        if shown_before {
            position <= middle
        } else {
            position >= middle
        }
    }

    /// Whether `hovered` currently renders before `dragged` — which half of
    /// the hovered row counts depends on the direction of travel, and the
    /// preview, not the stored order, is what the user sees.
    pub(super) fn shown_before(
        len: usize,
        pending: Option<(usize, usize)>,
        hovered: usize,
        dragged: usize,
    ) -> bool {
        let order = Self::preview_order(len, pending.map(|p| p.0), pending.map(|p| p.1));
        let position = |item: usize| order.iter().position(|&i| i == item).unwrap_or(item);
        position(hovered) < position(dragged)
    }

    /// Display order for a list of `len` items with the pending move applied,
    /// as indices into the real list.
    pub(super) fn preview_order(len: usize, from: Option<usize>, to: Option<usize>) -> Vec<usize> {
        let mut order: Vec<usize> = (0..len).collect();
        if let (Some(from), Some(to)) = (from, to) {
            Self::reorder(&mut order, from, to);
        }
        order
    }

    /// Commit the previewed move. The preview is authoritative: once the list
    /// has reordered on screen the row under the pointer is the dragged item
    /// itself, so recomputing from the drop target would be a no-op.
    pub(super) fn apply_drag_target(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(target) = self.drag_target.clone() else {
            return false;
        };
        match target {
            DragTarget::Project { from, to } => self.move_project(from, to, cx),
            DragTarget::Agent {
                project_index,
                from,
                to,
                group,
            } => self.move_agent(project_index, &from, to.as_ref(), group, cx),
            DragTarget::Group { project, from, to } => self.move_group(project, from, to, cx),
            DragTarget::Tab { agent, from, to } => self.move_tab(&agent, &from, &to, cx),
        }
        true
    }

    /// The chrome every row in the sidebar shares — projects, agents, group
    /// headers and the two "new …" rows alike: one line high, its own hover
    /// highlight, and a click target spanning the panel. What tells the kinds
    /// apart is behaviour, not shape, so the caller adds the drag, drop and
    /// click handling and any indentation of its own.
    pub(super) fn sidebar_row(id: impl Into<ElementId>) -> Stateful<Div> {
        div()
            .id(id)
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .rounded(theme::CORNER_RADIUS)
            .cursor_pointer()
            .hover(|s| s.bg(theme::hover_bg()))
    }

    /// An action at the right end of a sidebar row. Rendered only while its
    /// row is hovered — see [`Workspace::hovered_row`] — so a row at rest is
    /// just its name, with the full width to show it in.
    ///
    /// The tints reach a text glyph through the inherited text style. An
    /// `svg` icon is not text: gpui paints one from its *own* computed
    /// `text.color` and inherits nothing, so an svg passed here has to carry
    /// its colour, and the hover tint reaches only the background behind it.
    pub(super) fn row_action(
        id: impl Into<ElementId>,
        tint: Hsla,
        hover_tint: Hsla,
        icon: impl IntoElement,
        action: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .flex_none()
            .px_1()
            .rounded(theme::CORNER_RADIUS)
            // The same size as the label beside it, so a glyph action sits
            // on the row's text metrics instead of the panel's default.
            .text_sm()
            .text_color(tint)
            .hover(move |s| s.bg(theme::selected_bg()).text_color(hover_tint))
            .on_click(cx.listener(move |this, _, window, cx| {
                // Without this the row underneath also selects, folds, or
                // opens its own editor.
                cx.stop_propagation();
                action(this, window, cx);
            }))
            .child(icon)
    }

    /// An icon for a sidebar action. Sized in rems like the text beside it,
    /// so both grow together with the font-size setting and keep sharing the
    /// row's baseline — an icon needs no nudging to sit level, and a nudge is
    /// only ever right at the one size it was measured at.
    /// The colour is the svg's own: gpui paints one from its computed text
    /// colour and inherits nothing from the element around it, so an icon
    /// tinted by its container comes out invisible.
    pub(super) fn row_icon(path: &'static str, color: Hsla) -> gpui::Svg {
        svg().path(path).size_3().text_color(color)
    }

    /// The name a sidebar row carries: one line, taking whatever width the
    /// actions leave it and clipping rather than wrapping.
    pub(super) fn row_label(text: impl Into<SharedString>, color: Hsla) -> Div {
        div().flex_1().min_w_0().overflow_hidden().child(
            div()
                .text_color(color)
                .text_sm()
                .whitespace_nowrap()
                .child(text.into()),
        )
    }

    /// What leads an agent's row: a dot for whether its session is up — dim
    /// before it is started, red once it has died — and, while it runs, what
    /// it is doing if an extension can tell.
    pub(super) fn session_indicator(
        started: bool,
        exited: bool,
        activity: Option<Activity>,
    ) -> AnyElement {
        let dot = |color: Hsla| {
            div()
                .text_color(color)
                .text_xs()
                .child("●")
                .into_any_element()
        };
        let indicator = match activity {
            _ if !started => dot(theme::fg_dim()),
            _ if exited => dot(theme::error()),
            None => dot(theme::ok()),
            Some(Activity::Working) => {
                Self::row_icon("icons/hourglass.svg", theme::fg_dim()).into_any_element()
            }
            Some(Activity::Waiting) => {
                Self::row_icon("icons/question.svg", theme::warn()).into_any_element()
            }
            Some(Activity::Done) => {
                Self::row_icon("icons/check.svg", theme::ok()).into_any_element()
            }
        };
        // As wide as the widest, so the name does not move when it changes.
        div()
            .flex_none()
            .w_3()
            .flex()
            .justify_center()
            .child(indicator)
            .into_any_element()
    }

    /// [`Self::session_indicator`] for the agent as it is now.
    pub(super) fn agent_indicator(&self, agent: &AgentId, cx: &App) -> AnyElement {
        let exited = self
            .terminals
            .get(agent)
            .is_some_and(|view| view.read(cx).terminal.read(cx).exited);
        Self::session_indicator(
            self.terminals.contains_key(agent),
            exited,
            self.activities.get(agent).copied(),
        )
    }

    /// A group header's name: small, dim and uppercase, so it reads as a
    /// label rather than as another row. gpui has no letter-spacing, which
    /// is what a label this small would otherwise want.
    pub(super) fn group_label(name: &str, cx: &App) -> Div {
        div()
            .min_w_0()
            .overflow_hidden()
            .text_color(theme::fg_dim())
            .text_size(theme::label_font_size(cx))
            .whitespace_nowrap()
            .child(SharedString::from(name.to_uppercase()))
    }

    /// The rule after a group's name, on the label's baseline, not through
    /// its middle, so it reads as an underline running off the end of the
    /// word. The row centres its children, and centring includes the margin
    /// box — so a top margin of 2n drops the line by n. (`items_baseline`
    /// lands near the x-height instead, and inset is ignored for a flex
    /// child.)
    pub(super) fn group_rule(cx: &App) -> Div {
        div()
            .flex_1()
            .min_w_0()
            .mt(px(f32::from(theme::label_font_size(cx)) * 0.6))
            .h(px(1.))
            .bg(theme::rule())
    }

    /// An agent's name, with what extensions add to it on the same line, so
    /// the row keeps its height.
    pub(super) fn agent_label(name: String, decoration: RowDecoration) -> Div {
        div()
            .flex()
            .items_center()
            .gap_1()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .child(
                div()
                    .flex_none()
                    .text_color(theme::fg())
                    .text_sm()
                    .whitespace_nowrap()
                    .child(SharedString::from(name)),
            )
            .children(decoration.subtitle.map(|subtitle| {
                div()
                    .min_w_0()
                    .text_color(theme::fg_dim())
                    .text_xs()
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .child(SharedString::from(format!("↳ {subtitle}")))
            }))
            .when(decoration.attention, |label| {
                label.child(
                    div()
                        .flex_none()
                        .text_color(theme::accent())
                        .text_xs()
                        .child("●"),
                )
            })
    }

    /// Record (or clear) the row under the pointer. A row's leave arrives
    /// after the next row's enter, so a leave only clears the state when it
    /// still names the row that set it.
    pub(super) fn set_hovered_row(
        &mut self,
        row: HoveredRow,
        hovered: bool,
        cx: &mut Context<Self>,
    ) {
        let next = if hovered {
            Some(row)
        } else if self.hovered_row.as_ref() == Some(&row) {
            None
        } else {
            return;
        };
        if self.hovered_row != next {
            self.hovered_row = next;
            cx.notify();
        }
    }

    pub(super) fn set_drag_target(&mut self, target: DragTarget, cx: &mut Context<Self>) {
        if self.drag_target.as_ref() != Some(&target) {
            self.drag_target = Some(target);
            cx.notify();
        }
    }

    /// Reorder a project's runs. The agents come with it without being
    /// touched: a row belongs to a group by *name*, and the list is drawn
    /// group by group, so moving the header moves everything under it.
    pub(super) fn move_group(
        &mut self,
        project: usize,
        from: usize,
        to: usize,
        cx: &mut Context<Self>,
    ) {
        self.drag_target = None;
        if let Some(project) = self.state.projects.get_mut(project) {
            Self::reorder(&mut project.groups, from, to);
        }
        self.persist(cx);
        cx.notify();
    }

    pub(super) fn move_project(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        self.drag_target = None;
        Self::reorder(&mut self.state.projects, from, to);
        self.persist(cx);
        cx.notify();
    }

    /// Drop an agent onto `to` — or, when `to` is `None`, at the top of
    /// `group`, which is what dropping on a header means. The row adopts the
    /// group it lands in, so one gesture both reorders and regroups.
    pub(super) fn move_agent(
        &mut self,
        project_index: usize,
        from: &AgentId,
        to: Option<&AgentId>,
        group: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.drag_target = None;
        let Some(project) = self.state.projects.get_mut(project_index) else {
            return;
        };
        let index =
            |agents: &[AgentRecord], id: &AgentId| agents.iter().position(|agent| &agent.id == id);
        let Some(from) = index(&project.agents, from) else {
            return;
        };
        // Before any move: setting the group doesn't shift indices.
        project.agents[from].group = group.clone();
        match to {
            Some(to) => {
                let Some(to) = index(&project.agents, to) else {
                    return;
                };
                Self::reorder(&mut project.agents, from, to);
            }
            None => {
                let record = project.agents.remove(from);
                let head = project
                    .agents
                    .iter()
                    .position(|agent| agent.group == group)
                    .unwrap_or(project.agents.len());
                project.agents.insert(head, record);
                // Landing in a folded group would put the row somewhere the
                // user can't see it.
                if let Some(index) = group.as_deref().and_then(|g| project.group_index(g)) {
                    project.groups[index].expanded = true;
                }
            }
        }
        // A drop at a run's edge is ambiguous about which side it lands on;
        // this settles it without disturbing the order inside the run.
        project.normalize_agent_order();
        self.persist(cx);
        cx.notify();
    }

    /// The drag currently hovering `project_index`'s agent rows, in the shape
    /// [`ProjectRecord::previewed_agents`] wants.
    pub(super) fn pending_agent_move(&self, project_index: usize) -> Option<PendingAgentMove<'_>> {
        match &self.drag_target {
            Some(DragTarget::Agent {
                project_index: project,
                from,
                to,
                group,
            }) if *project == project_index => Some(PendingAgentMove {
                from,
                to: to.as_ref(),
                group: group.as_deref(),
            }),
            _ => None,
        }
    }

    /// Move tab `from` to where `to` is shown, among the tabs after the
    /// agent's own.
    pub(super) fn move_tab(
        &mut self,
        agent: &AgentId,
        from: &str,
        to: &str,
        cx: &mut Context<Self>,
    ) {
        self.drag_target = None;
        let Some(mut order) = self
            .state
            .agent(agent)
            .map(|record| self.tab_order(record, cx))
        else {
            return;
        };
        let index = |id: &str| order.iter().position(|tab| tab == id);
        let (Some(from), Some(to)) = (index(from), index(to)) else {
            return;
        };
        Self::reorder(&mut order, from, to);
        let Some(record) = self.state.agent_mut(agent) else {
            return;
        };
        // Extension tabs missing just now keep their places among the rest.
        state::place_missing_tabs(&mut order, &record.tab_order);
        record.tab_order = order;
        self.persist(cx);
        cx.notify();
    }

    /// Empty the filter and put the keyboard back in it, which is where
    /// somebody who just cleared a filter is about to type.
    pub(super) fn clear_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter
            .update(cx, |state, cx| state.set_value(String::new(), window, cx));
        window.focus(&self.filter.focus_handle(cx), cx);
        cx.notify();
    }

    /// ctrl-shift-p. A collapsed sidebar has no filter to type into, so it
    /// opens first.
    pub(super) fn focus_filter(
        &mut self,
        _: &crate::FocusFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.settings.sidebar_collapsed {
            self.state.settings.sidebar_collapsed = false;
            self.persist(cx);
        }
        // What was typed last stays, selected: the next keystroke replaces it.
        window.focus(&self.filter.focus_handle(cx), cx);
        window.dispatch_action(Box::new(SelectAll), cx);
        cx.notify();
    }

    /// What the filter box holds, as typed: `filter_project` folds the case,
    /// and the line that says nothing matched should quote the box, not a
    /// flattened copy of it.
    fn filter_needle(&self, cx: &App) -> String {
        self.filter.read(cx).value().trim().to_string()
    }

    /// The agents the filter shows, with where each sits in
    /// [`Self::sidebar_rows`]: what tab steps through and enter opens.
    /// Nothing while the filter is empty — there is nothing to jump to.
    fn filter_matches(&self, cx: &App) -> Vec<(usize, AgentId)> {
        if self.filter_needle(cx).is_empty() {
            return Vec::new();
        }
        self.sidebar_rows(cx)
            .into_iter()
            .enumerate()
            .filter_map(|(row, item)| match item {
                SidebarRow::Agent { project, agent } => {
                    Some((row, self.state.projects[project].agents[agent].id.clone()))
                }
                _ => None,
            })
            .collect()
    }

    fn step_filter_highlight(&mut self, forward: bool, cx: &mut Context<Self>) {
        let matches = self.filter_matches(cx);
        if matches.is_empty() {
            return;
        }
        let at = self
            .filter_highlight
            .as_ref()
            .and_then(|id| matches.iter().position(|(_, m)| m == id));
        let next = match (at, forward) {
            (None, true) => 0,
            (None, false) => matches.len() - 1,
            (Some(at), true) => (at + 1) % matches.len(),
            (Some(at), false) => (at + matches.len() - 1) % matches.len(),
        };
        let (row, id) = matches[next].clone();
        self.filter_highlight = Some(id);
        // The list draws one element per row, so the row's place in
        // `sidebar_rows` is its place among the list's children.
        self.sidebar_scroll.scroll_to_item(row);
        cx.notify();
    }

    fn next_match(&mut self, _: &NextMatch, _: &mut Window, cx: &mut Context<Self>) {
        self.step_filter_highlight(true, cx);
    }

    fn previous_match(&mut self, _: &PreviousMatch, _: &mut Window, cx: &mut Context<Self>) {
        self.step_filter_highlight(false, cx);
    }

    /// Enter: the highlighted match, or the first. The filter has done its
    /// job then, so it empties and the keyboard goes to the agent.
    fn open_match(&mut self, _: &OpenMatch, window: &mut Window, cx: &mut Context<Self>) {
        let matches = self.filter_matches(cx);
        let Some(target) = self
            .filter_highlight
            .clone()
            .filter(|id| matches.iter().any(|(_, m)| m == id))
            .or_else(|| matches.first().map(|(_, id)| id.clone()))
        else {
            return;
        };
        self.filter
            .update(cx, |state, cx| state.set_value(String::new(), window, cx));
        self.filter_highlight = None;
        self.select_agent(&target, window, cx);
    }

    /// Escape: empty the filter and give the keyboard back to the terminal.
    fn leave_filter(&mut self, _: &LeaveFilter, window: &mut Window, cx: &mut Context<Self>) {
        self.filter
            .update(cx, |state, cx| state.set_value(String::new(), window, cx));
        self.filter_highlight = None;
        self.focus_active_terminal(window, cx);
    }

    /// The sidebar's list, top to bottom: which rows there are, with the
    /// filter, folds and any drag in progress applied. Drawing it is
    /// [`Self::render_sidebar`]'s job, one element per row.
    pub(super) fn sidebar_rows(&self, cx: &App) -> Vec<SidebarRow> {
        self.list_rows(
            &ListView {
                needle: self.filter_needle(cx),
                project_open: &|project| project.expanded,
                group_open: &|_, group| group.expanded,
                editing: true,
            },
            cx,
        )
    }

    /// The rows of a list of the projects and their agents, as `view` has
    /// it: the sidebar's, or an [`picker::AgentPicker`]'s, which is the same
    /// list with folds of its own and nothing to change it by.
    pub(super) fn list_rows(&self, view: &ListView<'_>, cx: &App) -> Vec<SidebarRow> {
        let needle = view.needle.as_str();
        let filtering = !needle.is_empty();
        let mut list = Vec::new();

        if self.state.projects.is_empty() {
            list.push(SidebarRow::NoProjects);
        }

        let project_order = {
            let (from, to) = match &self.drag_target {
                Some(DragTarget::Project { from, to }) if view.editing => (Some(*from), Some(*to)),
                _ => (None, None),
            };
            Self::preview_order(self.state.projects.len(), from, to)
        };
        let mut matched_any = false;
        for project_index in project_order {
            let project = &self.state.projects[project_index];
            let kept = filter_project(project, needle);
            if kept == Filtered::Nothing {
                continue;
            }
            matched_any = true;
            // A match inside a folded project has to be reachable, so a
            // filter opens what it needs to show. The saved fold is
            // untouched: clearing the filter puts the list back as it was.
            let expanded = (view.project_open)(project) || filtering;
            list.push(SidebarRow::Project {
                project: project_index,
                expanded,
            });
            if !expanded {
                continue;
            }
            let drafts = |group: Option<&str>| {
                let drafts = if view.editing {
                    self.drafts_in(&project.path, group, cx)
                } else {
                    Vec::new()
                };
                drafts.into_iter().map(|draft| SidebarRow::Draft { draft })
            };
            if project.agents.is_empty()
                && project.groups.is_empty()
                && drafts(None).next().is_none()
            {
                list.push(SidebarRow::NoAgents {
                    project: project_index,
                });
            }
            let pending = self
                .pending_agent_move(project_index)
                .filter(|_| view.editing);
            let mut rows = project.previewed_agents(pending);
            if let Filtered::Agents(kept) = &kept {
                rows.retain(|row| kept.contains(&row.index));
            }
            let agent = |index| SidebarRow::Agent {
                project: project_index,
                agent: index,
            };
            // The ungrouped run comes first and carries no header:
            // ungrouped is the default state, and naming it would make
            // every project pay for a label it never asked for.
            list.extend(
                rows.iter()
                    .filter(|row| row.group.is_none())
                    .map(|row| agent(row.index)),
            );
            list.extend(drafts(None));
            let group_order = {
                let (from, to) = match &self.drag_target {
                    Some(DragTarget::Group { project, from, to })
                        if *project == project_index && view.editing =>
                    {
                        (Some(*from), Some(*to))
                    }
                    _ => (None, None),
                };
                Self::preview_order(project.groups.len(), from, to)
            };
            for group in group_order {
                let record = &project.groups[group];
                let members: Vec<usize> = rows
                    .iter()
                    .filter(|row| row.group.as_ref() == Some(&record.id))
                    .map(|row| row.index)
                    .collect();
                // A project that matched shows all of itself, empty
                // groups included. One that is only lending its name to
                // some agents shows no header for a group none of them
                // are in — it would claim there is something under it.
                if matches!(kept, Filtered::Agents(_)) && members.is_empty() {
                    continue;
                }
                list.push(SidebarRow::GroupHeader {
                    project: project_index,
                    group,
                });
                // A folded group keeps its header: it is still a drop
                // target, and the only way back to what it holds.
                if (view.group_open)(project, record) || filtering {
                    list.extend(members.into_iter().map(agent));
                }
                // Even in a folded group: it is being written, not stored.
                list.extend(drafts(Some(&record.id)));
            }
            // An action, not content: a filtered list is something to
            // read, and this is a row that offers to change it.
            if !filtering && view.editing {
                list.push(SidebarRow::NewGroup {
                    project: project_index,
                });
            }
        }

        if filtering && !matched_any {
            list.push(SidebarRow::NothingMatches);
        }
        if view.editing {
            list.push(SidebarRow::NewProject);
        }
        list
    }

    pub(super) fn render_sidebar(&self, cx: &Context<Self>) -> gpui::AnyElement {
        // Collapsed: a narrow strip with just an expand button.
        if self.state.settings.sidebar_collapsed {
            return div()
                .flex()
                .flex_col()
                .items_center()
                .w(px(28.))
                .h_full()
                .flex_none()
                .bg(theme::panel())
                .border_r_1()
                .border_color(theme::border())
                .child(div().flex_1())
                .child(
                    div()
                        .id("expand-sidebar")
                        .mb_2()
                        .px_1()
                        .rounded(theme::CORNER_RADIUS)
                        .cursor_pointer()
                        .text_color(theme::fg_dim())
                        .hover(|s| s.bg(theme::hover_bg()).text_color(theme::fg()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.settings.sidebar_collapsed = false;
                            this.persist(cx);
                            cx.notify();
                        }))
                        .group("expand-sidebar")
                        .child(
                            crate::ui::chevron(crate::ui::Chevron::Right)
                                .group_hover("expand-sidebar", |s| s.text_color(theme::fg())),
                        ),
                )
                .into_any_element();
        }

        let needle = self.filter_needle(cx);
        let filtering = !needle.is_empty();
        let note = |text: String| {
            div()
                .p_2()
                .text_color(theme::fg_dim())
                .text_sm()
                .child(text)
                .into_any_element()
        };
        let list = self.sidebar_rows(cx).into_iter().map(|row| match row {
            SidebarRow::NoProjects => note("No projects yet — pick a git repository below.".into()),
            SidebarRow::Project { project, expanded } => {
                self.render_project_row(project, expanded, cx)
            }
            SidebarRow::NoAgents { .. } => div()
                .pl_8()
                .py_0p5()
                .text_color(theme::fg_dim())
                .text_xs()
                .child("no agents")
                .into_any_element(),
            SidebarRow::Agent { project, agent } => {
                self.render_agent_row(project, agent, filtering, cx)
            }
            SidebarRow::GroupHeader { project, group } => {
                self.render_group_header(project, group, cx)
            }
            SidebarRow::NewGroup { project } => self.render_new_group_row(project, cx),
            SidebarRow::Draft { draft } => self.render_draft_row(draft, cx),
            SidebarRow::NothingMatches => note(format!("Nothing matches “{needle}”.")),
            // Adding a project is part of the list rather than a separate
            // button: the row lines up with the project headers, with a `+`
            // where their expand/collapse triangle goes.
            SidebarRow::NewProject => Self::sidebar_row("new-project")
                .py_1()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.add_project_via_picker(cx);
                }))
                .child(div().text_color(theme::accent()).text_sm().w_4().child("+"))
                .child(Self::row_label("New project", theme::fg_dim()))
                .into_any_element(),
        });

        div()
            .flex()
            .flex_col()
            .w(px(self
                .state
                .settings
                .sidebar_width
                .clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH)))
            .h_full()
            .flex_none()
            .bg(theme::panel())
            .border_r_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .pt_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .key_context(FILTER_CONTEXT)
                            .on_action(cx.listener(Self::next_match))
                            .on_action(cx.listener(Self::previous_match))
                            .on_action(cx.listener(Self::open_match))
                            .on_action(cx.listener(Self::leave_filter))
                            .child(ui::field(&self.filter)),
                    )
                    .when(filtering, |row| {
                        row.child(Self::row_action(
                            "clear-filter",
                            theme::fg_dim(),
                            theme::fg(),
                            "×",
                            |this, window, cx| this.clear_filter(window, cx),
                            cx,
                        ))
                    }),
            )
            .child(
                div()
                    .id("sidebar-list")
                    .flex_1()
                    // Without this the list keeps its full content height and
                    // pushes the footer off the window instead of scrolling.
                    .min_h_0()
                    // Rows already truncate their labels; only the vertical
                    // axis should ever scroll.
                    .overflow_x_hidden()
                    .overflow_y_scroll()
                    .track_scroll(&self.sidebar_scroll)
                    // The rows go straight in, not in a column of their own:
                    // the scroll handle can bring only its direct children
                    // into view.
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .p_2()
                    .children(list),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .p_2()
                    .border_t_1()
                    .border_color(theme::border())
                    .child(
                        div().flex().items_center().gap_1().child(
                            div()
                                .id("collapse-sidebar")
                                .px_1()
                                .py_0p5()
                                .rounded(theme::CORNER_RADIUS)
                                .text_color(theme::fg_dim())
                                .text_sm()
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::hover_bg()).text_color(theme::fg()))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.settings.sidebar_collapsed = true;
                                    this.persist(cx);
                                    cx.notify();
                                }))
                                .group("collapse-sidebar")
                                .child(
                                    crate::ui::chevron(crate::ui::Chevron::Left)
                                        .group_hover("collapse-sidebar", |s| {
                                            s.text_color(theme::fg())
                                        }),
                                ),
                        ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .id("toggle-log")
                                    .px_2()
                                    .py_0p5()
                                    .rounded(theme::CORNER_RADIUS)
                                    .text_sm()
                                    .cursor_pointer()
                                    .text_color(if self.state.settings.log_panel_open {
                                        theme::accent()
                                    } else {
                                        theme::fg_dim()
                                    })
                                    .hover(|s| s.bg(theme::hover_bg()).text_color(theme::fg()))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_log_panel(window, cx);
                                    }))
                                    .child("Log"),
                            )
                            .child(
                                div()
                                    .id("open-settings")
                                    .px_2()
                                    .py_0p5()
                                    .rounded(theme::CORNER_RADIUS)
                                    .text_color(theme::fg_dim())
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme::hover_bg()).text_color(theme::fg()))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_settings(window, cx);
                                    }))
                                    .child("⚙"),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_project_row(
        &self,
        project_index: usize,
        expanded: bool,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let project = &self.state.projects[project_index];
        let project_path = project.path.clone();

        let hovered_row = HoveredRow::Project(project_index);
        let is_hovered = self.hovered_row.as_ref() == Some(&hovered_row);
        Self::sidebar_row(("project", project_index))
            .py_1()
            // Tagged so a test can see which rows the filter left:
            // what the sidebar *draws* is the feature, and the rules
            // deciding it pass on their own either way.
            .debug_selector({
                let name = project.name.clone();
                move || format!("project:{name}")
            })
            .on_hover(cx.listener({
                let row = hovered_row.clone();
                move |this, hovered: &bool, _window, cx| {
                    this.set_hovered_row(row.clone(), *hovered, cx)
                }
            }))
            .on_drag(
                ProjectDrag {
                    index: project_index,
                },
                |_, _, _, cx| cx.new(|_| DragGhost),
            )
            .on_drag_move(cx.listener(
                move |this, event: &gpui::DragMoveEvent<ProjectDrag>, _, cx| {
                    // gpui delivers drag moves to every listener of
                    // this type, hovered or not, so the row has to
                    // check for itself — on the drag axis only.
                    if !Self::spans_row(event.bounds, event.event.position) {
                        return;
                    }
                    let from = event.drag(cx).index;
                    // Hovering the dragged row means "leave the
                    // preview as it is"; treating it as a target
                    // would flip the list back and forth.
                    if from == project_index {
                        return;
                    }
                    let pending = match &this.drag_target {
                        Some(DragTarget::Project { from, to }) => Some((*from, *to)),
                        _ => None,
                    };
                    let shown_before =
                        Self::shown_before(this.state.projects.len(), pending, project_index, from);
                    let middle = event.bounds.origin.y + event.bounds.size.height / 2.;
                    if !Self::past_middle(shown_before, middle, event.event.position.y) {
                        return;
                    }
                    this.set_drag_target(
                        DragTarget::Project {
                            from,
                            to: project_index,
                        },
                        cx,
                    );
                },
            ))
            .on_drop(cx.listener(move |this, drag: &ProjectDrag, _, cx| {
                if !this.apply_drag_target(cx) {
                    this.move_project(drag.index, project_index, cx);
                }
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(p) = this.state.projects.get_mut(project_index) {
                    p.expanded = !p.expanded;
                }
                this.persist(cx);
                cx.notify();
            }))
            .child(
                div()
                    .w_4()
                    .flex_none()
                    .flex()
                    .items_center()
                    .child(crate::ui::fold_chevron(expanded)),
            )
            .child(Self::row_label(project.name.clone(), theme::fg()))
            .when(is_hovered, |row| {
                row.child(Self::row_action(
                    ("new-agent", project_index),
                    theme::accent(),
                    theme::accent(),
                    "+",
                    move |this, window, cx| {
                        this.open_draft(project_path.clone(), None, window, cx);
                    },
                    cx,
                ))
                .child(Self::row_action(
                    ("remove-project", project_index),
                    theme::fg_dim(),
                    theme::error(),
                    "×",
                    move |this, _window, cx| this.remove_project(project_index, cx),
                    cx,
                ))
            })
            .into_any_element()
    }

    /// `filtering`: whether the filter's highlight applies.
    fn render_agent_row(
        &self,
        project_index: usize,
        agent_index: usize,
        filtering: bool,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let project = &self.state.projects[project_index];
        let agent = &project.agents[agent_index];
        // Inline description editing initiated from the sidebar
        // replaces the whole row with the input.
        if let Some(edit) = self
            .inline_edit
            .as_ref()
            .filter(|edit| edit.target == EditTarget::Agent(agent.id.clone()))
        {
            return div()
                .ml_4()
                .my_0p5()
                // Escape abandons the rename. A dialog gets
                // this from its overlay; an inline edit has
                // no overlay, so the row owns the key.
                .on_key_down(
                    cx.listener(|this, event: &gpui::KeyDownEvent, _window, cx| {
                        if event.keystroke.key == "escape" {
                            this.cancel_inline_edit(cx);
                            cx.stop_propagation();
                        }
                    }),
                )
                .child(ui::field(&edit.input))
                .into_any_element();
        }

        let id = agent.id.clone();
        let dbl_id = agent.id.clone();
        let is_selected = self.selected.as_ref() == Some(&agent.id);
        let is_highlighted = filtering && self.filter_highlight.as_ref() == Some(&agent.id);
        // An agent with no terminal has not been restored yet,
        // which is not the same as one whose session died: the
        // first is normal and silent, the second is the case worth
        // offering a way out of.
        let exited = self
            .terminals
            .get(&agent.id)
            .is_some_and(|view| view.read(cx).terminal.read(cx).exited);
        let decoration = self.extension_row(&agent.id, cx);
        let indicator = self.agent_indicator(&agent.id, cx);
        let resume_id = agent.id.clone();
        let remove_id = agent.id.clone();
        let remove_name = agent.name.clone();
        let edit_id = agent.id.clone();
        let hovered_row = HoveredRow::Agent(agent.id.clone());
        let is_hovered = self.hovered_row.as_ref() == Some(&hovered_row);
        Self::sidebar_row(("agent", project_index * 1000 + agent_index))
            .debug_selector({
                let name = agent.name.clone();
                move || format!("agent:{name}")
            })
            .gap_2()
            .ml_4()
            .py_1()
            .when(is_selected, |s| s.bg(theme::selected_bg()))
            // An outline, not a fill: the selected agent may be another
            // row, and both have to stay readable. Laid over the row rather
            // than given to it, so it takes no room and the rows keep their
            // height whether or not one is highlighted.
            .when(is_highlighted, |s| {
                s.relative().child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded(theme::CORNER_RADIUS)
                        .border_1()
                        .border_color(theme::accent()),
                )
            })
            .on_drag(
                AgentDrag {
                    project: project_index,
                    id: agent.id.clone(),
                },
                |_, _, _, cx| cx.new(|_| DragGhost),
            )
            .on_drag_move(cx.listener({
                let target = agent.id.clone();
                move |this, event: &gpui::DragMoveEvent<AgentDrag>, _, cx| {
                    if !Self::spans_row(event.bounds, event.event.position) {
                        return;
                    }
                    let drag = event.drag(cx);
                    if drag.project != project_index {
                        return;
                    }
                    let from = drag.id.clone();
                    if from == target {
                        return;
                    }
                    let Some(project) = this.state.projects.get(project_index) else {
                        return;
                    };
                    // Positions in the *previewed* list, not
                    // the stored one: the preview is what the
                    // pointer is travelling over, and with
                    // groups a pending move can have changed
                    // which run the row is in.
                    let rows = project.previewed_agents(this.pending_agent_move(project_index));
                    let shown = |id: &AgentId| {
                        rows.iter()
                            .position(|row| &project.agents[row.index].id == id)
                    };
                    let (Some(hovered), Some(dragged)) = (shown(&target), shown(&from)) else {
                        return;
                    };
                    let middle = event.bounds.origin.y + event.bounds.size.height / 2.;
                    if !Self::past_middle(hovered < dragged, middle, event.event.position.y) {
                        return;
                    }
                    // The row adopts the group of whatever it
                    // is displacing, so one gesture reorders
                    // and regroups.
                    let group = rows[hovered].group.clone();
                    this.set_drag_target(
                        DragTarget::Agent {
                            project_index,
                            from,
                            to: Some(target.clone()),
                            group,
                        },
                        cx,
                    );
                }
            }))
            .on_drop(cx.listener({
                let target = agent.id.clone();
                move |this, drag: &AgentDrag, _, cx| {
                    if this.apply_drag_target(cx) {
                        return;
                    }
                    if drag.project != project_index {
                        return;
                    }
                    let group = this.state.projects.get(project_index).and_then(|project| {
                        let agent = project.agents.iter().find(|agent| agent.id == target)?;
                        project.group_of(agent).map(str::to_string)
                    });
                    this.move_agent(project_index, &drag.id, Some(&target), group, cx);
                }
            }))
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    if event.click_count() >= 2 {
                        this.start_inline_edit(dbl_id.clone(), window, cx);
                    } else {
                        this.select_agent(&id, window, cx);
                    }
                }),
            )
            .on_hover(cx.listener({
                let row = hovered_row.clone();
                move |this, hovered: &bool, _window, cx| {
                    this.set_hovered_row(row.clone(), *hovered, cx)
                }
            }))
            .child(indicator)
            // Name only: the branch used to be shown on a
            // second line, which doubled the row height for
            // information the agent name already implies.
            .child(Self::agent_label(agent.name.clone(), decoration))
            .when(is_hovered, |row| {
                row.child(Self::row_action(
                    ("edit-agent", project_index * 1000 + agent_index),
                    theme::fg_dim(),
                    theme::accent(),
                    Self::row_icon("icons/pencil.svg", theme::fg_dim()),
                    move |this, window, cx| {
                        this.open_agent_dialog(edit_id.clone(), window, cx);
                    },
                    cx,
                ))
                .child(Self::row_action(
                    ("remove-agent", project_index * 1000 + agent_index),
                    theme::fg_dim(),
                    theme::error(),
                    "×",
                    move |this, window, cx| {
                        let id = remove_id.clone();
                        this.confirm(
                            format!("Remove agent “{remove_name}”?"),
                            Some(
                                "Its terminals are closed and its worktree \
                                 removed. The branch is kept, and uncommitted \
                                 changes block the removal."
                                    .into(),
                            ),
                            "Remove",
                            move |this, _, cx| {
                                if let Err(error) = this.remove_agent(&id, cx) {
                                    this.show_error(error, cx);
                                }
                            },
                            window,
                            cx,
                        )
                    },
                    cx,
                ))
            })
            // Last, so it keeps the same slot whether or not
            // the row is hovered: the two above it appear to
            // its left rather than pushing it along. A session
            // that died shows it without a hover — that is the
            // one thing about a row worth acting on without
            // going looking, and the red dot is easy to miss.
            .when(exited || is_hovered, |row| {
                row.child(Self::row_action(
                    ("restart-agent-row", project_index * 1000 + agent_index),
                    theme::accent(),
                    theme::accent(),
                    Self::row_icon("icons/rotate.svg", theme::accent()),
                    move |this, window, cx| {
                        this.restart_agent(resume_id.clone(), window, cx);
                    },
                    cx,
                ))
            })
            .into_any_element()
    }

    /// A group header: fold triangle, label, a rule running out to the end
    /// of the row, and actions that appear on hover. The rule is the one from
    /// the sketch, earning its keep as an underline that carries on past the
    /// word rather than adding a second full-width division to a panel that
    /// already has one per project.
    pub(super) fn render_group_header(
        &self,
        project_index: usize,
        group_index: usize,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let target = EditTarget::Group {
            project: project_index,
            group: group_index,
        };
        let key = project_index * 1000 + group_index;

        // Renaming replaces the header, the way it replaces an agent row.
        if let Some(edit) = self
            .inline_edit
            .as_ref()
            .filter(|edit| edit.target == target)
        {
            return div()
                .ml_4()
                .my_0p5()
                .on_key_down(
                    cx.listener(|this, event: &gpui::KeyDownEvent, _window, cx| {
                        if event.keystroke.key == "escape" {
                            this.cancel_inline_edit(cx);
                            cx.stop_propagation();
                        }
                    }),
                )
                .child(ui::field(&edit.input))
                .into_any_element();
        }

        let Some(project) = self.state.projects.get(project_index) else {
            return div().into_any_element();
        };
        let Some(group) = project.groups.get(group_index) else {
            return div().into_any_element();
        };
        let expanded = group.expanded;
        let (id, name) = (group.id.clone(), group.name.clone());
        let project_path = project.path.clone();
        // At rest the header is just label and rule; the actions appear
        // under the pointer, and the rule gives up the width.
        let row = HoveredRow::Group {
            project: project_index,
            group: group_index,
        };
        let hovered = self.hovered_row.as_ref() == Some(&row);

        Self::sidebar_row(("group", key))
            .ml_4()
            .py_0p5()
            // Tagged alongside the project and agent rows, so a test can read
            // the order the sidebar actually draws them in.
            .debug_selector({
                let name = name.clone();
                move || format!("group:{name}")
            })
            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                this.set_hovered_row(row.clone(), *hovered, cx)
            }))
            .on_drag(
                GroupDrag {
                    project: project_index,
                    index: group_index,
                },
                |_, _, _, cx| cx.new(|_| DragGhost),
            )
            // A header hovered by *another header* is an ordering question —
            // above or below — and so needs the half-way test the agent rows
            // use. Hovered by an agent it is not: see the handler below.
            .on_drag_move(cx.listener(
                move |this, event: &gpui::DragMoveEvent<GroupDrag>, _, cx| {
                    if !Self::spans_row(event.bounds, event.event.position) {
                        return;
                    }
                    let drag = event.drag(cx);
                    if drag.project != project_index || drag.index == group_index {
                        return;
                    }
                    let groups = this
                        .state
                        .projects
                        .get(project_index)
                        .map(|project| project.groups.len())
                        .unwrap_or_default();
                    let pending = match &this.drag_target {
                        Some(DragTarget::Group { project, from, to })
                            if *project == project_index =>
                        {
                            Some((*from, *to))
                        }
                        _ => None,
                    };
                    let shown_before = Self::shown_before(groups, pending, group_index, drag.index);
                    let middle = event.bounds.origin.y + event.bounds.size.height / 2.;
                    if !Self::past_middle(shown_before, middle, event.event.position.y) {
                        return;
                    }
                    this.set_drag_target(
                        DragTarget::Group {
                            project: project_index,
                            from: drag.index,
                            to: group_index,
                        },
                        cx,
                    );
                },
            ))
            .on_drop(cx.listener(move |this, drag: &GroupDrag, _, cx| {
                if this.apply_drag_target(cx) {
                    return;
                }
                if drag.project == project_index {
                    this.move_group(project_index, drag.index, group_index, cx);
                }
            }))
            // A header is an unambiguous target — there is no "which half"
            // to resolve — so it claims the drag as soon as it is hovered.
            .on_drag_move(cx.listener({
                let id = id.clone();
                move |this, event: &gpui::DragMoveEvent<AgentDrag>, _, cx| {
                    if !Self::spans_row(event.bounds, event.event.position) {
                        return;
                    }
                    let drag = event.drag(cx);
                    if drag.project != project_index {
                        return;
                    }
                    this.set_drag_target(
                        DragTarget::Agent {
                            project_index,
                            from: drag.id.clone(),
                            to: None,
                            group: Some(id.clone()),
                        },
                        cx,
                    );
                }
            }))
            .on_drop(cx.listener({
                let id = id.clone();
                move |this, drag: &AgentDrag, _, cx| {
                    if this.apply_drag_target(cx) {
                        return;
                    }
                    if drag.project == project_index {
                        this.move_agent(project_index, &drag.id, None, Some(id.clone()), cx);
                    }
                }
            }))
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    if event.click_count() >= 2 {
                        this.start_group_edit(project_index, group_index, window, cx);
                    } else {
                        this.toggle_group(project_index, group_index, cx);
                    }
                }),
            )
            .child(
                div()
                    .w_4()
                    .flex_none()
                    .flex()
                    .items_center()
                    .child(crate::ui::fold_chevron(expanded)),
            )
            .child(Self::group_label(&name, cx))
            .child(Self::group_rule(cx))
            // Only under the pointer, and taking width only then, so at rest
            // the rule runs the full width of the header instead of stopping
            // short at space held for something invisible.
            .when(hovered, |row| {
                row.child(
                    Self::row_action(
                        ("new-group-agent", key),
                        theme::accent(),
                        theme::accent(),
                        "+",
                        {
                            let id = id.clone();
                            move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
                                this.open_draft(project_path.clone(), Some(id.clone()), window, cx);
                            }
                        },
                        cx,
                    )
                    // A header's actions sit on the smaller type its label
                    // uses, so they don't outweigh the group they name.
                    .text_xs(),
                )
                .child(
                    Self::row_action(
                        ("remove-group", key),
                        theme::fg_dim(),
                        theme::error(),
                        "×",
                        move |this, _window, cx| this.remove_group(project_index, group_index, cx),
                        cx,
                    )
                    .text_xs(),
                )
            })
            .into_any_element()
    }

    /// Creating a group is a row in the list rather than another button on
    /// the project header — the same call "New project" makes at the bottom
    /// of the panel. It lines up with the headers it creates, with a `+`
    /// where their fold triangle goes.
    pub(super) fn render_new_group_row(
        &self,
        project_index: usize,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        Self::sidebar_row(("new-group", project_index))
            .ml_4()
            .py_0p5()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.add_group(project_index, window, cx);
            }))
            .child(
                div()
                    .w_4()
                    .flex_none()
                    .text_color(theme::accent())
                    .text_xs()
                    .child("+"),
            )
            .child(
                div()
                    .text_color(theme::fg_dim())
                    .text_size(theme::label_font_size(cx))
                    .whitespace_nowrap()
                    .child("NEW GROUP"),
            )
            .into_any_element()
    }
}

/// What the sidebar filter leaves of one project: nothing, the whole thing,
/// or some of its agents.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Filtered {
    /// The project itself matches, so all of it is shown — the agents under
    /// a matching project are part of what was asked for, not candidates to
    /// be filtered again.
    Project,
    /// The project does not match but these agents do, by index. Shown under
    /// their project, because an agent with no project over it is an agent
    /// you cannot tell apart from one in another repository.
    Agents(Vec<usize>),
    /// Neither, so the project is not drawn at all.
    Nothing,
}

/// Apply `needle` to one project. Case-insensitive substring, not a pattern
/// language: the thing being searched is a list of names someone typed, and
/// `.` or `*` in one of those means itself.
///
/// `needle` is taken as typed and folded here. Expecting it folded already
/// made this quietly wrong for anyone who passed what was in the box.
/// Which rows a list of the projects and agents shows; see
/// [`Workspace::list_rows`].
pub(super) struct ListView<'a> {
    pub(super) needle: String,
    /// Whether a project is unfolded, and a group in one: the saved folds
    /// in the sidebar, a picker's own elsewhere.
    pub(super) project_open: &'a dyn Fn(&ProjectRecord) -> bool,
    pub(super) group_open: &'a dyn Fn(&ProjectRecord, &AgentGroup) -> bool,
    /// The sidebar's own: drafts, a drag's preview, and the rows that add a
    /// group or a project.
    pub(super) editing: bool,
}

pub(super) fn filter_project(project: &ProjectRecord, needle: &str) -> Filtered {
    let needle = needle.to_lowercase();
    if needle.is_empty() || project.name.to_lowercase().contains(&needle) {
        return Filtered::Project;
    }
    let agents: Vec<usize> = project
        .agents
        .iter()
        .enumerate()
        .filter(|(_, agent)| agent.name.to_lowercase().contains(&needle))
        .map(|(index, _)| index)
        .collect();
    if agents.is_empty() {
        Filtered::Nothing
    } else {
        Filtered::Agents(agents)
    }
}
