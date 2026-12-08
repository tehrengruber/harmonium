//! A thread of messages, drawn the same wherever harmonium shows one: a bar
//! down its left side, a headline that folds it and carries what acts on
//! it, then each message, who said it above what was said.

use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    div, App, ClickEvent, Div, ElementId, Hsla, ImageCacheError, ImageSource,
    InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window,
};
use gpui_component::spinner::Spinner;
use gpui_component::text::{SelectionFormat, TextView};
use gpui_component::{Icon, Sizable as _};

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
    let title = title.into();
    div()
        .flex()
        .items_center()
        .gap_2()
        .text_xs()
        .text_color(theme::fg_dim())
        .child(
            div()
                .id(id.into())
                .flex()
                .gap_1()
                .cursor_pointer()
                .text_color(theme::fg())
                .hover(|s| s.text_color(theme::accent()))
                .child(if folded { "▸" } else { "▾" })
                .when(!title.is_empty(), |toggle| toggle.child(title))
                .on_click(toggle),
        )
}

/// The line over a message naming who said it, in `color`; the caller adds
/// what else belongs beside the name.
pub fn author(who: impl Into<SharedString>, color: Hsla) -> Div {
    div()
        .flex()
        .gap_2()
        .text_xs()
        .text_color(color)
        .child(who.into())
}

/// One message: `by` (see [`author`]) over `body`, dimmed where it is only
/// there as context.
pub fn message(by: impl IntoElement, body: impl IntoElement, dim: bool) -> Div {
    div()
        .flex()
        .flex_col()
        .when(dim, |row| row.opacity(0.6))
        .child(in_line_with_field(by))
        .child(in_line_with_field(div().text_sm().child(body)))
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

/// What a message says, rendered as Markdown: selectable, copied as its
/// source. Its text is an agent's, so it is kept inert: no image is loaded,
/// from the network or from disk, and only web and mail links stay links,
/// the rest drawn as their text, so no click hands the system a path or a
/// scheme to open. LaTeX math is typeset; see `crate::math`.
pub fn markdown(id: impl Into<ElementId>, text: impl Into<SharedString>) -> TextView {
    let view = TextView::markdown(id, text);
    #[cfg(feature = "math")]
    let view = view.plugin(crate::math::InlineMath).plugin(crate::math::DisplayMath);
    view
        .selectable(true)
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
