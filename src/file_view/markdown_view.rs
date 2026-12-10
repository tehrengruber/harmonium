//! The tab Markdown is shown in: rendered the way messages are, scrolled,
//! and selectable, a selection copied as its source.

use gpui::{
    div, App, AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, Styled as _, Window,
};
use gpui_component::text::{MarkdownExtensions, TextView, TextViewState};

use crate::{paging, theme, thread};

pub struct MarkdownView {
    path: String,
    text: SharedString,
    /// The parse, kept with the tab: a view that parses as it draws parses
    /// again whenever the tab comes back into view.
    state: Entity<TextViewState>,
    /// Held while the tab is shown, for Page Up and Page Down.
    focus: FocusHandle,
}

impl MarkdownView {
    pub fn new(path: String, text: String, cx: &mut Context<Self>) -> Self {
        let state = cx.new(|cx| TextViewState::markdown(&text, cx));
        Self {
            path,
            text: text.into(),
            state,
            focus: cx.focus_handle(),
        }
    }
}

impl Focusable for MarkdownView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for MarkdownView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = div()
            .px_2()
            .py_1()
            .text_xs()
            .truncate()
            .text_color(theme::fg_dim())
            .child(SharedString::from(self.path.clone()));
        // A file's HTML is shown as the text it is written as. Set before
        // `inert` adds its plugins to the extensions.
        let view = TextView::new(&self.state)
            .markdown_extensions(MarkdownExtensions::default().raw_html(false));
        let body = thread::inert(view, &self.text).scrollable(true);
        let list = self.state.read(cx).list_state().clone();
        paging::pages(div().track_focus(&self.focus), list, cx.entity_id())
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::surface())
            .child(header)
            .child(div().flex_1().min_h_0().pl_4().pr_1().pb_2().child(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A long file moves a screen at a time on Page Up and Down, and stops
    /// at its top.
    #[gpui::test]
    fn a_long_file_pages(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            crate::paging::init(cx);
        });
        let text: String = (1..=500).map(|n| format!("Line {n}\n\n")).collect();
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_, cx) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| MarkdownView::new("a.md".into(), text, cx));
            *keep.borrow_mut() = Some(view.clone());
            gpui_component::Root::new(view, window, cx)
        });
        let view = holder.borrow().clone().expect("the view was built");
        cx.update(|window, cx| window.focus(&view.read(cx).focus_handle(cx), cx));
        cx.run_until_parked();
        let list = view.read_with(cx, |view, cx| view.state.read(cx).list_state().clone());
        let top = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            -list.scroll_px_offset_for_scrollbar().y
        };
        let screen = list.viewport_bounds().size.height;
        assert!(screen > gpui::px(0.), "the file was never drawn");

        cx.simulate_keystrokes("pagedown pagedown");
        assert_eq!(top(cx), screen * 2., "two screens down");
        cx.simulate_keystrokes("pageup pageup pageup");
        assert_eq!(top(cx), gpui::px(0.), "back at the top, and no further");
    }
}
