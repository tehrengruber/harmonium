//! An agent's view split into panes side by side, each with its own row of
//! tabs and the tab it shows, so that two of its terminals, or a terminal
//! and its review, can be looked at together.
//!
//! The agent record keeps which pane each tab is in, and its `tab_order`
//! stays the order of its tabs; [`layout`] holds the rules. Which tab a pane
//! shows is the one of its tabs most recently shown (see
//! `Workspace::recent_tabs`), so nothing needs to follow a pane by position
//! as panes come and go.
//!
//! A pane is made by moving a tab out of one: "Split right" or "Split left"
//! on its tab, or by dropping it on the edge of a pane. A pane emptied of
//! its tabs goes away, except while a tab is being dragged, so that it can
//! be brought back.
//!
//! Panes are put in order by dragging the grip at the head of a pane's tab
//! row — the same [`ReorderList`](crate::reorder::ReorderList) the settings'
//! lists of presets and environments use, laid out along a row instead of
//! down a column. The pane held follows the pointer and the column it left
//! framed as lifted, out of the row; a step into the column beside it takes
//! that column's place, the others closing up behind it, and the place the
//! pane left stays as a gap. Letting go on the row keeps the order shown;
//! letting go anywhere else, or escape, puts the row back. A pane takes its
//! width with it; the tabs stay in their rows and the keyboard with its pane.
//!
//! While a pane is held the row's order belongs to that list and not to the
//! agent record, which nothing changes mid-drag: [`Workspace::settle_pane_list`]
//! runs as the view draws, and once a drag has ended on the row it writes what
//! the list showed into the record.
//!
//! A dragged tab is followed by three kinds of handlers, each on what it is
//! about: a tab in a row (passing it), the row itself (entering it where no
//! tab is, or leaving it), a pane's content (its edges and middle). The
//! content is below the band where a row snaps, so those two never both
//! claim the pointer. gpui runs the handlers in the order things are
//! painted, so the row's comes after its tabs', which is what lets it see
//! whether a tab has placed the drag already.
//!
//! Panes are divided by lines with a width of their own, [`DIVIDER`], so
//! that the panes beside them are flush with them and never drawn over.
//! Dragged, they resize the panes; they can be taken a little to either
//! side of the line, which only reaches over the panes to be pointed at.

mod layout;

use gpui::{point, relative, size, DragMoveEvent};
use gpui_component::tab::{Tab, TabVariant};
use gpui_component::{Selectable as _, Sizable as _};

use super::*;
use layout::hover_index;
pub(super) use layout::{Panes, Place};

/// How far above and below a tab row a dragged tab still snaps into it.
const SNAP: f32 = 16.;

/// How wide the divider between two panes is: its line.
pub(super) const DIVIDER: f32 = 1.;

/// How far to either side of a divider's line it can be taken.
const GRAB: f32 = 2.;

/// How narrow dragging a divider can make a pane.
const MIN_PANE: f32 = 160.;

/// What dragging the divider after pane `divider` of `agent`'s carries.
#[derive(Clone)]
pub(super) struct PaneResize {
    agent: AgentId,
    divider: usize,
}

/// Where in a pane's content a dragged tab is.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Zone {
    /// An edge, the right one if `true`: a new pane opens there.
    Edge(bool),
    /// The middle: it goes into the pane.
    Middle,
}

/// `bounds`, taller by [`SNAP`] above and below.
fn snapping(bounds: Bounds<Pixels>) -> Bounds<Pixels> {
    Bounds::new(
        point(bounds.origin.x, bounds.origin.y - px(SNAP)),
        size(bounds.size.width, bounds.size.height + px(2. * SNAP)),
    )
}

/// What gpui draws under the pointer while a tab is dragged: the tab, as
/// large as it was in its row, once it has left every row. While it is in
/// one, the row draws it.
pub(super) struct TabGhost {
    workspace: WeakEntity<Workspace>,
    tab: String,
    label: TabLabel,
}

impl Render for TabGhost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(workspace) = self.workspace.upgrade() else {
            return div();
        };
        let workspace = workspace.read(cx);
        // In a row, the row draws it.
        let lifted = matches!(
            &workspace.drag_target,
            Some(DragTarget::Tab { tab, place, .. })
                if *tab == self.tab && !matches!(place, Some(Place::Bar { .. }))
        );
        let Some(size) = workspace.dragged_tab_size.filter(|_| lifted) else {
            return div();
        };
        // Exactly the tab's box, which the tab fills as in its row: a border
        // around it would push the tab, and its underline, out of the box.
        div()
            .w(size.width)
            .h(size.height)
            .flex()
            .bg(theme::surface())
            .shadow_md()
            .debug_selector(|| "tab-ghost".into())
            .child(
                self.label
                    .tab()
                    .with_variant(TabVariant::Underline)
                    .small()
                    .selected(true)
                    .size_full(),
            )
    }
}

/// Where in a pane's content, `bounds`, a tab dragged to `position` is: in
/// its left or right quarter, or between them. Nowhere above the band where
/// it snaps into the row above.
fn zone(bounds: Bounds<Pixels>, position: Point<Pixels>) -> Option<Zone> {
    let below_row = position.y >= bounds.top() + px(SNAP);
    if !bounds.contains(&position) || !below_row {
        return None;
    }
    let edge = bounds.size.width / 4.;
    Some(if position.x < bounds.left() + edge {
        Zone::Edge(false)
    } else if position.x >= bounds.right() - edge {
        Zone::Edge(true)
    } else {
        Zone::Middle
    })
}

/// One of an agent's panes, as it is to be drawn.
pub(super) struct PaneView {
    /// Its place in the row: a place in the reorder list, which while a pane
    /// is held is not its place in the agent record.
    pub index: usize,
    /// Its tabs as drawn, a tab dragged over its row among them.
    pub tabs: Vec<String>,
    /// Its tabs when nothing is dragged.
    pub base: Vec<String>,
    /// The tab it shows.
    pub showing: Option<String>,
    /// Beside other panes, whether the keyboard is in it; `None` alone.
    pub marked: Option<bool>,
    /// How much of the width it takes, relative to the others.
    pub share: f32,
}

impl Workspace {
    /// `agent`'s panes, as they are while no tab is dragged.
    pub(super) fn panes(&self, agent: &AgentRecord, cx: &App) -> Panes {
        let opened: Vec<String> = (self.opened_tabs.get(&agent.id).into_iter().flatten())
            .map(|opened| opened.id.clone())
            .collect();
        Panes::new(&agent.panes, &agent.id, &self.tab_order(agent, cx), &opened)
    }

    /// `agent`'s panes as they are to be drawn now.
    pub(super) fn pane_views(&self, agent: &AgentRecord, cx: &App) -> Vec<PaneView> {
        let panes = self.panes(agent, cx);
        let order = self.drawn_panes(&panes);
        let base: Vec<Vec<String>> = (order.iter())
            .map(|&pane| panes.tabs()[pane].clone())
            .collect();
        let shares: Vec<f32> = (order.iter()).map(|&pane| panes.shares()[pane]).collect();
        let shown = match &self.drag_target {
            Some(DragTarget::Tab {
                agent: dragged,
                tab,
                place,
            }) if *dragged == agent.id => panes.preview(tab, *place),
            _ => base.clone(),
        };
        let split = panes.len() > 1;
        let focused = self.active_tab(&agent.id, cx);
        (shown.into_iter().zip(&base).zip(&shares).enumerate())
            .map(|(index, ((tabs, base), share))| {
                let showing = self.pane_tab(&agent.id, base);
                PaneView {
                    index,
                    marked: split.then(|| showing.as_ref() == Some(&focused)),
                    tabs,
                    base: base.clone(),
                    showing,
                    share: *share,
                }
            })
            .collect()
    }

    /// Which pane of the layout is drawn at each place in the row: the order
    /// the reorder list holds, which [`Self::settle_pane_list`] keeps in step
    /// with the record — so it differs from the layout's only while a pane is
    /// held. Clamped rather than trusted, since a pane can have gone with the
    /// tab that was alone in it.
    fn drawn_panes(&self, panes: &Panes) -> Vec<usize> {
        let last = panes.len() - 1;
        (0..panes.len())
            .map(|at| {
                self.pane_list
                    .order
                    .get(at)
                    .copied()
                    .unwrap_or(at)
                    .min(last)
            })
            .collect()
    }

    /// Take up what a pane drag left, and keep the row's list in step with the
    /// layout. While a pane is held the list's order is what the row shows and
    /// nothing moves; a drag ended on the row leaves the order it showed, and
    /// one ended elsewhere the list has put back. Run as the view draws: a
    /// drag ends between two frames, and the record is the one thing to keep.
    pub(super) fn settle_pane_list(&mut self, cx: &mut Context<Self>) {
        self.pane_list.settle(cx);
        if self.pane_list.held() {
            return;
        }
        let Some(agent) = self.selected.clone() else {
            self.pane_list.order.clear();
            return;
        };
        let Some(record) = self.state.agent(&agent) else {
            return;
        };
        let panes = self.panes(record, cx);
        let order = (0..panes.len()).collect::<Vec<_>>();
        if self.pane_list.order == order {
            return;
        }
        let tabs = self.tab_order(record, cx);
        let Some(placed) = panes.ordered(&self.pane_list.order) else {
            self.pane_list.order = order;
            return;
        };
        let Some(record) = self.state.agent_mut(&agent) else {
            return;
        };
        record.tab_order = placed.tab_order(&tabs, &record.tab_order);
        record.panes = placed.saved();
        self.pane_list.order = order;
        self.persist(cx);
        cx.notify();
    }

    /// The tab `agent` has the keyboard in: of the tabs it has now, the one
    /// last shown, or its session.
    pub(super) fn active_tab(&self, agent: &str, cx: &App) -> String {
        let Some(record) = self.state.agent(agent) else {
            return agent.to_string();
        };
        let panes = self.panes(record, cx);
        (self.recent_tabs.get(agent).into_iter().flatten())
            .rev()
            .find(|tab| panes.pane_of(tab).is_some())
            .cloned()
            .unwrap_or_else(|| agent.to_string())
    }

    /// Whether any of `agent`'s tabs has been shown in this session.
    pub(super) fn has_shown_tab(&self, agent: &str) -> bool {
        self.recent_tabs.contains_key(agent)
    }

    /// The tab a pane of `agent`'s with the tabs `tabs` shows.
    pub(super) fn pane_tab(&self, agent: &str, tabs: &[String]) -> Option<String> {
        (self.recent_tabs.get(agent).into_iter().flatten())
            .rev()
            .find(|tab| tabs.contains(tab))
            .or(tabs.first())
            .cloned()
    }

    /// Make `tab` the one `agent` shows in its pane, and has the keyboard in.
    pub(super) fn set_active_tab(&mut self, agent: &AgentId, tab: String) {
        let recent = self.recent_tabs.entry(agent.clone()).or_default();
        recent.retain(|id| *id != tab);
        recent.push(tab);
    }

    /// Ready every tab the selected agent's panes show: open the view of an
    /// extension's tab the first time, and count what is on screen as seen.
    /// Run on every draw, as a pane can come to show a tab without being
    /// asked to — a tab dropped beside it, a pane closed, a restart.
    pub(super) fn ready_shown_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(record) = self.selected.as_ref().and_then(|id| self.state.agent(id)) else {
            return;
        };
        let agent = record.id.clone();
        let shown: Vec<String> = (self.panes(record, cx).tabs().iter())
            .filter_map(|tabs| self.pane_tab(&agent, tabs))
            .collect();
        for tab in shown {
            if let Some(kind) = tab.strip_prefix(EXTENSION_TAB_PREFIX) {
                self.open_extension_view(&agent, kind, window, cx);
            }
            self.mark_tab_seen(&agent, &tab);
        }
    }

    /// Put tab `tab` of `agent`'s in the pane tab `beside` is in.
    pub(super) fn join_pane(&mut self, agent: &AgentId, tab: &str, beside: &str) {
        let Some(record) = self.state.agent_mut(agent) else {
            return;
        };
        if let Some(pane) =
            (record.panes.iter_mut()).find(|pane| pane.tabs.iter().any(|id| id == beside))
        {
            pane.tabs.push(tab.to_string());
        }
    }

    /// Forget tab `tab` of `agent`'s, which is going away. If the keyboard
    /// was in it, it stays in the pane, in the tab shown there next.
    pub(super) fn forget_tab(&mut self, agent: &AgentId, tab: &str, cx: &App) {
        let pane: Vec<String> = (self.state.agent(agent))
            .map(|record| self.panes(record, cx))
            .and_then(|panes| {
                let pane = panes.pane_of(tab)?;
                Some(panes.tabs()[pane].clone())
            })
            .unwrap_or_default();
        let was_active = self.active_tab(agent, cx) == tab;
        if let Some(recent) = self.recent_tabs.get_mut(agent) {
            recent.retain(|id| id != tab);
        }
        if let Some(record) = self.state.agent_mut(agent) {
            for pane in &mut record.panes {
                pane.tabs.retain(|id| id != tab);
            }
            record.panes.retain(|pane| !pane.tabs.is_empty());
            if record.panes.len() == 1 {
                record.panes.clear();
            }
        }
        let rest: Vec<String> = pane.into_iter().filter(|id| id != tab).collect();
        if was_active {
            if let Some(next) = self.pane_tab(agent, &rest) {
                self.set_active_tab(agent, next);
            }
        }
    }

    /// Put tab `tab` of `agent`'s at `place`, and show it there with the
    /// keyboard. Nothing happens for a tab that has gone meanwhile.
    pub(super) fn move_tab(
        &mut self,
        agent: &AgentId,
        tab: &str,
        place: Place,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.drag_target = None;
        self.dragged_tab_size = None;
        cx.notify();
        let Some(record) = self.state.agent(agent) else {
            return;
        };
        let ordered = self.tab_order(record, cx);
        let Some(panes) = self.panes(record, cx).moved(tab, place) else {
            return;
        };
        let Some(record) = self.state.agent_mut(agent) else {
            return;
        };
        record.tab_order = panes.tab_order(&ordered, &record.tab_order);
        record.panes = panes.saved();
        self.persist(cx);
        self.show_tab(agent.clone(), tab.to_string(), window, cx);
    }

    /// Move tab `tab` of `agent`'s out of its pane into a new one beside it.
    /// A tab alone in its pane stays, and a new shell opens beside it.
    pub(super) fn split_tab(
        &mut self,
        agent: &AgentId,
        tab: &str,
        right: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(panes) = self.state.agent(agent).map(|record| self.panes(record, cx)) else {
            return;
        };
        let Some(pane) = panes.pane_of(tab) else {
            return;
        };
        let mut tab = tab.to_string();
        if panes.tabs()[pane].len() == 1 {
            self.add_next_shell_tab(agent.clone(), Some(tab), window, cx);
            tab = self.active_tab(agent, cx);
        }
        self.move_tab(agent, &tab, Place::Split { pane, right }, window, cx);
    }

    /// Give up on what is being dragged — a tab, or a whole pane: it stays
    /// where it was. The two cannot be in flight together, so one key settles
    /// whichever the pointer is holding.
    pub(super) fn cancel_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(DragTarget::Tab { .. }) = &self.drag_target {
            self.drag_target = None;
            self.dragged_tab_size = None;
        } else if self.pane_list.held() {
            self.pane_list.cancel();
        } else {
            return false;
        }
        cx.stop_active_drag(window);
        cx.notify();
        true
    }

    /// Drag the divider after pane `divider` of `agent`'s to `pointer`, in
    /// a row of panes `row` wide.
    fn resize_panes(
        &mut self,
        agent: &AgentId,
        divider: usize,
        pointer: f32,
        row: f32,
        cx: &mut Context<Self>,
    ) {
        let Some(record) = self.state.agent(agent) else {
            return;
        };
        let panes = self
            .panes(record, cx)
            .resized(divider, pointer, row, DIVIDER, MIN_PANE);
        if let Some(record) = self.state.agent_mut(agent) {
            record.panes = panes.saved();
        }
        self.resizing_panes = Some(divider);
        cx.notify();
    }

    /// A divider was let go: keep the widths it left.
    pub(super) fn finish_resize(&mut self, cx: &mut Context<Self>) {
        if self.resizing_panes.take().is_some() {
            self.persist(cx);
            cx.notify();
        }
    }

    /// The panes `slots` of `agent`'s side by side, each already sized to its
    /// share by the reorder list, with a divider between each two that
    /// resizes them.
    pub(super) fn pane_row(
        &self,
        agent: &AgentId,
        slots: Vec<AnyElement>,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let count = slots.len();
        let mut row = div().id("pane-row").size_full().flex().flex_row();
        for (index, slot) in slots.into_iter().enumerate() {
            row = row.child(slot);
            if index + 1 < count {
                row = row.child(self.divider(agent, index));
            }
        }
        let agent = agent.clone();
        row.on_drag_move(
            cx.listener(move |this, event: &DragMoveEvent<PaneResize>, _, cx| {
                let resize = event.drag(cx).clone();
                if resize.agent != agent {
                    return;
                }
                let pointer = f32::from(event.event.position.x - event.bounds.left());
                let row = f32::from(event.bounds.size.width);
                this.resize_panes(&agent, resize.divider, pointer, row, cx);
            }),
        )
    }

    /// The divider after pane `index`: a line, which takes the accent while
    /// it is pointed at or dragged.
    fn divider(&self, agent: &AgentId, index: usize) -> Div {
        let dragged = self.resizing_panes == Some(index);
        let grab = div()
            .id(("pane-divider", index))
            .group("pane-divider")
            .absolute()
            .top_0()
            .bottom_0()
            .left(px(-GRAB))
            .w(px(DIVIDER + 2. * GRAB))
            .flex()
            .justify_center()
            .cursor_col_resize()
            .debug_selector(move || format!("pane-divider:{index}"))
            .on_drag(
                PaneResize {
                    agent: agent.clone(),
                    divider: index,
                },
                |_, _, _, cx| cx.new(|_| DragGhost),
            )
            .child(
                div()
                    .w(px(DIVIDER))
                    .h_full()
                    .bg(if dragged {
                        theme::accent()
                    } else {
                        theme::border()
                    })
                    .group_hover("pane-divider", |line| line.bg(theme::accent())),
            );
        div()
            .relative()
            .flex_none()
            .w(px(DIVIDER))
            .h_full()
            .child(grab)
    }

    /// Where a drag of tab `drag` stands, if it is one of `agent`'s: `None`
    /// before it has gone anywhere, otherwise where it would land, `None`
    /// for nowhere.
    fn tab_drag_place(&self, agent: &AgentId, drag: &TabDrag) -> Option<Option<Place>> {
        match &self.drag_target {
            Some(DragTarget::Tab {
                agent: dragged,
                tab,
                place,
            }) if dragged == agent && *tab == drag.id => Some(*place),
            _ => None,
        }
    }

    fn set_tab_place(&mut self, drag: &TabDrag, place: Option<Place>, cx: &mut Context<Self>) {
        let target = DragTarget::Tab {
            agent: drag.agent.clone(),
            tab: drag.id.clone(),
            place,
        };
        self.set_drag_target(target, cx);
    }

    /// The row of pane `pane`, with the tabs `tabs` when nothing is dragged:
    /// a tab dragged over it, or near enough above or below, snaps into it,
    /// and leaves it once the pointer does. Over a tab, the tab places it
    /// (see [`Self::draggable_tab`]); anywhere else in the row, it goes at
    /// the end, or where it was if it was picked up here.
    pub(super) fn snapping_row(
        row: impl IntoElement,
        agent: &AgentId,
        pane: usize,
        tabs: Vec<String>,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let agent = agent.clone();
        // Over the row and after it, so that it hears of a move after the
        // row's tabs have.
        let follow = div().absolute().inset_0().on_drag_move(cx.listener(
            move |this, event: &DragMoveEvent<TabDrag>, _, cx| {
                let drag = event.drag(cx).clone();
                if drag.agent != agent {
                    return;
                }
                let near = snapping(event.bounds).contains(&event.event.position);
                let place = this.tab_drag_place(&agent, &drag);
                let here = matches!(place, Some(Some(Place::Bar { pane: at, .. })) if at == pane);
                let started_here = place.is_none() && tabs.contains(&drag.id);
                if near && !here {
                    let index = (place.is_none())
                        .then(|| tabs.iter().position(|id| *id == drag.id))
                        .flatten()
                        .unwrap_or(usize::MAX);
                    this.set_tab_place(&drag, Some(Place::Bar { pane, index }), cx);
                } else if !near && (here || started_here) {
                    this.set_tab_place(&drag, None, cx);
                }
            },
        ));
        div()
            .id(("pane-tabs", pane))
            .relative()
            .child(row)
            .child(follow)
    }

    /// `tab`, tab `tab_id` of `agent_id`'s in pane `pane`, made draggable:
    /// along its row, into another pane's, or onto a pane's edge.
    pub(super) fn draggable_tab(
        tab: Tab,
        label: TabLabel,
        agent_id: &AgentId,
        tab_id: &str,
        pane: usize,
        cx: &Context<Self>,
    ) -> Tab {
        let (agent, hovered) = (agent_id.clone(), tab_id.to_string());
        let workspace = cx.entity().downgrade();
        let ghost_tab = tab_id.to_string();
        tab.on_drag(
            TabDrag {
                agent: agent_id.clone(),
                id: tab_id.to_string(),
            },
            move |_, _, _, cx| {
                cx.new(|_| TabGhost {
                    workspace: workspace.clone(),
                    tab: ghost_tab.clone(),
                    label: label.clone(),
                })
            },
        )
        .on_drag_move(
            cx.listener(move |this, event: &DragMoveEvent<TabDrag>, _, cx| {
                let drag = event.drag(cx).clone();
                if drag.agent != agent {
                    return;
                }
                if drag.id == hovered {
                    // Drawn in a row: the size it is carried at out of it.
                    this.dragged_tab_size = Some(event.bounds.size);
                    return;
                }
                if !snapping(event.bounds).contains(&event.event.position) {
                    return;
                }
                // As the row draws it now if the drag is in it already, and
                // without the tab if it is only coming in.
                let in_row = match this.tab_drag_place(&agent, &drag) {
                    Some(Some(place @ Place::Bar { pane: at, .. })) if at == pane => Some(place),
                    _ => None,
                };
                let Some(shown) = (this.state.agent(&agent))
                    .map(|record| this.panes(record, cx).preview(&drag.id, in_row))
                    .and_then(|mut panes| (pane < panes.len()).then(|| panes.swap_remove(pane)))
                else {
                    return;
                };
                let middle = event.bounds.origin.x + event.bounds.size.width / 2.;
                let left_half = event.event.position.x < middle;
                if let Some(index) = hover_index(&shown, &drag.id, &hovered, left_half) {
                    this.set_tab_place(&drag, Some(Place::Bar { pane, index }), cx);
                }
            }),
        )
    }

    /// What pane `pane` shows, `content`: a tab dropped on its left or right
    /// quarter goes into a new pane on that side, and one dropped between
    /// them into this pane, if it is from another. Where it would go is
    /// covered while it is held there.
    pub(super) fn drop_target(
        &self,
        content: AnyElement,
        agent: &AgentId,
        pane: usize,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let coming = match &self.drag_target {
            Some(DragTarget::Tab {
                agent: dragged,
                place: Some(place),
                ..
            }) if dragged == agent => match *place {
                Place::Split { pane: at, right } if at == pane => Some(Some(right)),
                Place::Pane { pane: at } if at == pane => Some(None),
                _ => None,
            },
            _ => None,
        };
        let agent = agent.clone();
        div()
            .id(("pane-content", pane))
            .debug_selector(move || format!("pane-content-{pane}"))
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .child(content)
            .on_drag_move(cx.listener(move |this, event: &DragMoveEvent<TabDrag>, _, cx| {
                let drag = event.drag(cx).clone();
                if drag.agent != agent {
                    return;
                }
                let from = (this.state.agent(&agent))
                    .and_then(|record| this.panes(record, cx).pane_of(&drag.id));
                let place = match zone(event.bounds, event.event.position) {
                    Some(Zone::Edge(right)) => Some(Place::Split { pane, right }),
                    Some(Zone::Middle) if from != Some(pane) => Some(Place::Pane { pane }),
                    _ => None,
                };
                let claimed = matches!(
                    this.tab_drag_place(&agent, &drag),
                    Some(Some(Place::Split { pane: at, .. } | Place::Pane { pane: at })) if at == pane
                );
                match place {
                    Some(place) => this.set_tab_place(&drag, Some(place), cx),
                    // Gone from what this pane had claimed: nowhere, until
                    // something else claims it.
                    None if claimed => this.set_tab_place(&drag, None, cx),
                    None => {}
                }
            }))
            .when_some(coming, |content, side| {
                let selector = match side {
                    Some(true) => "split-right",
                    Some(false) => "split-left",
                    None => "into-pane",
                };
                content.child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .map(|cover| match side {
                            Some(true) => cover.right_0().w(relative(0.5)),
                            Some(false) => cover.left_0().w(relative(0.5)),
                            None => cover.left_0().right_0(),
                        })
                        // Mostly covering what is under it, so that it reads
                        // as where the tab goes, tinted to say it is coming.
                        .bg(theme::surface().opacity(0.85))
                        .border_2()
                        .border_color(theme::accent())
                        .debug_selector(move || selector.into())
                        .child(div().size_full().bg(theme::accent().opacity(0.2))),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_edge_of_a_pane_is_its_outer_quarters_below_the_row() {
        let pane = Bounds::new(point(px(100.), px(40.)), size(px(400.), px(300.)));
        let at = |x: f32, y: f32| zone(pane, point(px(x), px(y)));
        assert_eq!(at(110., 200.), Some(Zone::Edge(false)));
        assert_eq!(at(490., 200.), Some(Zone::Edge(true)));
        assert_eq!(at(300., 200.), Some(Zone::Middle));
        assert_eq!(at(490., 40. + SNAP - 1.), None, "where the row above snaps");
        assert_eq!(at(510., 200.), None, "outside");
    }
}
