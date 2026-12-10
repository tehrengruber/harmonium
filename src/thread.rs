//! A thread of messages, drawn the same wherever harmonium shows one: a bar
//! down its left side, a headline that folds it and carries what acts on
//! it, then each message, who said it above what was said.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    div, px, rems, App, AppContext as _, ClickEvent, Div, ElementId, Entity, Hsla, ImageCacheError,
    ImageSource, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, StyleRefinement, Styled as _, Window,
};
use gpui_base::text::CodeBlock;
use gpui_component::spinner::Spinner;
use gpui_component::text::{SelectionFormat, TextView, TextViewState, TextViewStyle};
use gpui_component::{ActiveTheme as _, Icon, Sizable as _};

use crate::theme;

/// What a thread sits in: a bar down its left side, in `mark`, the whole
/// height of it. On `ground` where nothing around it puts room above and
/// below; `None` where something does, as a diff does around its cards.
pub fn frame(mark: Hsla, ground: Option<Hsla>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .pl_2()
        .pr_1()
        .border_l_2()
        .border_color(mark)
        .when_some(ground, |card, ground| card.py_1().bg(ground))
}

/// The headline: `title`, if any, behind a fold marker, the two together
/// folding the thread or unfolding it through `toggle`. What else the caller adds goes
/// after them, a spacer first for what belongs on the right.
pub fn heading(
    id: impl Into<SharedString>,
    title: impl Into<SharedString>,
    folded: bool,
    toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let (title, id) = (title.into(), id.into());
    div()
        .flex()
        .items_center()
        .gap_2()
        .text_xs()
        .text_color(theme::fg_dim())
        .child(
            div()
                .id(id.clone())
                .group(id.clone())
                .flex()
                .items_center()
                .gap_1()
                .cursor_pointer()
                .text_color(theme::fg())
                .hover(|s| s.text_color(theme::accent()))
                .child(
                    crate::ui::fold_chevron(!folded)
                        .group_hover(id, |s| s.text_color(theme::accent())),
                )
                .when(!title.is_empty(), |toggle| toggle.child(title))
                .on_click(toggle),
        )
}

/// The line over a message naming who said it, in `color`; the caller adds
/// what else belongs beside the name.
pub fn author(who: impl Into<SharedString>, color: Hsla) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .text_xs()
        .text_color(color)
        .child(who.into())
}

/// One message: `by` (see [`author`]) over `body`, dimmed where it is only
/// there as context; `by` alone where the message is folded, `body` `None`.
pub fn message(by: impl IntoElement, body: Option<impl IntoElement>, dim: bool) -> Div {
    div()
        .flex()
        .flex_col()
        .when(dim, |row| row.opacity(0.6))
        .child(in_line_with_field(by))
        .when_some(body, |row, body| {
            row.child(in_line_with_field(div().text_sm().child(body)))
        })
}

/// Something under way in the thread, said in `text` beside a spinner,
/// where the next message will be.
pub fn progress(text: impl Into<SharedString>) -> Div {
    in_line_with_field(
        div()
            .flex()
            .items_center()
            .gap_2()
            .text_xs()
            .text_color(theme::fg_dim())
            .child(spinner())
            .child(text.into()),
    )
}

/// Where the thread stands, where the next message will be: like
/// [`progress`], with nothing under way.
pub fn status(text: impl Into<SharedString>, color: gpui::Hsla) -> Div {
    in_line_with_field(div().text_xs().text_color(color).child(text.into()))
}

/// What spins while something is under way.
pub fn spinner() -> Spinner {
    Spinner::new()
        .icon(Icon::default().path("icons/loader.svg"))
        .color(theme::fg_dim())
        .xsmall()
}

/// A message's text, set in as far as an editor's field sets its own: the
/// editor's room, the field's border and its padding. A reply typed under a
/// message starts where the message does.
fn in_line_with_field(text: impl IntoElement) -> Div {
    div().px_1().child(
        div()
            .px_1p5()
            .border_x_1()
            .border_color(gpui::transparent_black())
            .child(text),
    )
}

/// What an agent is told of how [`markdown`] shows what it writes.
#[cfg(feature = "mcp")]
pub fn format_instructions() -> String {
    let mut text = String::from(
        "Messages and thread replies are shown to the user as Markdown, without images; \
         only http(s) and mailto links are clickable.",
    );
    if cfg!(feature = "math") {
        text.push_str(" LaTeX math in $…$ or $$…$$ is typeset.");
    }
    text
}

/// What a message says, rendered as Markdown: selectable, copied as its
/// source. Its text is an agent's, so it is kept inert: no image is loaded,
/// from the network or from disk, and only web and mail links stay links,
/// the rest drawn as their text, so no click hands the system a path or a
/// scheme to open. LaTeX math is typeset; see `crate::math`.
///
/// A code block is sized in rems, as the terminal is: left to the library it
/// takes the theme's `mono_font_size`, a fixed 13px, which stays put as the
/// font-size setting moves. That value can't be scaled instead, since the
/// library's diff already multiplies it by the rem.
///
/// A block's language is drawn by [`code_block_header`], in a bar across the
/// block's top, rather than left to the library, whose label sits in a line of
/// its own as tall as a line of code. The library's hook for it, and the
/// padding that makes room for it, are one setting per view, not per block: a
/// message with any labelled block gives every block a bar, and one without
/// keeps the library's plain blocks.
pub fn markdown(id: impl Into<ElementId>, text: impl Into<SharedString>) -> TextView {
    let text = text.into();
    inert(TextView::markdown(id, text.clone()), &text)
}

/// [`markdown`]'s settings, on `view` showing `text`.
pub fn inert(view: TextView, text: &str) -> TextView {
    let labelled = has_labelled_fence(text);
    #[cfg(feature = "math")]
    let view = view
        .plugin(crate::math::InlineMath)
        .plugin(crate::math::DisplayMath);
    let code_block = StyleRefinement::default()
        .text_size(rems(theme::MONO_REMS))
        .py(rems(CODE_PAD_REMS));
    let view = if labelled {
        // Clipped, so the bar ends at the block's border.
        let code_block = code_block
            .overflow_hidden()
            .pt(rems(BAR_REMS + CODE_PAD_REMS));
        view.style(TextViewStyle::default().code_block(code_block))
            .code_block_actions(|block, _, cx| code_block_header(block, cx))
    } else {
        view.style(TextViewStyle::default().code_block(code_block))
    };
    view.selectable(true)
        .selection_format(SelectionFormat::Source)
        .image_source(|_| {
            ImageSource::Custom(Arc::new(|_, _| {
                Some(Err(ImageCacheError::Asset("images are not shown".into())))
            }))
        })
        .link(|link, _| {
            let url = link.url.to_ascii_lowercase();
            ["https://", "http://", "mailto:"]
                .iter()
                .any(|scheme| url.starts_with(scheme))
                .then(|| link.clone())
        })
}

/// Where the library puts a code block's corner element: `top_2`,
/// `right_2`.
const CORNER_REMS: f32 = 0.5;
/// The room above and below the code, short of the library's 14px so a
/// block stays compact; the bar, when there is one, comes on top of it.
const CODE_PAD_REMS: f32 = 0.5;
/// The language's text size, the bar's padding around it, and the bar's
/// height.
const LABEL_REMS: f32 = 0.625;
const BAR_PAD_REMS: f32 = 0.25;
const BAR_REMS: f32 = LABEL_REMS + 2. * BAR_PAD_REMS;

/// A bar across a code block's top, in a shade of its own, the language at
/// its right end. The library places this element in the block's corner and
/// gives it no width of its own, so the bar is set back out to the block's
/// edge and drawn far wider than any block: the block clips it to its own
/// width (see [`markdown`]).
fn code_block_header(block: &CodeBlock, cx: &App) -> Div {
    div()
        .absolute()
        .top(rems(-CORNER_REMS))
        .right(rems(-CORNER_REMS))
        .w(px(10_000.))
        .h(rems(BAR_REMS))
        .flex()
        .items_center()
        .justify_end()
        .px(rems(0.75))
        .bg(theme::code_header())
        .border_b_1()
        .border_color(theme::rule())
        .font_family(cx.theme().font_family.clone())
        .text_size(rems(LABEL_REMS))
        .line_height(rems(LABEL_REMS))
        .text_color(theme::fg_dim())
        .when_some(block.lang().filter(|lang| !lang.is_empty()), |bar, lang| {
            bar.child(lang)
        })
}

/// Whether some fenced code block in `text` names its language. A line-wise
/// look, not a Markdown parse: a miss costs only whether blocks get a bar.
fn has_labelled_fence(text: &str) -> bool {
    let mut open: Option<(char, usize)> = None;
    for line in text.lines() {
        let line = line.trim_start();
        let Some(mark) = line.chars().next().filter(|c| *c == '`' || *c == '~') else {
            continue;
        };
        let run = line.chars().take_while(|c| *c == mark).count();
        if run < 3 {
            continue;
        }
        let info = line[run..].trim();
        match open {
            None => {
                if !info.is_empty() {
                    return true;
                }
                open = Some((mark, run));
            }
            Some((m, n)) if m == mark && run >= n && info.is_empty() => open = None,
            Some(_) => {}
        }
    }
    false
}

/// The parsed messages of a view, held by the view. A [`markdown`] keeps
/// its parse only while it is drawn: back on a tab that was hidden, every
/// message is parsed again, a long one in the background, laid out short
/// until it is done, and the page scrolled within that shorter height
/// loses its place.
#[derive(Clone, Default)]
pub struct Texts(Rc<RefCell<HashMap<SharedString, Entity<TextViewState>>>>);

impl Texts {
    /// Hold `text` parsed under `id`.
    pub fn keep(&self, id: SharedString, text: &str, cx: &mut App) {
        let state = self.0.borrow().get(&id).cloned();
        match state {
            Some(state) => state.update(cx, |state, cx| state.set_text(text, cx)),
            None => {
                let state = cx.new(|cx| TextViewState::markdown(text, cx));
                self.0.borrow_mut().insert(id, state);
            }
        }
    }

    /// [`markdown`], from what is held under `id` if anything is.
    pub fn markdown(&self, id: SharedString, text: impl Into<SharedString>) -> TextView {
        let text = text.into();
        match self.0.borrow().get(&id) {
            Some(state) => inert(TextView::new(state), &text),
            None => markdown(id, text),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::has_labelled_fence;

    #[test]
    fn a_fence_naming_its_language_is_labelled() {
        assert!(has_labelled_fence("text\n\n```rust\nfn main() {}\n```\n"));
        assert!(has_labelled_fence("~~~ python\nx = 1\n~~~\n"));
        assert!(has_labelled_fence("```\nplain\n```\n\n```bash\nls\n```\n"));
    }

    #[test]
    fn fences_without_a_language_and_their_contents_are_not() {
        assert!(!has_labelled_fence("no code at all, `inline` only"));
        assert!(!has_labelled_fence("```\nplain\n```\n"));
        // A fence line inside a longer fence is content, not a block.
        assert!(!has_labelled_fence("````\n```rust\n````\n"));
        assert!(!has_labelled_fence("~~~\n```rust\n~~~\n"));
    }
}
