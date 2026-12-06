//! The metric every one-line control is drawn on.
//!
//! Chips, buttons and text fields are one family: the same padding, the same
//! line box, the same 1px border and the same corner radius. Only colour
//! tells them apart, so a chip standing beside a field is exactly as tall as
//! the field and the row they share doesn't jog.
//!
//! gpui-component's `Input` picks its padding from a `Size` whose steps are
//! fixed pixels — none of them our spacing, and none of them moving with the
//! font-size setting — so [`field`] restates the metric on top of it rather
//! than choosing whichever `Size` comes closest.

use gpui::{
    div, transparent_black, AnyElement, App, Div, ElementId, Entity, InteractiveElement as _,
    IntoElement as _, SharedString, Stateful, Styled as _,
};
use gpui_base::SelectableText;
use gpui_component::input::{Input, InputState, Textarea, TextareaState};
use gpui_component::Sizable as _;

use crate::theme;

/// A one-line control — chip, toggle, button. What is fixed here is only the
/// box; the colours, the hover and the click belong to the caller, and are
/// the whole of what says which kind of control this is.
pub fn control(id: impl Into<ElementId>) -> Stateful<Div> {
    div()
        .id(id)
        .px_1p5()
        .py_0p5()
        // Bordered even where nothing is drawn: a 1px line present on some
        // controls and absent on others is a 2px height difference between
        // two of them in the same row.
        .border_1()
        .border_color(transparent_black())
        .rounded(theme::CORNER_RADIUS)
        .text_sm()
        .line_height(theme::CONTROL_LINE_HEIGHT)
        .cursor_pointer()
}

/// A text field on that same metric. `Input` refines the caller's style
/// last, so these replace its own padding rather than adding to it —
/// including its fixed 32px height, which is the whole reason a field used
/// to tower over the chips under it. Left to size itself, it comes out as
/// the line box plus this padding, which is what [`control`] is.
pub fn field<S: TextState>(state: &Entity<S>) -> AnyElement {
    S::field(state)
}

/// A field that shows text rather than taking it: the pointer still selects
/// and the copy shortcut still copies, but nothing can be typed into it.
/// `readonly`, not `disabled`: a disabled input never takes focus, so it can
/// neither be selected in nor copied from.
pub fn readonly_field<S: TextState>(state: &Entity<S>) -> AnyElement {
    S::readonly_field(state)
}

/// Text the pointer can select and the copy shortcut copy, for anything
/// shown that isn't fixed — a message, an error, a name. It wraps, and takes
/// its font and colour from where it is placed like a plain string does.
/// `id` has to be unique among its siblings: the selection is kept under it.
pub fn selectable(id: impl Into<ElementId>, text: impl Into<SharedString>) -> SelectableText {
    SelectableText::new(id, text)
}

/// A text state either widget can show: a one-line [`InputState`] or a
/// multi-line [`TextareaState`], each drawn by its own element.
pub trait TextState: 'static + Sized {
    fn field(state: &Entity<Self>) -> AnyElement;
    fn readonly_field(state: &Entity<Self>) -> AnyElement;
    fn text(state: &Entity<Self>, cx: &App) -> SharedString;
}

/// What a field holds, trimmed.
pub fn text<S: TextState>(state: &Entity<S>, cx: &App) -> String {
    S::text(state, cx).trim().to_string()
}

impl TextState for InputState {
    fn field(state: &Entity<Self>) -> AnyElement {
        Input::new(state).px_1p5().py_0p5().h_auto().into_any_element()
    }
    fn text(state: &Entity<Self>, cx: &App) -> SharedString {
        state.read(cx).value()
    }
    fn readonly_field(state: &Entity<Self>) -> AnyElement {
        Input::new(state)
            .appearance(false)
            .h_auto()
            .readonly(true)
            .into_any_element()
    }
}

/// A one-line field drawn as [`field`] is, greyed out and taking no input:
/// for a value that does not apply in the form's current state.
pub fn disabled_field(state: &Entity<InputState>) -> AnyElement {
    Input::new(state)
        .px_1p5()
        .py_0p5()
        .h_auto()
        .disabled(true)
        .into_any_element()
}

/// A box of several lines pads its text from the inside as well, by an
/// amount its size picks and nothing else sets — so the smallest size, whose
/// inner padding is 4px across and none down, plus 2px on the frame lands on
/// the same 6px and 2px a one-line field has. Text stays the size every
/// other field's is.
impl TextState for TextareaState {
    fn field(state: &Entity<Self>) -> AnyElement {
        Textarea::new(state)
            .xsmall()
            .text_sm()
            .px_0p5()
            .py_0p5()
            .h_auto()
            .into_any_element()
    }
    fn text(state: &Entity<Self>, cx: &App) -> SharedString {
        state.read(cx).value()
    }
    fn readonly_field(state: &Entity<Self>) -> AnyElement {
        Textarea::new(state)
            .xsmall()
            .text_sm()
            .appearance(false)
            .h_auto()
            .readonly(true)
            .into_any_element()
    }
}

/// A plain button: bordered, greyed on hover.
pub fn button(id: impl Into<ElementId>) -> Stateful<Div> {
    control(id)
        .border_color(theme::border())
        .text_color(theme::fg())
        .hover(|s| s.bg(theme::hover_bg()))
}
