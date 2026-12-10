//! Page Up and Page Down: a screen at a time through whatever the view
//! shown scrolls.
//!
//! The keys are actions, so they reach a view wherever the keyboard is in
//! it — a button, a message, the view itself — not only when one element
//! has it. A view answers them where all of that is below it, on the
//! element its tab focuses.

use gpui::{
    actions, point, px, App, EntityId, InteractiveElement, KeyBinding, ListState, ScrollHandle,
};

actions!(harmonium, [PageUp, PageDown]);

/// gpui-component's root names itself with this; it is the shallowest
/// context, so these bindings lose to every deeper one that binds the keys:
/// a text field of many lines moves its cursor a page, the diff pages
/// through itself. A field of one line binds them too but does nothing
/// with them, which lets them through to these.
const ROOT_CONTEXT: &str = "Root";

/// Call after the component library's own `init`.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("pageup", PageUp, Some(ROOT_CONTEXT)),
        KeyBinding::new("pagedown", PageDown, Some(ROOT_CONTEXT)),
    ]);
}

/// Something scrolled up and down by a page.
pub trait Paged {
    /// Move a screen up, or down, no further than either end.
    fn page(&self, down: bool);
}

impl Paged for ScrollHandle {
    fn page(&self, down: bool) {
        let screen = self.bounds().size.height;
        let offset = self.offset();
        let y = if down {
            (offset.y - screen).max(-self.max_offset().y)
        } else {
            (offset.y + screen).min(px(0.))
        };
        self.set_offset(point(offset.x, y));
    }
}

impl Paged for ListState {
    fn page(&self, down: bool) {
        // The list keeps its end in view itself.
        let screen = self.viewport_bounds().size.height;
        self.scroll_by(if down { screen } else { -screen });
    }
}

/// `element`, paging `target` on Page Up and Page Down from anywhere below
/// it, and drawing `view`, the view it is in, again.
pub fn pages<E: InteractiveElement>(
    element: E,
    target: impl Paged + Clone + 'static,
    view: EntityId,
) -> E {
    let down = target.clone();
    element
        .on_action(move |_: &PageUp, _, cx| {
            target.page(false);
            cx.notify(view);
        })
        .on_action(move |_: &PageDown, _, cx| {
            down.page(true);
            cx.notify(view);
        })
}
