//! A list put in order by dragging its items by a grip.
//!
//! An item picked up leaves the list: the list keeps a gap its size, and the
//! item itself — drawn by the same code as when it lies in the list, fields
//! and all — follows the pointer over everything else. Moving it past the
//! middle of another item swaps the two; letting go on the list keeps the
//! order as shown, and letting go anywhere else puts it back.
//!
//! Only the grip starts a drag, not the whole item: items here are mostly
//! fields, where pressing and moving selects text.
//!
//! [`ReorderList::render`] lays the items down a column, which is what the
//! settings' lists of presets and environments are. A list that runs another
//! way — the row of an agent's panes, side by side and each as wide as its
//! share — takes the parts [`render`] is made of itself: [`slot`],
//! [`floating`] and [`handling`], with [`ReorderList::along`] saying which way
//! the axis is. The ordering, the gap and the lifted item are then the same
//! code, which is the point: one drag, however the items are arranged.
//!
//! Held near an edge of the area the list scrolls in, the item scrolls it,
//! faster the closer it is: an item taller than what is left of the area
//! could otherwise never be moved past its neighbour. That needs a scroll
//! area, so only a list running down gives one: [`ReorderList::scrolling_in`].
//!
//! [`render`]: ReorderList::render
//! [`slot`]: ReorderList::slot
//! [`floating`]: ReorderList::floating
//! [`handling`]: ReorderList::handling

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::Hash;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    div, point, px, AnyElement, App, AppContext as _, Bounds, Context, Div, DragMoveEvent,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Point, Render, ScrollHandle,
    Size, Stateful, StatefulInteractiveElement as _, Styled, Task, Window,
};

use crate::theme;

/// Which way a list's items run: the axis an item is moved along, and the one
/// a gap and a lifted item keep the size of.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Axis {
    Vertical,
    Horizontal,
}

impl Axis {
    /// Where `point` is along this axis.
    fn at(self, point: Point<Pixels>) -> Pixels {
        match self {
            Self::Vertical => point.y,
            Self::Horizontal => point.x,
        }
    }

    /// Where an item starts along it.
    fn start(self, bounds: Bounds<Pixels>) -> Pixels {
        match self {
            Self::Vertical => bounds.origin.y,
            Self::Horizontal => bounds.origin.x,
        }
    }

    /// How far an item reaches along it.
    fn length(self, bounds: Bounds<Pixels>) -> Pixels {
        match self {
            Self::Vertical => bounds.size.height,
            Self::Horizontal => bounds.size.width,
        }
    }

    /// The gap an item left, as big as it was. Across the axis the layout
    /// sizes the gap itself — a column is as wide as the list — except in a
    /// row, where a gap with nothing in it would close up, so it holds its
    /// width and stops growing.
    fn gap<D: Styled>(self, slot: D, size: Size<Pixels>) -> D {
        match self {
            Self::Vertical => slot.h(size.height),
            Self::Horizontal => slot.flex_none().w(size.width),
        }
    }

    /// The lifted item at the pointer, as big as it was: the cross size comes
    /// from the list, so only a row has to hold its height too.
    fn lifted<D: Styled>(self, held: D, size: Size<Pixels>) -> D {
        match self {
            Self::Vertical => held.w(size.width),
            Self::Horizontal => held.w(size.width).h(size.height),
        }
    }
}

/// What a list item is dragged by: the same handle every reorderable list in
/// the app shows.
pub(crate) const GRIP: &str = "⠿";

/// How far inside a column of the row of panes a held pane must come to take
/// its place, instead of half across it: the hysteresis a middle gives, at a
/// distance a hand can cross. See `ReorderList::drag_over`.
const CLAIM: f32 = 40.;
/// How near an edge of the scrolling area a held item starts scrolling it.
const SCROLL_ZONE: f32 = 48.;
/// How far one step scrolls with the pointer at the edge or past it.
const SCROLL_STEP: f32 = 16.;
const SCROLL_TICK: Duration = Duration::from_millis(16);
/// How far inside the list scrolling keeps the pointer.
const SCROLL_MARGIN: f32 = 8.;

/// Where a view keeps one of its lists, for the handlers the list installs.
pub type Access<V, K> = fn(&mut V) -> &mut ReorderList<K>;

pub struct ReorderList<K> {
    /// The items, in the order shown — the one thing the view reads back.
    pub order: Vec<K>,
    /// Tells the lists of one view apart: gpui hands a drag to every
    /// listener of its payload's type.
    id: &'static str,
    /// Which way the items run, for the gap and the lifted item to keep the
    /// size that matters. `render` lays them out down a column.
    axis: Axis,
    lifted: Option<Lifted<K>>,
    /// Where each item was last drawn, for the size of its gap and where
    /// it is held from when picked up.
    bounds: Rc<RefCell<HashMap<K, Bounds<Pixels>>>>,
    /// Where the whole list was last drawn, and the area's scroll offset
    /// then: scrolling stops short of its ends, so it stays under the
    /// pointer to be let go on.
    list_bounds: Rc<Cell<(Bounds<Pixels>, Pixels)>>,
    /// The area the list scrolls in, scrolled by an item held at its edge.
    scroll: Option<ScrollHandle>,
    /// Scrolls while an item is held, and ends with the drag.
    autoscroll: Option<Task<()>>,
}

struct Lifted<K> {
    key: K,
    /// The order before the drag, put back if it ends off the list.
    before: Vec<K>,
    size: Size<Pixels>,
    /// From the pointer to the item's corner, as when it was picked up.
    shift: Point<Pixels>,
    pointer: Point<Pixels>,
}

/// What a drag of an item carries.
#[derive(Clone)]
pub struct ReorderDrag {
    list: &'static str,
}

/// What gpui draws under the pointer: nothing, as the list draws the item
/// itself there.
struct NoDragView;

impl Render for NoDragView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

impl<K: Copy + Eq + Hash + 'static> ReorderList<K> {
    pub fn new(id: &'static str, order: Vec<K>) -> Self {
        Self {
            order,
            id,
            axis: Axis::Vertical,
            lifted: None,
            bounds: Default::default(),
            list_bounds: Default::default(),
            scroll: None,
            autoscroll: None,
        }
    }

    /// Run the items along `axis` rather than down a column: for the slots,
    /// the gap and the lifted item to be sized the right way. See [`Self::slot`].
    pub fn along(mut self, axis: Axis) -> Self {
        self.axis = axis;
        self
    }

    /// Whether an item is held: while one is, the list's own `order` is what
    /// the items are drawn in, whatever the view keeps them in.
    pub fn held(&self) -> bool {
        self.lifted.is_some()
    }

    /// Give up on the held item: the order goes back to what it was and the
    /// list is idle again. A drag that ends off the list settles itself; this
    /// is the way a view cancels one on purpose — the caller stops the drag,
    /// so the drop never reaches the list.
    pub fn cancel(&mut self) {
        if let Some(lifted) = self.lifted.take() {
            self.order = lifted.before;
            self.autoscroll = None;
        }
    }

    /// Scroll `scroll` when an item is held at its edge.
    pub fn scrolling_in(mut self, scroll: ScrollHandle) -> Self {
        self.scroll = Some(scroll);
        self
    }

    /// Move the item at `from` to `to`, the others closing up behind it.
    pub fn move_item(&mut self, from: usize, to: usize) {
        if from < self.order.len() && to < self.order.len() && from != to {
            let item = self.order.remove(from);
            self.order.insert(to, item);
        }
    }

    /// Put the order back if a drag ended without landing on the list —
    /// nothing hears of that, so the view calls this as it renders.
    pub fn settle(&mut self, cx: &App) {
        if !cx.has_active_drag() {
            self.cancel();
        }
    }

    /// The handle the item at `position` is dragged by, for the view to
    /// put in the item.
    pub fn grip<V: 'static>(
        &self,
        position: usize,
        cx: &Context<V>,
        access: Access<V, K>,
    ) -> Stateful<Div> {
        let key = self.order[position];
        let bounds = self.bounds.clone();
        let list = self.id;
        let view = cx.weak_entity();
        div()
            .id(("reorder-grip", position))
            .px_1()
            .flex_none()
            .rounded(theme::CORNER_RADIUS)
            .text_color(theme::fg_dim())
            .cursor_grab()
            .hover(|s| s.bg(theme::selected_bg()).text_color(theme::fg()))
            .tooltip(|window, cx| {
                gpui_component::tooltip::Tooltip::new("Drag to reorder").build(window, cx)
            })
            .child(GRIP)
            .on_drag(ReorderDrag { list }, move |_, _, window, cx| {
                let pointer = window.mouse_position();
                let item = bounds.borrow().get(&key).copied().unwrap_or_default();
                view.update(cx, |view, cx| {
                    let this = access(view);
                    this.lifted = Some(Lifted {
                        key,
                        before: this.order.clone(),
                        size: item.size,
                        shift: item.origin - pointer,
                        pointer,
                    });
                    if this.scroll.is_some() {
                        this.autoscroll = Some(cx.spawn(async move |view, cx| loop {
                            cx.background_executor().timer(SCROLL_TICK).await;
                            let held = view
                                .update(cx, |view, cx| {
                                    let this = access(view);
                                    if !cx.has_active_drag() {
                                        return false;
                                    }
                                    if this.autoscroll_step() {
                                        cx.notify();
                                    }
                                    this.lifted.is_some()
                                })
                                .unwrap_or(false);
                            if !held {
                                break;
                            }
                        }));
                    }
                    cx.notify();
                })
                .ok();
                cx.new(|_| NoDragView)
            })
    }

    /// The list: `item` draws the item at a position, lifted or lying in the
    /// list, and is all that differs between lists. Items down a column, two
    /// spaces apart — a list that runs its items another way puts together
    /// [`Self::slot`], [`Self::floating`] and [`Self::handling`] itself.
    pub fn render<V: 'static>(
        &self,
        cx: &Context<V>,
        access: Access<V, K>,
        mut item: impl FnMut(usize, bool) -> AnyElement,
    ) -> Stateful<Div> {
        let mut items: Vec<AnyElement> = Vec::with_capacity(self.order.len());
        for position in 0..self.order.len() {
            items.push(self.slot(position, cx, access, |slot| slot, || item(position, false)));
        }
        let lifted = self.floating(|position| item(position, true));
        self.handling(
            div().id(self.id).relative().flex().flex_col().gap_2(),
            cx,
            access,
        )
        .children(items)
        .children(lifted)
    }

    /// One item's slot, with `item` in it — or, while the item it holds is
    /// lifted, the gap it left. The slot is measured, for the size of that
    /// gap, and is a place a held item swaps with once the pointer is far
    /// enough into it: half a card down a column, a step into it along a row.
    /// `fit` gives the slot its room in the caller's layout: a row of panes its
    /// share of the width, a column of cards nothing.
    pub fn slot<V: 'static>(
        &self,
        position: usize,
        cx: &Context<V>,
        access: Access<V, K>,
        fit: impl FnOnce(Stateful<Div>) -> Stateful<Div>,
        item: impl FnOnce() -> AnyElement,
    ) -> AnyElement {
        let key = self.order[position];
        let list = self.id;
        let bounds = self.bounds.clone();
        let measure = gpui::canvas(
            move |drawn, _, _| {
                bounds.borrow_mut().insert(key, drawn);
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let lifted = self.lifted.as_ref().filter(|lifted| lifted.key == key);
        let slot = fit(div()
            .id((list, position))
            .relative()
            .child(measure)
            .on_drag_move(
                cx.listener(move |view, event: &DragMoveEvent<ReorderDrag>, _, cx| {
                    // Every slot hears every drag of this kind, in every
                    // list of the view: only this list's own, and only
                    // the slot the pointer is in, act.
                    if event.drag(cx).list != list {
                        return;
                    }
                    if access(view).drag_over(position, event.bounds, event.event.position) {
                        cx.notify();
                    }
                }),
            ));
        match lifted {
            Some(lifted) => self
                .axis
                .gap(slot, lifted.size)
                .rounded(theme::CORNER_RADIUS)
                .bg(theme::selected_bg())
                .debug_selector(move || format!("reorder-gap:{position}"))
                .into_any_element(),
            None => slot.child(item()).into_any_element(),
        }
    }

    /// The item held at the pointer, over everything else, if one is held.
    /// Drawn by the same code as when it lies in its slot, so it keeps its
    /// fields, its terminal, all of it — and, holding no frame of its own, it
    /// looks exactly like the item in the list unless `item` draws it as
    /// lifted: the settings' cards frame theirs with the accent and a shadow.
    /// A caller adds what this returns after its slots.
    pub fn floating(&self, mut item: impl FnMut(usize) -> AnyElement) -> Option<AnyElement> {
        let lifted = self.lifted.as_ref()?;
        let position = (self.order.iter()).position(|key| *key == lifted.key)?;
        let held = self.axis.lifted(div(), lifted.size).child(item(position));
        Some(
            gpui::deferred(
                gpui::anchored()
                    .position(lifted.pointer + lifted.shift)
                    .snap_to_window()
                    .child(held),
            )
            // Over the dialog it is in, like a dialog's own dropdowns.
            .with_priority(gpui_base::POPUP_PRIORITY)
            .into_any_element(),
        )
    }

    /// What the list needs of the element holding its slots: the moves that
    /// carry a held item with the pointer, and letting go on it to keep the
    /// order shown. It is also measured, to scroll by an item held at its
    /// edge — see [`Self::scrolling_in`].
    pub fn handling<V: 'static>(
        &self,
        container: Stateful<Div>,
        cx: &Context<V>,
        access: Access<V, K>,
    ) -> Stateful<Div> {
        let list = self.id;
        let list_bounds = self.list_bounds.clone();
        let scroll = self.scroll.clone();
        let measure = gpui::canvas(
            move |drawn, _, _| {
                let offset = scroll.as_ref().map_or(px(0.), |scroll| scroll.offset().y);
                list_bounds.set((drawn, offset));
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        container
            .child(measure)
            .on_drag_move(
                cx.listener(move |view, event: &DragMoveEvent<ReorderDrag>, _, cx| {
                    if event.drag(cx).list != list {
                        return;
                    }
                    if let Some(lifted) = &mut access(view).lifted {
                        lifted.pointer = event.event.position;
                        cx.notify();
                    }
                }),
            )
            .on_drop(cx.listener(move |view, drag: &ReorderDrag, _, cx| {
                if drag.list == list {
                    access(view).lifted = None;
                    cx.notify();
                }
            }))
    }
    /// Scroll the area the list is in towards the edge the lifted item is
    /// held at, if near one, and move the item among those the scrolling
    /// brought under the pointer: the pointer standing still, nothing else
    /// would. Whether anything changed.
    fn autoscroll_step(&mut self) -> bool {
        let (Some(lifted), Some(scroll)) = (&self.lifted, &self.scroll) else {
            return false;
        };
        let y = lifted.pointer.y;
        let mut changed = false;
        // What was drawn last has moved by whatever was scrolled since: a
        // step can come before the frame showing the one before it.
        let (list, drawn_at) = self.list_bounds.get();
        let since = |offset: Pixels| offset - drawn_at;
        let margin = px(SCROLL_MARGIN);
        let step = scroll_step(scroll.bounds(), y).map(|step| {
            let moved = since(scroll.offset().y);
            step.clamp(
                (list.top() + moved + margin - y).min(px(0.)),
                (list.bottom() + moved - margin - y).max(px(0.)),
            )
        });
        if let Some(step) = step {
            let offset = scroll.offset();
            let new = (offset.y - step).clamp(-scroll.max_offset().y, px(0.));
            if new != offset.y {
                scroll.set_offset(point(offset.x, new));
                changed = true;
            }
        }
        let moved = since(scroll.offset().y);
        let under = self.order.iter().enumerate().find_map(|(position, key)| {
            let mut bounds = *self.bounds.borrow().get(key)?;
            bounds.origin.y += moved;
            (y >= bounds.top() && y < bounds.bottom()).then_some((position, bounds))
        });
        if let Some((position, bounds)) = under {
            changed |= self.drag_over(position, bounds, point(px(0.), y));
        }
        changed
    }

    /// Move the lifted item to `position` once the pointer, `at`, is far
    /// enough into the item drawn there, `bounds`, coming from the lifted
    /// one's side. Whether it moved.
    ///
    /// Half of it is what stops two neighbours trading places on every move.
    /// Down a column that is the whole rule: a card's middle is within reach,
    /// and an item too tall for the area is scrolled to — see
    /// [`Self::autoscroll_step`]. Along a row nothing scrolls and half a pane
    /// can be half the window, which is far enough that the swap stops
    /// answering the hand, so there the claim is capped.
    fn drag_over(&mut self, position: usize, bounds: Bounds<Pixels>, at: Point<Pixels>) -> bool {
        let Some(lifted) = &self.lifted else {
            return false;
        };
        // Every item hears every move; only the one under the pointer acts.
        let (start, length) = (self.axis.start(bounds), self.axis.length(bounds));
        let at = self.axis.at(at);
        if at < start || at >= start + length {
            return false;
        }
        let Some(from) = (self.order.iter()).position(|key| *key == lifted.key) else {
            return false;
        };
        let claim = match self.axis {
            Axis::Vertical => length / 2.,
            Axis::Horizontal => (length / 2.).min(px(CLAIM)),
        };
        let past = (position < from && at < start + length - claim)
            || (position > from && at > start + claim);
        if past {
            self.move_item(from, position);
        }
        past
    }
}

/// How far to scroll `area` down (negative: up) for an item held at `y`,
/// if near enough an edge to scroll at all.
fn scroll_step(area: Bounds<Pixels>, y: Pixels) -> Option<Pixels> {
    // Half the area at most, so a short one does not scroll both ways.
    let zone = px(SCROLL_ZONE).min(area.size.height / 2.);
    if zone <= px(0.) {
        return None;
    }
    let speed = |depth: Pixels| px(SCROLL_STEP) * (depth / zone).min(1.);
    if y < area.top() + zone {
        Some(-speed(area.top() + zone - y))
    } else if y > area.bottom() - zone {
        Some(speed(y - (area.bottom() - zone)))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::size;

    fn list_lifting(key: char) -> ReorderList<char> {
        let mut list = ReorderList::new("test", vec!['a', 'b', 'c']);
        list.lifted = Some(Lifted {
            key,
            before: list.order.clone(),
            size: Size::default(),
            shift: Point::default(),
            pointer: Point::default(),
        });
        list
    }

    fn item_at(top: f32, height: f32) -> Bounds<Pixels> {
        Bounds::new(point(px(0.), px(top)), size(px(100.), px(height)))
    }

    /// An item dragged down changes places with the next one only once the
    /// pointer is past that one's middle, and not back again while it stays
    /// over the same item, now above it.
    #[test]
    fn a_dragged_item_moves_past_the_middle_of_another() {
        let mut list = list_lifting('a');
        let b = item_at(100., 200.);
        assert!(
            !list.drag_over(1, b, point(px(0.), px(150.))),
            "short of the middle"
        );
        assert!(list.drag_over(1, b, point(px(0.), px(210.))));
        assert_eq!(list.order, ['b', 'a', 'c']);
        // `b` is now at 0, still under the pointer, and stays put.
        assert!(!list.drag_over(0, item_at(0., 200.), point(px(0.), px(210.))));
        assert_eq!(list.order, ['b', 'a', 'c']);
        // An item the pointer is not over does nothing.
        assert!(!list.drag_over(2, item_at(400., 50.), point(px(0.), px(210.))));
    }

    /// A pane — a row's item, hundreds of pixels wide — is claimed a step into
    /// its neighbour rather than half over it, and does not move back while the
    /// pointer is over the place it took.
    #[test]
    fn a_wide_item_is_claimed_at_its_near_edge() {
        let mut list = list_lifting('a').along(Axis::Horizontal);
        let column = |left: f32| Bounds::new(point(px(left), px(0.)), size(px(600.), px(400.)));
        assert!(
            !list.drag_over(1, column(600.), point(px(630.), px(200.))),
            "short of the claim"
        );
        assert!(list.drag_over(1, column(600.), point(px(641.), px(200.))));
        assert_eq!(list.order, ['b', 'a', 'c']);
        // Back leftwards, over the column now drawn first: `CLAIM` from its
        // far edge, not from its middle.
        assert!(!list.drag_over(0, column(0.), point(px(565.), px(200.))));
        assert!(list.drag_over(0, column(0.), point(px(555.), px(200.))));
        assert_eq!(list.order, ['a', 'b', 'c']);
    }

    #[test]
    fn an_item_held_near_an_edge_scrolls_towards_it() {
        let area = item_at(100., 400.);
        assert_eq!(scroll_step(area, px(300.)), None, "in the middle");
        assert_eq!(scroll_step(area, px(100.)), Some(px(-SCROLL_STEP)));
        assert_eq!(
            scroll_step(area, px(20.)),
            Some(px(-SCROLL_STEP)),
            "past the edge"
        );
        assert_eq!(scroll_step(area, px(500.)), Some(px(SCROLL_STEP)));
        let slow = scroll_step(area, px(480.)).unwrap();
        assert!(px(0.) < slow && slow < px(SCROLL_STEP), "slower further in");
    }

    #[test]
    fn moving_past_either_end_changes_nothing() {
        let mut list = ReorderList::new("test", vec!['a', 'b']);
        list.move_item(0, 2);
        list.move_item(2, 0);
        assert_eq!(list.order, ['a', 'b']);
        list.move_item(1, 0);
        assert_eq!(list.order, ['b', 'a']);
    }
}
