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
//! Held near an edge of the area the list scrolls in, the item scrolls it,
//! faster the closer it is: an item taller than what is left of the area
//! could otherwise never be moved past its neighbour.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::Hash;
use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    div, point, px, AnyElement, App, AppContext as _, Bounds, Context, Div, DragMoveEvent,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Point, Render, ScrollHandle,
    Size, Stateful, StatefulInteractiveElement as _, Styled as _, Task, Window,
};

use crate::theme;

/// What a list item is dragged by: the same handle every reorderable list in
/// the app shows.
pub(crate) const GRIP: &str = "⠿";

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
            lifted: None,
            bounds: Default::default(),
            list_bounds: Default::default(),
            scroll: None,
            autoscroll: None,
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
            if let Some(lifted) = self.lifted.take() {
                self.order = lifted.before;
            }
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

    /// The list: `item` draws the item at a position, lifted or lying in
    /// the list, and is all that differs between lists.
    pub fn render<V: 'static>(
        &self,
        cx: &Context<V>,
        access: Access<V, K>,
        mut item: impl FnMut(usize, bool) -> AnyElement,
    ) -> Stateful<Div> {
        let list = self.id;
        let items: Vec<AnyElement> = (0..self.order.len())
            .map(|position| self.render_item(position, &mut item, cx, access))
            .collect();
        let lifted = self.lifted.as_ref().and_then(|lifted| {
            let position = self.order.iter().position(|key| *key == lifted.key)?;
            let held = div().w(lifted.size.width).child(item(position, true));
            Some(
                gpui::deferred(
                    gpui::anchored()
                        .position(lifted.pointer + lifted.shift)
                        .snap_to_window()
                        .child(held),
                )
                // Over the dialog it is in, like a dialog's own dropdowns.
                .with_priority(gpui_base::POPUP_PRIORITY),
            )
        });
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
        div()
            .id(list)
            .relative()
            .child(measure)
            .flex()
            .flex_col()
            .gap_2()
            .children(items)
            .children(lifted)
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

    /// The item at `position` lying in the list — or, while it is the one
    /// lifted, the gap it left.
    fn render_item<V: 'static>(
        &self,
        position: usize,
        item: &mut impl FnMut(usize, bool) -> AnyElement,
        cx: &Context<V>,
        access: Access<V, K>,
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
        div()
            .id((list, position))
            .relative()
            .child(measure)
            .on_drag_move(
                cx.listener(move |view, event: &DragMoveEvent<ReorderDrag>, _, cx| {
                    if event.drag(cx).list == list
                        && access(view).drag_over(position, event.bounds, event.event.position.y)
                    {
                        cx.notify();
                    }
                }),
            )
            .map(|wrapper| match lifted {
                Some(lifted) => wrapper
                    .h(lifted.size.height)
                    .rounded(theme::CORNER_RADIUS)
                    .bg(theme::selected_bg()),
                None => wrapper.child(item(position, false)),
            })
            .into_any_element()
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
            changed |= self.drag_over(position, bounds, y);
        }
        changed
    }

    /// Move the lifted item to `position` once the pointer is past the
    /// middle of the item drawn there, `bounds`, coming from the lifted
    /// one's side — so a tall item it swaps with does not swap straight
    /// back. Whether it moved.
    fn drag_over(&mut self, position: usize, bounds: Bounds<Pixels>, y: Pixels) -> bool {
        let Some(lifted) = &self.lifted else {
            return false;
        };
        // Every item hears every move; only the one under the pointer acts.
        let (top, height) = (bounds.origin.y, bounds.size.height);
        if y < top || y >= top + height {
            return false;
        }
        let Some(from) = self.order.iter().position(|key| *key == lifted.key) else {
            return false;
        };
        let middle = top + height / 2.;
        let past = (position < from && y < middle) || (position > from && y > middle);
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
        assert!(!list.drag_over(1, b, px(150.)), "short of the middle");
        assert!(list.drag_over(1, b, px(210.)));
        assert_eq!(list.order, ['b', 'a', 'c']);
        // `b` is now at 0, still under the pointer, and stays put.
        assert!(!list.drag_over(0, item_at(0., 200.), px(210.)));
        assert_eq!(list.order, ['b', 'a', 'c']);
        // An item the pointer is not over does nothing.
        assert!(!list.drag_over(2, item_at(400., 50.), px(210.)));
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
