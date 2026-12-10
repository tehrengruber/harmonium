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
    div, px, transparent_black, AnyElement, App, Bounds, Context, Div, ElementId, Entity,
    FocusHandle, Focusable, Global, InteractiveElement as _, IntoElement, KeyBinding, MouseButton,
    NoAction, ParentElement as _, Pixels, Point, RenderOnce, SharedString, Stateful, Styled as _,
    Window,
};
use gpui_base::SelectableText;
use gpui_component::input::{
    Editor, EditorState, GutterStyle, Input, InputState, Textarea, TextareaState,
};
use gpui_component::{ActiveTheme as _, Sizable as _, ThemeStyled as _};
use std::rc::Rc;

use crate::theme;

/// Key context of [`control`].
const CONTROL_CONTEXT: &str = "Control";

/// Leave enter and space to a focused [`control`], which gpui turns into its
/// click. Key bindings are matched before any element's own key handling,
/// and the dialog layer binds enter to an OK button our dialogs do not use,
/// so without this enter on a focused button did nothing. Call after the
/// component library's own `init`.
pub fn init_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("enter", NoAction, Some(CONTROL_CONTEXT)),
        KeyBinding::new("space", NoAction, Some(CONTROL_CONTEXT)),
    ]);
}

/// A one-line control — chip, toggle, button. What is fixed here is only the
/// box; the colours, the hover and the click belong to the caller, and are
/// the whole of what says which kind of control this is.
///
/// Reachable with tab, and pressed with enter or space once there — gpui
/// turns either into the caller's click. A click with the pointer leaves the
/// keyboard where it was, though: picking a chip under a field must not take
/// the keyboard out of the field the user is typing in.
pub fn control(id: impl Into<ElementId>) -> Stateful<Div> {
    div()
        .id(id)
        .key_context(CONTROL_CONTEXT)
        .tab_index(0)
        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
        // The border, not a ring outside it: there is no outline in gpui,
        // and the border is already reserved on every control. Only the
        // keyboard, or a dialog opening on it, ever puts focus here.
        .focus(|s| s.border_color(theme::fg()))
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

/// A button and the field it acts on, joined into one control: one
/// border spans both, split between them, and is the focus ring while the
/// field has focus. The field takes the width the control is given beyond
/// the button's.
#[allow(dead_code)] // Unused since the review's Ref field became its base box.
pub fn joined_field(
    button: Stateful<Div>,
    state: &Entity<InputState>,
    window: &Window,
    cx: &App,
) -> Div {
    let typing = state.focus_handle(cx).is_focused(window);
    div()
        .flex()
        .items_center()
        .border_1()
        .border_color(cx.theme().input)
        .rounded(theme::CORNER_RADIUS)
        .when(typing, |this| this.focus_ring_style(window, cx))
        .child(button.flex_none().border_0().border_r_1().rounded_r_none())
        .child(
            div().flex_1().min_w_0().child(
                Input::new(state)
                    .bordered(false)
                    .px_1p5()
                    .py_0p5()
                    .h_auto()
                    .rounded_l_none(),
            ),
        )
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
        let field = Textarea::new(state)
            .xsmall()
            .text_sm()
            .px_0p5()
            .py_0p5()
            .h_auto();
        wheel_when_focused(state, TextareaState::input_bounds, field)
    }
    fn text(state: &Entity<Self>, cx: &App) -> SharedString {
        state.read(cx).value()
    }
    fn readonly_field(state: &Entity<Self>) -> AnyElement {
        let field = Textarea::new(state)
            .xsmall()
            .text_sm()
            .appearance(false)
            .h_auto()
            .readonly(true);
        wheel_when_focused(state, TextareaState::input_bounds, field)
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
        // A code editor keeps half its height empty below the last line to
        // scroll into, which in a box a line or three high scrolls the text
        // clean out of it.
        .scroll_beyond_last_line(Some(0))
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
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        note_if_focused(&self.state, EditorState::input_bounds, window, cx);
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

/// The text box that last had the keyboard, and how to find where it is: a
/// page that keeps the wheel from its fields lets the focused one have it,
/// so a box can be scrolled by clicking into it first. Written by the box
/// itself whenever it is drawn focused, and checked against the focus when
/// read, so a box that lost the keyboard is never taken for one that has
/// it. Its bounds are those of its last paint; one no longer drawn keeps
/// them, which at worst hands a spot of the page to a wheel that bubbles
/// back to the page anyway.
struct FocusedBox {
    focus: FocusHandle,
    bounds: Rc<dyn Fn(&App) -> Option<Bounds<Pixels>>>,
}

impl Global for FocusedBox {}

/// Whether `position` is over the text box that has the keyboard.
pub fn over_focused_box(position: Point<Pixels>, window: &Window, cx: &App) -> bool {
    let Some(FocusedBox { focus, bounds }) = cx.try_global::<FocusedBox>() else {
        return false;
    };
    focus.is_focused(window) && bounds(cx).is_some_and(|bounds| bounds.contains(&position))
}

/// Records `state` as the focused box, if it is; see [`FocusedBox`].
fn note_if_focused<S: Focusable>(
    state: &Entity<S>,
    bounds: fn(&S) -> Bounds<Pixels>,
    window: &Window,
    cx: &mut App,
) {
    let focus = state.focus_handle(cx);
    if !focus.is_focused(window) {
        return;
    }
    let state = state.downgrade();
    let bounds = Rc::new(move |cx: &App| state.upgrade().map(|state| bounds(state.read(cx))));
    cx.set_global(FocusedBox { focus, bounds });
}

/// `field`, noting `state` as the focused box while it is drawn focused.
fn wheel_when_focused<S: Focusable>(
    state: &Entity<S>,
    bounds: fn(&S) -> Bounds<Pixels>,
    field: impl IntoElement,
) -> AnyElement {
    NotesFocus {
        state: state.clone(),
        bounds,
        field: field.into_any_element(),
    }
    .into_any_element()
}

#[derive(IntoElement)]
struct NotesFocus<S: Focusable> {
    state: Entity<S>,
    bounds: fn(&S) -> Bounds<Pixels>,
    field: AnyElement,
}

impl<S: Focusable> RenderOnce for NotesFocus<S> {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        note_if_focused(&self.state, self.bounds, window, cx);
        self.field
    }
}

/// A plain button: bordered, greyed on hover.
pub fn button(id: impl Into<ElementId>) -> Stateful<Div> {
    control(id)
        .border_color(theme::border())
        .text_color(theme::fg())
        .hover(|s| s.bg(theme::hover_bg()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{
        AppContext as _, FocusHandle, Render, StatefulInteractiveElement as _, TestAppContext,
        VisualTestContext,
    };
    use std::cell::Cell;
    use std::rc::Rc;

    /// A field and a control after it, the way a form puts them.
    struct Form {
        field: FocusHandle,
        clicks: Rc<Cell<usize>>,
    }

    impl Render for Form {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let clicks = self.clicks.clone();
            div()
                .size_full()
                .child(
                    div()
                        .size_10()
                        .track_focus(&self.field.clone().tab_index(0).tab_stop(true)),
                )
                .child(
                    control("button")
                        .debug_selector(|| "button".into())
                        .size_10()
                        .on_click(move |_, _, _| clicks.set(clicks.get() + 1)),
                )
        }
    }

    fn form(cx: &mut TestAppContext) -> (FocusHandle, Rc<Cell<usize>>, &mut VisualTestContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            init_keys(cx);
        });
        let clicks = Rc::new(Cell::new(0));
        let field = cx.update(|cx| cx.focus_handle());
        let (_, cx) = cx.add_window_view({
            let (field, clicks) = (field.clone(), clicks.clone());
            move |window, cx| {
                let form = cx.new(|_| Form { field, clicks });
                gpui_component::Root::new(form, window, cx)
            }
        });
        cx.update(|window, cx| window.focus(&field, cx));
        cx.run_until_parked();
        (field, clicks, cx)
    }

    fn press(cx: &mut VisualTestContext, key: &'static str) {
        let Ok(keystroke) = gpui::Keystroke::parse(key) else {
            panic!("not a key: {key}");
        };
        cx.update(|window, cx| {
            window.dispatch_event(
                gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                    keystroke: keystroke.clone(),
                    is_held: false,
                    prefer_character_input: false,
                }),
                cx,
            );
            window.dispatch_event(
                gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke }),
                cx,
            );
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn tab_reaches_a_control_and_enter_or_space_presses_it(cx: &mut TestAppContext) {
        let (field, clicks, cx) = form(cx);
        press(cx, "tab");
        assert!(!cx.update(|window, _| field.is_focused(window)));
        press(cx, "enter");
        press(cx, "space");
        assert_eq!(clicks.get(), 2);
    }

    /// Picking a chip under a field must leave the keyboard in the field.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn clicking_a_control_leaves_the_keyboard_where_it_was(cx: &mut TestAppContext) {
        let (field, clicks, cx) = form(cx);
        let button = cx.debug_bounds("button").expect("drawn").center();
        cx.simulate_click(button, gpui::Modifiers::default());
        assert_eq!(clicks.get(), 1);
        assert!(cx.update(|window, _| field.is_focused(window)));
    }
}

/// A message in a box of its own colour, faint behind its text: what a view
/// has to say about itself or one of its fields. The one element for errors
/// and warnings, so they look alike and can all be copied. The caller adds
/// what acts on it, such as a × that closes it, as a further child.
pub fn note(id: impl Into<ElementId>, color: gpui::Hsla, text: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .items_start()
        .gap_1()
        .px_2()
        .py_1()
        .rounded(theme::CORNER_RADIUS)
        .border_1()
        .border_color(color.opacity(0.5))
        .bg(color.opacity(0.08))
        .text_sm()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_color(color)
                .child(selectable(id, text)),
        )
}

/// A [`note`] saying what went wrong.
pub fn error_note(id: impl Into<ElementId>, text: impl Into<SharedString>) -> Div {
    note(id, theme::error(), text)
}

/// A [`note`] saying what may go wrong.
pub fn warning_note(id: impl Into<ElementId>, text: impl Into<SharedString>) -> Div {
    note(id, theme::warn(), text)
}

/// Which way a [`chevron`] points.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chevron {
    Down,
    Right,
    Left,
    Up,
}

/// The arrow that folds, unfolds, shows or hides something, dim. An svg
/// takes no colour from what holds it: to follow a hover, give the holder a
/// `group` and the chevron a `group_hover`.
pub fn chevron(way: Chevron) -> gpui::Svg {
    gpui::svg()
        .path(match way {
            Chevron::Down => "icons/chevron-down.svg",
            Chevron::Right => "icons/chevron-right.svg",
            Chevron::Left => "icons/chevron-left.svg",
            Chevron::Up => "icons/chevron-up.svg",
        })
        .size_3()
        .flex_none()
        .text_color(theme::fg_dim())
}

/// A fold's [`chevron`]: down while open, right while folded.
pub fn fold_chevron(open: bool) -> gpui::Svg {
    chevron(if open { Chevron::Down } else { Chevron::Right })
}
