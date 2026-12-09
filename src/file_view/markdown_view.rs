//! The tab Markdown is shown in: rendered the way messages are, scrolled,
//! and selectable, a selection copied as its source.

use gpui::{
    div, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Window,
};
use gpui_component::text::{MarkdownExtensions, TextView, TextViewState};

use crate::{theme, thread};

pub struct MarkdownView {
    path: String,
    text: SharedString,
    /// The parse, kept with the tab: a view that parses as it draws parses
    /// again whenever the tab comes back into view.
    state: Entity<TextViewState>,
}

impl MarkdownView {
    pub fn new(path: String, text: String, cx: &mut Context<Self>) -> Self {
        let state = cx.new(|cx| TextViewState::markdown(&text, cx));
        Self {
            path,
            text: text.into(),
            state,
        }
    }
}

impl Render for MarkdownView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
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
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::surface())
            .child(header)
            .child(div().flex_1().min_h_0().pl_4().pr_1().pb_2().child(body))
    }
}
