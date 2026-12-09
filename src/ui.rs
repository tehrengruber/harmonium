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

use gpui::prelude::FluentBuilder as _;
use gpui::{
    div, px, transparent_black, AnyElement, App, Context, Div, ElementId, Entity,
    InteractiveElement as _, IntoElement, RenderOnce, SharedString, Stateful, Styled as _, Window,
};
use gpui_base::SelectableText;
use gpui_component::input::{
    Editor, EditorState, GutterStyle, Input, InputState, Textarea, TextareaState,
};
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
        Input::new(state)
            .px_1p5()
            .py_0p5()
            .h_auto()
            .into_any_element()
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

/// A box for bash — a command, a variable's value, a setup script —
/// highlighted as bash, without line numbers or anything else of a code
/// editor's that a form field has no room for. It wraps, and is laid out
/// as [`TextareaState`]'s box is, so the two can stand in one form.
pub fn shell_state(
    placeholder: &'static str,
    window: &mut Window,
    cx: &mut Context<EditorState>,
) -> EditorState {
    EditorState::new(window, cx)
        .language("bash")
        .placeholder(placeholder)
        .line_number(false)
        .folding(false)
        .indent_guides(false)
        // Its own search panel and active-line band are for a file, not for
        // a line or three in a dialog, where ctrl-f belongs to the dialog.
        .searchable(false)
        .active_line_only_when_focused(true)
        .soft_wrap(true)
}

/// A [`shell_state`] drawn as a field, growing with its content up to
/// `max_rows` lines and scrolling past that.
///
/// The editor does not grow by itself, and is never under two lines high,
/// so the box is sized here from the rows its text wraps to; a one-line
/// value clips the second, empty, row rather than standing taller than the
/// one-line fields beside it.
#[derive(IntoElement)]
pub struct ShellField {
    state: Entity<EditorState>,
    max_rows: usize,
    readonly: bool,
}

pub fn shell_field(state: &Entity<EditorState>, max_rows: usize) -> ShellField {
    ShellField {
        state: state.clone(),
        max_rows,
        readonly: false,
    }
}

impl ShellField {
    pub fn readonly(mut self, readonly: bool) -> Self {
        self.readonly = readonly;
        self
    }
}

impl RenderOnce for ShellField {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let rows = self
            .state
            .read(cx)
            .display_map()
            .wrap_row_count()
            .clamp(1, self.max_rows.max(1));
        let rem = theme::rem_size(cx);
        let line = theme::CONTROL_LINE_HEIGHT.to_pixels(rem);
        // The same frame as a textarea's (see `TextState for
        // TextareaState`): 2px of padding and a 1px border each way.
        let height = line * rows as f32 + px(2. * 2. + 2.);
        Editor::new(&self.state)
            // With no line numbers there is no gutter, but its gap to the
            // text is kept, and would set this text off from every other
            // field's.
            .gutter_style(GutterStyle::default().with_gap(px(0.)))
            .xsmall()
            .text_sm()
            .line_height(theme::CONTROL_LINE_HEIGHT)
            .px_0p5()
            .py_0p5()
            .when(self.readonly, |editor| editor.appearance(false))
            .readonly(self.readonly)
            .h(height)
            // Centred, the clipped second row would push the first half out
            // of the top.
            .items_start()
            .overflow_hidden()
    }
}

/// Drawn without a cap, growing with all it holds; [`shell_field`] takes one.
impl TextState for EditorState {
    fn field(state: &Entity<Self>) -> AnyElement {
        shell_field(state, usize::MAX).into_any_element()
    }
    fn text(state: &Entity<Self>, cx: &App) -> SharedString {
        state.read(cx).value()
    }
    fn readonly_field(state: &Entity<Self>) -> AnyElement {
        shell_field(state, usize::MAX)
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
