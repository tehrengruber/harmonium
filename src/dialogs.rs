//! The modal dialogs: each one is a gpui view that owns its state and renders
//! its own body.
//!
//! gpui-component's `Root` is the *only* owner of "a dialog is open" — its
//! dialog layer holds the sole strong handle to the open view, so there is no
//! second record anywhere that could fall out of sync with what is on screen.
//! The workspace hands a view to the layer, subscribes to the events it emits
//! (spawn / save / search / cancel), and does the work that touches app state
//! in those handlers; the dialog never reaches back into the workspace.

use std::path::PathBuf;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    div, px, relative, AnyElement, AnyView, App, AppContext as _, Context, Div, ElementId, Entity,
    EventEmitter, FocusHandle, Focusable as _, InteractiveElement as _, IntoElement, ParentElement,
    Pixels, Render, RenderOnce, ScrollHandle, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window,
};
use gpui_component::checkbox::Checkbox;
use gpui_component::combobox::{Combobox, ComboboxEvent, ComboboxState};
use gpui_component::input::{EditorState, InputEvent, InputState, TextareaState};
use gpui_component::scroll::{Scrollbar, ScrollbarAxis, ScrollbarMode};
use gpui_component::searchable_list::SearchableGroup;
use gpui_component::select::{SearchableVec, Select, SelectEvent, SelectItem, SelectState};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::WindowExt as _;

use crate::extension::{FormSection, ProvidedEnvironment};
use crate::paging::{PageDown, PageUp, Paged as _};
use crate::planner;
use crate::reorder::ReorderList;
use crate::state;
use crate::state::{
    AgentId, Env, EnvId, EnvPresetRecord, PresetId, PresetRecord, Runs, SettingsRecord,
    WorkspaceMode,
};
use crate::theme;
use crate::ui;

/// Rows the task field grows to before it scrolls instead. Without a cap a
/// long description pushes the Spawn button off the bottom of the window.
const MAX_TASK_ROWS: usize = 12;

/// Rows the task field has from the start: a task is usually more than one
/// line, and a box growing under the cursor makes the form below it jump.
const TASK_ROWS: usize = 5;

/// The fewest rows a growing field is ever given, for a window too short for
/// [`max_growth_rows`] to leave anything.
const MIN_GROWTH_ROWS: usize = 2;

/// Rows a preset's command grows to before it scrolls instead. A count
/// rather than a share of the window like the agent dialog's, because a
/// preset row is one of many stacked in a scrolling list: a field free to
/// take the whole window would push every other preset out of view.
const MAX_PRESET_COMMAND_ROWS: usize = 6;

/// How much of an environment's setup script is shown before it is folded
/// away: enough to recognise a `mkdir -p` at a glance, not enough for a long
/// one to push everything else off the card.
const SETUP_PREVIEW_LINES: usize = 3;

/// How far an unfolded setup script grows before it scrolls instead.
const MAX_SETUP_ROWS: usize = 16;

/// Rows a preset's environment *value* grows to. Shorter than a command's:
/// values are mostly a path or a word, and the few that are longer are worth
/// seeing wrapped rather than worth pushing the variables under them down.
const MAX_ENV_VALUE_ROWS: usize = 3;

/// How much of an environment row the name takes, leaving the rest to the
/// value. A share rather than a width, so it holds at every font size.
const ENV_NAME_SHARE: f32 = 0.3;

/// Variables one preset is assumed not to exceed, used only to pack a preset
/// row and a variable within it into the single number an element id holds.
/// Nothing enforces it; a preset with more would give two buttons one id,
/// and a thousand environment variables is not a thing that happens.
const MAX_ENV_ROWS: usize = 1000;

/// Everything the agent dialog draws that is not the command field: the
/// title, the name row, the hint under the command, the buttons and the gaps
/// between them. Only used to decide where the field stops growing, so a
/// rough figure is enough — [`dialog_body`] scrolls whatever this misjudges,
/// and the point of the cap is that in a window with room it never has to.
const AGENT_DIALOG_CHROME: Pixels = px(150.);

/// How much of a preset name a chip shows before eliding the rest.
const CHIP_LABEL_CHARS: usize = 40;

/// Key context of everything that is submitted as a whole: every dialog's
/// frame (see [`dialog_frame`]), the new-task page and the settings.
pub(crate) const FORM_CONTEXT: &str = "HarmoniumForm";

/// Key context of [`SettingsView`], besides [`FORM_CONTEXT`].
const SETTINGS_CONTEXT: &str = "Settings";

gpui::actions!(
    form,
    [
        Submit,
        /// Leave the settings as Cancel does.
        LeaveSettings,
    ]
);

/// Call after the component library's own `init`.
///
/// Ctrl-enter submits a form — spawns, saves — from wherever in it the
/// keyboard is, and enter never does: enter in a field is too easily pressed
/// to finish typing, and the form is not finished with it. One binding on
/// the form rather than a rule at each field, which is how it drifted.
///
/// A text field sees ctrl-enter first, being deeper; it does nothing with it
/// and passes it on, gpui-component treating it as a submit that belongs to
/// whatever holds the field. A one-line field passes enter on too, and the
/// dialog layer would take that as OK and close the dialog, dropping
/// everything typed — so enter is unbound here, above the fields and below
/// the layer.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        gpui::KeyBinding::new(crate::platform::keys::SUBMIT, Submit, Some(FORM_CONTEXT)),
        gpui::KeyBinding::new("enter", gpui::NoAction, Some(FORM_CONTEXT)),
        // Only reached when nothing focused inside the settings takes escape
        // first — an open dropdown closes before the settings do.
        gpui::KeyBinding::new("escape", LeaveSettings, Some(SETTINGS_CONTEXT)),
    ]);
}

/// The label column every settings row shares. One width, so a row holding
/// chips starts its controls in the same place as a row holding a field;
/// one size, so neither reads louder than the other. Without it the rows
/// drifted into three treatments — sized and aligned, sized only, aligned
/// only — and the dialog looked ragged down its left edge.
fn setting_label(text: impl Into<SharedString>) -> Div {
    div()
        .w_24()
        .flex_none()
        .text_color(theme::fg_dim())
        .text_xs()
        .child(text.into())
}

/// Where a row's controls start: past the label and the gap after it. For a
/// line under the controls that has no label of its own.
const FIELD_INDENT: gpui::Rems = gpui::Rems(6.5);

/// [`setting_label`] that explains itself on hover. A label names a control
/// in a word or two; what choosing it does is what the tooltip is for.
fn help_label(id: impl Into<ElementId>, text: &'static str, help: &'static str) -> Stateful<Div> {
    setting_label(text)
        .id(id)
        .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(help).build(window, cx))
}

/// A tooltip builder for a control that already has an id.
fn help(
    text: impl Into<SharedString>,
) -> impl Fn(&mut Window, &mut App) -> gpui::AnyView + 'static {
    let text = text.into();
    move |window, cx| gpui_component::tooltip::Tooltip::new(text.clone()).build(window, cx)
}

/// A small square control at the end of a row: the ones that add and remove
/// a line. `danger` colours the hover for a control that destroys something,
/// which is the difference between removing a variable and adding one.
fn row_button(id: impl Into<ElementId>, glyph: &'static str, danger: bool) -> Stateful<Div> {
    div()
        .id(id)
        .px_1()
        .flex_none()
        .rounded(theme::CORNER_RADIUS)
        .text_color(theme::fg_dim())
        .cursor_pointer()
        .hover(move |s| {
            s.bg(theme::selected_bg())
                .text_color(if danger { theme::error() } else { theme::fg() })
        })
        .child(glyph)
}

/// A [`row_button`] with a chevron: down to unfold what it folds, up to
/// fold it again.
fn chevron_button(id: impl Into<ElementId>, folded: bool) -> Stateful<Div> {
    let id = id.into();
    div()
        .id(id.clone())
        .group(SharedString::from(id.to_string()))
        .px_1()
        .py_0p5()
        .flex()
        .items_center()
        .flex_none()
        .rounded(theme::CORNER_RADIUS)
        .cursor_pointer()
        .hover(|s| s.bg(theme::selected_bg()))
        .child(
            ui::chevron(if folded {
                ui::Chevron::Down
            } else {
                ui::Chevron::Up
            })
            .group_hover(SharedString::from(id.to_string()), |s| {
                s.text_color(theme::fg())
            }),
        )
}

/// A field of an Env row, read-only for an environment harmonium provides.
fn env_field<S: ui::TextState>(state: &Entity<S>, read_only: bool) -> gpui::AnyElement {
    if read_only {
        ui::readonly_field(state)
    } else {
        ui::field(state)
    }
}

/// One text field, built the same way wherever a form needs one: a
/// placeholder and what it starts out holding. Neither it nor the boxes
/// below submit the form; see [`init`].
fn text_field<V: 'static>(
    placeholder: &'static str,
    value: &str,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Entity<InputState> {
    let value = value.to_string();
    cx.new(|cx| {
        let mut state = InputState::new(window, cx).placeholder(placeholder);
        if !value.is_empty() {
            state.set_value(value, window, cx);
        }
        state
    })
}

/// The same for a box of `rows` lines that wraps and grows with what is
/// typed.
fn text_area<V: 'static>(
    placeholder: impl Into<SharedString>,
    value: &str,
    rows: std::ops::RangeInclusive<usize>,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Entity<TextareaState> {
    let value = value.to_string();
    cx.new(|cx| {
        // soft_wrap is a multi-line input's default; set here so that
        // staying on is a decision and not an accident.
        let mut state = TextareaState::new(window, cx)
            .placeholder(placeholder)
            .auto_grow(*rows.start(), *rows.end())
            .soft_wrap(true);
        if !value.is_empty() {
            state.set_value(value, window, cx);
        }
        state
    })
}

/// [`text_area`] for bash — a command, a variable's value, a setup script —
/// highlighted as bash (see [`ui::shell_state`]). How far it grows is the
/// caller's to say again where it is drawn, with [`ui::shell_field`].
fn shell_area<V: 'static>(
    placeholder: &'static str,
    value: &str,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Entity<EditorState> {
    let value = value.to_string();
    cx.new(|cx| {
        let mut state = ui::shell_state(placeholder, window, cx);
        if !value.is_empty() {
            state.set_value(value, window, cx);
        }
        state
    })
}

/// The box a row's chips wrap in. Each row hands it to [`labelled`], so
/// chips that run onto another line stay to the right of the label.
fn chip_box() -> Div {
    div().flex().flex_wrap().items_center().gap_2()
}

/// A label with its controls beside it, wrapping in their own column: a row
/// that wrapped as a whole put its overflow under the label.
fn labelled(label: impl IntoElement, controls: Div) -> Div {
    div()
        .flex()
        .items_start()
        .gap_2()
        // Sized like a control, so the label is centred on the first line
        // of chips however many lines they take.
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .py_0p5()
                // Top and bottom only: at the sides it would push the
                // controls off the column every other row starts them in.
                .border_t_1()
                .border_b_1()
                .border_color(gpui::transparent_black())
                .line_height(theme::CONTROL_LINE_HEIGHT)
                .child(label),
        )
        .child(controls.flex_1().min_w_0())
}

/// One selector chip, styled the same in every dialog. Drawn on the shared
/// control metric (see [`crate::ui`]), so it is the same size as the field
/// above it and says what it is with colour alone.
fn chip(id: impl Into<ElementId>, selected: bool) -> Stateful<Div> {
    ui::control(id)
        .bg(if selected {
            theme::accent()
        } else {
            theme::raised()
        })
        .border_color(if selected {
            theme::accent()
        } else {
            theme::border()
        })
        .text_color(if selected {
            theme::on_accent()
        } else {
            theme::fg()
        })
        .hover(move |s| {
            if selected {
                s.opacity(0.85)
            } else {
                s.bg(theme::hover_bg())
            }
        })
}

/// How much of the window's height a dialog may cover. gpui-component drops
/// its shell a tenth of the window down (`Dialog`'s default `margin_top`,
/// dialog.rs:367), and this leaves about as much free underneath. Height and
/// width are separate numbers for that reason: a dialog as tall as it is
/// wide would start a tenth down and finish flush against the bottom edge.
const DIALOG_HEIGHT_FRACTION: f32 = 0.8;

/// How much of the window's width a dialog may cover. Nothing sits beside a
/// dialog, so this is only about leaving the panel edges visible.
pub const DIALOG_WIDTH_FRACTION: f32 = 0.9;

/// The narrowest a dialog's contents are laid out at. A label column and a
/// field beside it stop making sense below this, so rather than squeeze them
/// the frame scrolls sideways and the rows keep their shape. In rems, like
/// the per-dialog widths, so it tracks the font-size setting.
const MIN_DIALOG_CONTENT_WIDTH: f32 = 32.;

/// What the shell takes off a dialog's *width*: the same 24px padding as
/// above and below (`Edges::all`), plus its 1px border, and no slack. The
/// height can afford to guess a little low; this cannot. A floor even two
/// pixels over the content area is a scrollbar that never goes away, sitting
/// across the last row at every window size.
const DIALOG_SHELL_H_CHROME: Pixels = px(50.);

/// The floor for one dialog's rows. For a dialog asking for rems, capped by
/// what that dialog actually has room for, because a floor wider than the
/// dialog was ever meant to be would scroll it at every window size instead
/// of only the cramped ones.
fn min_content_width(width: DialogWidth, cx: &App) -> Pixels {
    let rems = match width {
        DialogWidth::Rems(rems) => rems,
        DialogWidth::Full => MIN_DIALOG_CONTENT_WIDTH,
    };
    let rem = f32::from(theme::rem_size(cx));
    let own = rem * rems - f32::from(DIALOG_SHELL_H_CHROME);
    px(own.min(rem * MIN_DIALOG_CONTENT_WIDTH))
}

/// What the shell adds around a dialog's own frame: 24px of padding above and
/// below (`Edges::all(px(24.))`, dialog.rs:373), its 1px border, and a little
/// slack. Subtracted here because the frame has to measure itself against the
/// *window*: nothing between the two ever passes a height down. The shell's
/// panel is a plain `v_flex` with no height and no maximum of its own
/// (dialog.rs:423-475), and gpui's `AnyView` contributes no layout node at all
/// — its `request_layout` returns the child's own layout id (view.rs:179) — so
/// a view that renders taller than the window simply hangs off the bottom of
/// it, which is exactly what the settings dialog used to do.
const DIALOG_SHELL_CHROME: Pixels = px(56.);

/// Smallest frame worth showing, for a window too short for the fraction
/// above to leave anything usable.
const MIN_DIALOG_HEIGHT: Pixels = px(160.);

/// The height the dialog shell is capped at, applied where a dialog is
/// presented. Each dialog's own [`dialog_frame`] already keeps itself below
/// this, so the cap only ever catches a body that measured itself wrong —
/// and then the shell's own scroll area takes over rather than the panel
/// growing off the screen.
pub fn max_shell_height(window: &Window) -> Pixels {
    (window.viewport_size().height * DIALOG_HEIGHT_FRACTION).max(MIN_DIALOG_HEIGHT)
}

/// How wide each dialog asks to be. One constant per dialog, read both where
/// it is presented and by its [`dialog_body`], so the two cannot disagree.
///
/// The forms — settings, spawn and agent — follow the window: their rows are a label
/// and a field that is better the longer it is, and a count of rems is a
/// different share of every window, about a fifth of a full-screen one. The
/// small ones ask for rems, so they grow with the text they hold rather than
/// with a window that has nothing more to put in them.
pub const CONFIRM_WIDTH: DialogWidth = DialogWidth::Rems(26.);
pub const NEW_AGENT_WIDTH: DialogWidth = DialogWidth::Full;
pub const AGENT_WIDTH: DialogWidth = DialogWidth::Full;
pub const SEARCH_WIDTH: DialogWidth = DialogWidth::Rems(28.75);
pub const SETTINGS_WIDTH: DialogWidth = DialogWidth::Full;

/// A dialog's width: what it asks for, capped so it never outgrows the
/// window — the same fraction its height is held to.
fn shell_width(rems: f32, window: &Window, cx: &App) -> Pixels {
    let wanted = f32::from(theme::rem_size(cx)) * rems;
    let cap = f32::from(window.viewport_size().width) * DIALOG_WIDTH_FRACTION;
    px(wanted.min(cap))
}

/// The width for a dialog that should follow the window rather than sit in the
/// middle of it — the forms, see [`NEW_AGENT_WIDTH`].
///
/// A fraction, not a count of rems: a fixed width is a different share of the
/// window at every size, and on a full-screen window the 38.75 rems settings
/// used to ask for came out at about a fifth of it. This is the same fraction
/// the height is held to, and doubles as the ceiling for every other dialog.
fn full_width(window: &Window) -> Pixels {
    px(f32::from(window.viewport_size().width) * DIALOG_WIDTH_FRACTION)
}

/// How far a field may grow with its content, in lines: what is left of the
/// frame once `chrome` — everything else the dialog draws — is taken out.
///
/// Derived from the window rather than fixed, because a fixed count is a
/// different share of every window: the twelve lines that leave room to spare
/// full-screen are more than a half-height window can show at all.
fn max_growth_rows(chrome: Pixels, window: &Window) -> usize {
    let frame = (max_shell_height(window) - DIALOG_SHELL_CHROME).max(MIN_DIALOG_HEIGHT);
    let lines = f32::from(frame - chrome) / f32::from(window.line_height());
    (lines as usize).max(MIN_GROWTH_ROWS)
}

/// A dialog's outer frame: a column no taller than the window can show, with
/// the title above and the buttons below whatever [`dialog_body`] holds. The
/// cap is what makes the body's `flex_1` mean something — an uncapped column
/// grows to its content and nothing ever scrolls.
///
/// Only the body scrolls: the title stays readable and the buttons stay where
/// they can be clicked.
fn dialog_frame(window: &Window) -> Div {
    div()
        .key_context(FORM_CONTEXT)
        .flex()
        .flex_col()
        .gap_2()
        .max_h((max_shell_height(window) - DIALOG_SHELL_CHROME).max(MIN_DIALOG_HEIGHT))
        .debug_selector(|| "dialog-frame".into())
}

/// The scrolling middle of a dialog: everything that may grow without bound —
/// a long task description, twenty presets, font size 24 — goes in here, so
/// the title and the buttons around it stay put.
///
/// `flex_1` alone would not scroll: a flex child's automatic minimum height is
/// its content, so it refuses to shrink below it however small the frame is.
/// `min_h_0` is what allows the box to be shorter than what's in it, which is
/// the point at which the overflow becomes scrollable.
///
/// An element of its own rather than a styled `div` because three nested
/// pieces have to cooperate, and a builder the callers add rows to can only
/// ever hand them the innermost one:
///
/// - a still outer box, which is what the scrollbars are measured and drawn
///   against. Inside the scroller they would be laid out in content space and
///   slide away with the rows they describe.
/// - the scroller, as wide as the dialog.
/// - the rows, held to [`min_content_width`]. This is what makes the scroller
///   have somewhere to scroll to: in a window too narrow for a label beside a
///   field, the rows keep their shape and the scroller moves instead.
#[derive(IntoElement)]
struct DialogBody {
    /// Names the scroller and, suffixed, its scrollbars — two separate bits
    /// of per-dialog state, so they must not share one id.
    id: &'static str,
    /// The width the dialog asked for, which caps the rows' minimum.
    width: DialogWidth,
    /// See [`DialogBody::wheel_scrolls_body`].
    wheel_scrolls_body: bool,
    /// The scroller's handle when the dialog needs it too; kept by the
    /// body itself otherwise.
    scroll: Option<ScrollHandle>,
    /// See [`DialogBody::unbounded`].
    unbounded: bool,
    children: Vec<AnyElement>,
}

fn dialog_body(id: &'static str, width: DialogWidth) -> DialogBody {
    DialogBody {
        id,
        width,
        wheel_scrolls_body: false,
        scroll: None,
        unbounded: false,
        children: Vec::new(),
    }
}

impl DialogBody {
    /// The wheel scrolls the body wherever the pointer is, never a field
    /// under it unless that field has the keyboard: in a page of fields, a
    /// wheel that a box took whenever it had more to show stopped the page
    /// under every long command. Clicking into a box is what asks for its
    /// own scroll.
    fn wheel_scrolls_body(mut self) -> Self {
        self.wheel_scrolls_body = true;
        self
    }

    fn track_scroll(mut self, scroll: &ScrollHandle) -> Self {
        self.scroll = Some(scroll.clone());
        self
    }

    /// As tall as its rows, with no scroller: for a form placed in a view
    /// that scrolls, where a second scroller inside it hid what did not fit.
    fn unbounded(mut self, unbounded: bool) -> Self {
        self.unbounded = unbounded;
        self
    }
}

/// Takes the wheel over `bounds` before anything inside them sees it, and
/// scrolls `scroll` as the scroller it tracks would have.
///
/// gpui only offers scroll listeners for the bubble phase, where the field
/// under the pointer comes first, so this listens for the capture phase
/// itself. Its hitbox lies under the body and blocks nothing; it is hovered
/// exactly when the body is, so a popover drawn over the body keeps its
/// wheel.
fn wheel_to_body(scroll: ScrollHandle) -> impl IntoElement {
    gpui::canvas(
        |bounds, window, _| window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal),
        move |_, hitbox, window, _| {
            let view = window.current_view();
            // Read where the body is drawn, as gpui's own scroller does: by
            // the time an event arrives there is no text style to read it in.
            let line_height = window.line_height();
            window.on_mouse_event(move |event: &gpui::ScrollEvent, phase, window, cx| {
                if phase != gpui::DispatchPhase::Capture
                    || !hitbox.should_handle_scroll(window)
                    || ui::over_focused_box(event.position, window, cx)
                {
                    return;
                }
                cx.stop_propagation();
                let mut delta = event.delta.pixel_delta(line_height);
                // One axis at a time, as the scroller itself does.
                if delta.x.abs() > delta.y.abs() {
                    delta.y = px(0.);
                } else {
                    delta.x = px(0.);
                }
                let old = scroll.offset();
                let max = scroll.max_offset();
                let new = gpui::point(
                    (old.x + delta.x).clamp(-max.x, px(0.)),
                    (old.y + delta.y).clamp(-max.y, px(0.)),
                );
                if new != old {
                    scroll.set_offset(new);
                    cx.notify(view);
                }
            });
        },
    )
    .absolute()
    .size_full()
}

impl ParentElement for DialogBody {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for DialogBody {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        if self.unbounded {
            return div()
                .flex()
                .flex_col()
                .gap_2()
                .min_w(min_content_width(self.width, cx))
                .children(self.children)
                .debug_selector(|| "dialog-body".into())
                .into_any_element();
        }
        // Keyed on the body's own id, so the offset survives a re-render and
        // each dialog scrolls separately.
        let scroll = self.scroll.unwrap_or_else(|| {
            window
                .use_keyed_state(ElementId::from(self.id), cx, |_, _| ScrollHandle::default())
                .read(cx)
                .clone()
        });
        // A focused field's ring is painted outside its border, where the
        // scrolling clips: the content gets room for it on every side, taken
        // back from the frame so the fields stay where they were.
        let ring_room = px(3.);
        // Page Up and Down, from a field in the body.
        crate::paging::pages(div(), scroll.clone(), window.current_view())
            .relative()
            .flex_1()
            .min_h_0()
            .m(-ring_room)
            .when(self.wheel_scrolls_body, |this| {
                this.child(wheel_to_body(scroll.clone()))
            })
            .child(
                div()
                    .id(self.id)
                    .size_full()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .track_scroll(&scroll)
                    .overflow_scroll()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .p(ring_room)
                            .min_w(min_content_width(self.width, cx))
                            .children(self.children)
                            .debug_selector(|| "dialog-body".into()),
                    ),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .child(
                        Scrollbar::new(&scroll)
                            .id(SharedString::from(format!("{}-scrollbar", self.id)))
                            .axis(ScrollbarAxis::Both)
                            // The theme's default fades the bar out when idle,
                            // which leaves a cramped dialog looking as though
                            // its fields were simply cut off. `Always` is only
                            // ever drawn for an axis that does overflow — an
                            // axis with room to spare is skipped — so this
                            // shows a bar exactly when there is more to reach.
                            .mode(ScrollbarMode::Always),
                    ),
            )
            .into_any_element()
    }
}

/// The Cancel/submit pair at the foot of a dialog. The handlers emit the
/// dialog's own events — what submitting *means* is the subscriber's business.
fn dialog_buttons<V: 'static>(
    submit_label: &'static str,
    cancel_label: &'static str,
    cx: &Context<V>,
    cancel: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    submit: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> impl IntoElement {
    dialog_buttons_focused(submit_label, cancel_label, None, None, cx, cancel, submit)
}

/// [`dialog_buttons`], with `leading` just left of them — what the dialog is
/// busy with, say.
fn dialog_buttons_with<V: 'static>(
    submit_label: &'static str,
    cancel_label: &'static str,
    leading: Option<gpui::AnyElement>,
    cx: &Context<V>,
    cancel: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    submit: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> impl IntoElement {
    dialog_buttons_focused(
        submit_label,
        cancel_label,
        None,
        leading,
        cx,
        cancel,
        submit,
    )
}

/// [`dialog_buttons`], with the submit button on `submit_focus`, so the
/// dialog can put the keyboard on it.
fn dialog_buttons_focused<V: 'static>(
    submit_label: &'static str,
    cancel_label: &'static str,
    submit_focus: Option<&FocusHandle>,
    leading: Option<gpui::AnyElement>,
    cx: &Context<V>,
    cancel: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    submit: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        // Wrapped for the same reason the chip rows are: a row justified to
        // the end overflows off the left of the panel, where the buttons
        // cannot be clicked.
        .flex_wrap()
        .gap_2()
        .justify_end()
        // Tagged so a test can assert the buttons are still on screen when
        // the body above them is far taller than the window.
        .debug_selector(|| "dialog-buttons".into())
        .children(leading)
        .child(
            // Wider than a chip — a button's label wants room around it —
            // but the same height, so the button row and the chip rows above
            // it are the same run of controls.
            ui::control("dialog-cancel")
                .debug_selector(|| "dialog-cancel".into())
                .px_3()
                .text_color(theme::fg_dim())
                .hover(|s| s.bg(theme::hover_bg()))
                .on_click(cx.listener(move |this, _, window, cx| cancel(this, window, cx)))
                .child(cancel_label),
        )
        .child(
            ui::control("dialog-submit")
                .debug_selector(|| "dialog-submit".into())
                .px_3()
                .bg(theme::accent())
                .border_color(theme::accent())
                .text_color(theme::on_accent())
                .hover(|s| s.opacity(0.9))
                .when_some(submit_focus, |s, focus| s.track_focus(focus))
                .on_click(cx.listener(move |this, _, window, cx| submit(this, window, cx)))
                .child(submit_label),
        )
}

/// How wide a dialog asks to be.
///
/// Carried as the request rather than as a measurement, because [`present`]
/// resolves it on every frame: a dialog that measured the window once would
/// keep the old window's width after a resize — and on a tiling compositor a
/// window changes size under a dialog all the time.
#[derive(Clone, Copy)]
pub enum DialogWidth {
    /// A width in rems, so it tracks the font-size setting. Still held under
    /// the window's share, which is what makes it a request.
    Rems(f32),
    /// As wide as the window allows.
    Full,
}

impl DialogWidth {
    fn resolve(self, window: &Window, cx: &App) -> Pixels {
        match self {
            Self::Rems(rems) => shell_width(rems, window, cx),
            Self::Full => full_width(window),
        }
    }
}

/// Hand a dialog to gpui-component's layer, which is the only owner of "a
/// dialog is open". Dialogs stack: this one is pushed on top of whatever was
/// already there, and closing it uncovers that again.
pub fn present<V: 'static>(
    view: impl Into<gpui::AnyView>,
    width: DialogWidth,
    window: &mut Window,
    cx: &mut Context<V>,
) {
    let view = view.into();
    window.open_dialog(cx, move |dialog, window, cx| {
        let max_width = full_width(window);
        let max_height = max_shell_height(window);
        dialog
            .w(width.resolve(window, cx))
            // Never wider than the window; a long preset name used to push
            // the buttons off the edge. `width` is already held to this, so
            // it only catches a caller that asked for more.
            .max_w(max_width)
            // Nor taller than it: gpui-component's shell has no maximum
            // height of its own, so without this the panel grows with its
            // content until the buttons are off the bottom of the screen.
            // Every dialog's frame already keeps itself under this cap (see
            // `dialog_frame`), which leaves this as the backstop — reached,
            // the shell scrolls its own contents.
            .max_h(max_height)
            .close_button(false)
            // Raised off the ground like every panel that sits on top of
            // another, rather than the library's own background, which is
            // the ground itself and left a dialog as black as the window
            // behind it.
            .bg(theme::raised())
            .child(view.clone())
    });
}

/// A dialog that knows which of its fields the keyboard belongs in.
pub trait FirstFocus {
    /// The field the keyboard belongs in when the dialog opens.
    fn first_focus(&self, cx: &App) -> FocusHandle;
}

/// [`present`] `dialog` and put the keyboard in its first field. After
/// presenting, never before: opening the dialog layer focuses the dialog
/// itself, which would take the keyboard off the field. Without this a
/// modal leaves focus in the terminal behind it, and typing goes into the
/// PTY.
pub fn present_focused<V: 'static, D: FirstFocus + Render>(
    dialog: &Entity<D>,
    width: DialogWidth,
    window: &mut Window,
    cx: &mut Context<V>,
) {
    let focus = dialog.read(cx).first_focus(cx);
    present(dialog.clone(), width, window, cx);
    window.focus(&focus, cx);
}

/// Put a yes/no in front of something that cannot be undone, and call
/// `answered` with what was said once the question is off the screen.
///
/// Stacked, so the panel that asked is still open underneath and gets the
/// keyboard back — which is what lets the settings dialog ask one of these
/// without losing everything typed into it. Escape dismisses it through the
/// layer without an answer, which is the same as saying no.
pub fn confirm<V: 'static>(
    question: impl Into<SharedString>,
    detail: Option<SharedString>,
    confirm_label: &'static str,
    checkbox: Option<&'static str>,
    answered: impl Fn(&mut V, ConfirmAnswer, &mut Window, &mut Context<V>) + 'static,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Entity<ConfirmDialog> {
    let dialog = cx.new(|cx| ConfirmDialog::new(question, detail, confirm_label, checkbox, cx));
    ask(dialog, answered, window, cx)
}

/// [`confirm`] with a third button, `alternative`, beside Cancel: Save,
/// Don't save, Cancel. The answer's `alternative` says it was pressed.
pub fn confirm_or<V: 'static>(
    question: impl Into<SharedString>,
    detail: Option<SharedString>,
    confirm_label: &'static str,
    alternative: &'static str,
    answered: impl Fn(&mut V, ConfirmAnswer, &mut Window, &mut Context<V>) + 'static,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Entity<ConfirmDialog> {
    let dialog = cx.new(|cx| {
        let mut dialog = ConfirmDialog::new(question, detail, confirm_label, None, cx);
        dialog.alternative = Some(alternative);
        dialog
    });
    ask(dialog, answered, window, cx)
}

fn ask<V: 'static>(
    dialog: Entity<ConfirmDialog>,
    answered: impl Fn(&mut V, ConfirmAnswer, &mut Window, &mut Context<V>) + 'static,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Entity<ConfirmDialog> {
    cx.subscribe_in(&dialog, window, move |this, dialog, event, window, cx| {
        // Read before the dialog is popped, and off the dialog rather than
        // the event: the tick is state it holds, not something the press
        // carries.
        let answer = dialog
            .read(cx)
            .answer(matches!(event, ConfirmEvent::Confirm));
        // Popped before the answer is acted on: the action may open a dialog
        // of its own, and may report a failure into the status line behind
        // this one.
        window.close_dialog(cx);
        answered(this, answer, window, cx);
    })
    .detach();
    present_focused(&dialog, CONFIRM_WIDTH, window, cx);
    dialog
}

// ---- New agent ----

/// Everything the spawn form says, read off it in one go when it is
/// submitted.
/// The environments offered to an agent following `preset`, each with its
/// index in `environments`: those valid for that preset (see
/// [`state::ValidFor`]), and whatever `attached` already holds, so nothing
/// ticked is ever hidden. `None` is an agent with a command of its own,
/// which is offered only what is valid everywhere.
fn offered_to_agent<'a>(
    environments: &'a [EnvPresetRecord],
    preset: Option<&PresetId>,
    presets: &[PresetRecord],
    attached: &[EnvId],
) -> Vec<(usize, &'a EnvPresetRecord)> {
    environments
        .iter()
        .enumerate()
        .filter(|(_, env)| {
            attached.contains(&env.id) || env.valid_for.allows_preset(preset, presets)
        })
        .collect()
}

/// The environments a form offers and the presets they are valid for,
/// read from where they are kept each time the form draws, so it shows them
/// as they are now: a draft stays open while the settings change.
pub struct Offered {
    read: Box<dyn Fn(&App) -> (Vec<EnvPresetRecord>, Vec<PresetRecord>)>,
    /// Redraws the form whenever what `read` reads changes.
    follow: Option<Box<dyn FnOnce(&mut Context<NewAgentForm>) -> Subscription>>,
}

impl Offered {
    /// Read off `source` by `read`.
    pub fn from<T: 'static>(
        source: &Entity<T>,
        read: impl Fn(&T, &App) -> (Vec<EnvPresetRecord>, Vec<PresetRecord>) + 'static,
    ) -> Self {
        let weak = source.downgrade();
        let source = source.clone();
        Self {
            read: Box::new(move |cx| {
                weak.upgrade()
                    .map(|source| read(source.read(cx), cx))
                    .unwrap_or_default()
            }),
            follow: Some(Box::new(move |cx| {
                cx.observe(&source, |_, _, cx| cx.notify())
            })),
        }
    }

    /// Always the same, for a form nothing else changes.
    #[cfg(test)]
    pub fn fixed(environments: Vec<EnvPresetRecord>, presets: Vec<PresetRecord>) -> Self {
        Self {
            read: Box::new(move |_| (environments.clone(), presets.clone())),
            follow: None,
        }
    }

    fn read(&self, cx: &App) -> (Vec<EnvPresetRecord>, Vec<PresetRecord>) {
        (self.read)(cx)
    }
}

pub struct SpawnForm {
    /// The id to spawn the agent with: see [`NewAgentForm::agent`].
    pub agent: AgentId,
    pub project_path: PathBuf,
    pub task: String,
    /// Group the new agent lands in, by id.
    pub group: Option<crate::state::GroupId>,
    /// The preset picked — remembered for the next form whether or not the
    /// task was customized away from it.
    pub picked: Option<PresetId>,
    pub workspace_mode: WorkspaceMode,
    pub base_branch: Option<String>,
    pub fetch: bool,
    /// The remote fetched, and the one the base branch is measured against;
    /// `None` when the repository has none.
    pub remote: Option<String>,
    pub fast_forward: bool,
    /// Go on from a base behind the remote: the user pressed Ignore.
    pub allow_behind: bool,
    pub runs: Runs,
    pub env_presets: Vec<EnvId>,
    /// What extensions' sections save, once the agent is spawned.
    pub section_saves: Vec<std::rc::Rc<dyn Fn(&state::AgentId, &mut App)>>,
}

/// Extensions' sections of a form, each beside its title like the form's
/// own fields.
fn render_sections(sections: &[FormSection]) -> impl Iterator<Item = gpui::AnyElement> + '_ {
    sections.iter().map(|section| {
        div()
            .flex()
            .items_start()
            .gap_2()
            .child(setting_label(section.title.clone()).pt_0p5())
            .child(div().flex_1().min_w_0().child(section.view.clone()))
            .into_any_element()
    })
}

pub enum NewAgentEvent {
    /// Spawn the task described in the input — the button, or ctrl-enter.
    Spawn,
    Cancel,
}

/// Task entry for spawning an agent into a project (and optionally a group).
pub struct NewAgentForm {
    /// The id the agent is spawned with, known from the start so the form's
    /// sections can refer to it.
    pub agent: AgentId,
    pub project_path: PathBuf,
    /// Group the new agent lands in, by id, when the spawn was started from
    /// a group header rather than the project row.
    pub group: Option<crate::state::GroupId>,
    pub input: Entity<TextareaState>,
    pub planning: bool,
    /// Index into the settings' preset list, not into the chips: templates
    /// are left out of the row, so the two do not line up. `None` when there
    /// is nothing to pick, which spawns the default agent.
    pub preset: Option<usize>,
    pub workspace_mode: WorkspaceMode,
    /// Branch the new worktree forks from; empty leaves it to the planner.
    base_branch: Entity<InputState>,
    /// Fetch [`Self::remote`] before planning, so the base branch is
    /// measured against a current remote rather than whenever it was last
    /// fetched. On every time the dialog opens, like the workspace mode: it
    /// is about the task being spawned, not a preference.
    pub fetch: bool,
    /// Fast-forward a base branch behind [`Self::remote`] before cutting
    /// the worktree from it. Off every time the dialog opens: it moves a
    /// branch, and a checkout with it, that may not be this task's.
    pub fast_forward: bool,
    /// The last error was a base behind the remote, which Ignore gets past.
    ignorable: bool,
    /// Set by Ignore for the spawn it starts, and spent by it.
    allow_behind: bool,
    /// The project's remotes, read when the form opens.
    remotes: Vec<String>,
    /// Which of them is fetched and measured against: `origin` by default,
    /// for the same reason the box is on by default.
    remote: Option<String>,
    /// Picks [`Self::remote`] when there is more than one to pick from.
    remote_select: Entity<RemoteSelect>,
    pub error: Option<String>,
    /// The presets that can actually be spawned, each with its index in the
    /// settings list and already flattened. Snapshotted at open: presets
    /// only change through the settings dialog, which can't be open at the
    /// same time as this one.
    selectable_presets: Vec<(usize, state::Resolved)>,
    /// Whether this task gets a command and environment of its own instead
    /// of running the picked preset. Off while a preset is picked: the form
    /// then shows only the preset and the environments to tick, and the
    /// agent follows the preset from then on. Customize turns it on.
    pub customized: bool,
    /// The picked preset's command, for this one task once it is customized.
    /// Prefilled from the preset and editable, because a task often needs
    /// one more mount or one more flag and that is not a reason to edit the
    /// preset itself.
    command: Entity<EditorState>,
    /// Likewise its environment.
    env: Entity<EnvEditor>,
    /// Named environments on offer, with every preset, templates included,
    /// to tell which are valid for the one picked through what it extends.
    offered: Offered,
    /// Which of the environments this task takes.
    attached: Vec<EnvId>,
    /// Replaces the title, for a form opened on someone else's behalf.
    heading: Option<String>,
    /// Where the form is drawn.
    pub placement: Placement,
    /// What extensions add to the form.
    pub sections: Vec<FormSection>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<NewAgentEvent> for NewAgentForm {}

/// Where a [`NewAgentForm`] is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// A dialog's content.
    Dialog,
    /// A page of the main pane: a draft in the sidebar.
    Page,
    /// Laid out as the page is, in a view that scrolls it with what else it
    /// shows: an agent's request in the messages tab.
    Card,
}

impl NewAgentForm {
    /// `offered` are the environments to tick, which may be more than the
    /// settings' own; `last_used` is the preset the project's last task ran.
    pub fn new(
        project_path: PathBuf,
        group: Option<String>,
        last_used: Option<&PresetId>,
        settings: &SettingsRecord,
        mut offered: Offered,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions: Vec<Subscription> = offered
            .follow
            .take()
            .map(|follow| follow(cx))
            .into_iter()
            .collect();
        let input = text_area(
            crate::platform::keys::label("Describe the task… (secondary-enter to spawn)"),
            "",
            TASK_ROWS..=MAX_TASK_ROWS,
            window,
            cx,
        );
        let selectable_presets: Vec<(usize, state::Resolved)> = settings
            .presets
            .iter()
            .enumerate()
            .filter(|(_, preset)| !preset.template)
            .map(|(index, preset)| (index, preset.resolved(&settings.presets)))
            .collect();
        // The default preset, else the one this project last used — each
        // unless it has since become a template, gone away or been marked
        // never to be preselected — else the first one that may be. With
        // none, the form opens on a command of its own rather than on a
        // preset nobody chose.
        let preselectable = |index: &usize| !settings.presets[*index].never_default;
        let spawnable = |id: Option<&PresetId>| {
            id.and_then(|id| {
                selectable_presets
                    .iter()
                    .find(|(index, preset)| preset.id == *id && preselectable(index))
            })
        };
        let preset = spawnable(settings.default_preset.as_ref())
            .or_else(|| spawnable(last_used))
            .or_else(|| {
                selectable_presets
                    .iter()
                    .find(|(index, _)| preselectable(index))
            })
            .map(|(index, _)| *index);
        let picked = preset.and_then(|index| {
            selectable_presets
                .iter()
                .find(|(at, _)| *at == index)
                .map(|(_, preset)| preset)
        });
        let command = shell_area(
            "Command — the task is appended",
            picked.map_or(state::default_agent().command, |preset| {
                preset.command.as_str()
            }),
            window,
            cx,
        );
        let base_branch = text_field("Picked by the planner", "", window, cx);
        let env = cx.new(|cx| {
            EnvEditor::new(
                "Env",
                &picked
                    .map(|preset| state::chain_vars(&preset.env))
                    .unwrap_or_default(),
                window,
                cx,
            )
            .with_help("Variables given to this agent, its resumes and its shell tabs.")
        });
        let attached = picked
            .map(|preset| preset.env_presets.clone())
            .unwrap_or_default();
        let customized = picked.is_none();
        let remotes = crate::git::remotes(&project_path);
        let remote = crate::git::default_remote(&remotes).map(str::to_string);
        let remote_select = cx.new(|cx| {
            let mut select =
                RemoteSelect::new(SearchableVec::new(remotes.clone()), None, window, cx);
            if let Some(remote) = &remote {
                select.set_selected_value(remote, window, cx);
            }
            select
        });
        subscriptions.push(cx.subscribe(
            &remote_select,
            |this: &mut Self, _, event: &SelectEvent<SearchableVec<String>>, cx| {
                let SelectEvent::Confirm(remote) = event;
                if remote.is_some() {
                    this.remote = remote.clone();
                    cx.notify();
                }
            },
        ));
        Self {
            agent: crate::state::new_agent_id(),
            remote_select,
            remotes,
            remote,
            project_path,
            group,
            input,
            planning: false,
            fetch: true,
            fast_forward: false,
            ignorable: false,
            allow_behind: false,
            selectable_presets,
            // With nothing to pick there is nothing to follow, and the
            // command field is the only way to say what runs.
            customized,
            command,
            env,
            offered,
            attached,
            heading: None,
            placement: Placement::Dialog,
            sections: Vec::new(),
            preset,
            // Always Auto, never the last choice: forcing a workspace is a
            // decision about *one* task, and inheriting it silently would put
            // the next task somewhere it wasn't meant to go.
            workspace_mode: WorkspaceMode::Auto,
            base_branch,
            error: None,
            _subscriptions: subscriptions,
        }
    }

    /// Open on a task already described and on what it runs: the preset
    /// the request names, linked as a picked chip would be, or — when it
    /// names none that can be spawned — a command already chosen, with no
    /// chip picked; picking one replaces the command as usual.
    pub fn prefill(
        &mut self,
        request: &crate::extension::SpawnRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace_mode = request.workspace;
        self.heading = request.heading.clone();
        self.base_branch.update(cx, |state, cx| {
            state.set_value(request.base_branch.clone(), window, cx)
        });
        self.input.update(cx, |state, cx| {
            state.set_value(request.task.clone(), window, cx)
        });
        let linked = request.preset.as_ref().and_then(|id| {
            self.selectable_presets
                .iter()
                .find(|(_, preset)| preset.id == *id)
                .map(|(index, _)| *index)
        });
        if let Some(index) = linked {
            self.pick_preset(index, window, cx);
            self.attached = request.env_presets.clone();
            return;
        }
        self.preset = None;
        self.customized = true;
        self.attached = request.env_presets.clone();
        self.command.update(cx, |state, cx| {
            state.set_value(request.command.clone(), window, cx)
        });
        self.env.update(cx, |editor, cx| {
            editor.set_value(request.env.vars(), window, cx)
        });
        cx.notify();
    }

    /// Choose a preset for the task to run, and fill the command and
    /// environment from it for if it is customized.
    ///
    /// Picking goes back to running the preset, customized or not: the chips
    /// are the choice of what to start from, so picking one has to mean that
    /// one. Anything typed was for the preset that was picked before.
    pub(crate) fn pick_preset(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.preset = Some(index);
        self.customized = false;
        let Some((_, preset)) = self
            .selectable_presets
            .iter()
            .find(|(at, _)| *at == index)
            .map(|(at, preset)| (*at, preset.clone()))
        else {
            return;
        };
        self.command
            .update(cx, |state, cx| state.set_value(preset.command, window, cx));
        self.env.update(cx, |editor, cx| {
            editor.set_value(&state::chain_vars(&preset.env), window, cx)
        });
        self.attached = preset.env_presets;
        cx.notify();
    }

    /// The named environments this task takes, as chips that toggle — the
    /// same set the agent dialog offers, so a task can be given one without
    /// being edited again after it starts.
    ///
    /// Valid for the picked preset even once customized: the command is
    /// still that preset's, edited.
    fn render_env_presets(&self, cx: &Context<Self>) -> Option<gpui::AnyElement> {
        let picked = self.picked().map(|preset| &preset.id);
        let (environments, presets) = self.offered.read(cx);
        let offered = offered_to_agent(&environments, picked, &presets, &self.attached);
        if offered.is_empty() {
            return None;
        }
        let mut row = chip_box();
        for (index, preset) in offered {
            let id = preset.id.clone();
            let on = self.attached.contains(&id);
            row = row.child(
                chip(("new-agent-env-preset", index), on)
                    .debug_selector({
                        let id = id.clone();
                        move || format!("environment:{id}")
                    })
                    .max_w_full()
                    .truncate()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(at) = this.attached.iter().position(|held| *held == id) {
                            this.attached.remove(at);
                        } else {
                            this.attached.push(id.clone());
                        }
                        cx.notify();
                    }))
                    .child(crate::text::ellipsize(&preset.name, CHIP_LABEL_CHARS)),
            );
        }
        Some(
            labelled(
                help_label(
                    "new-agent-extends-label",
                    "Extends",
                    "Named environments (Settings, Agents) this agent is given, ahead of \
                     its own variables. Click one to add or remove it.",
                ),
                row,
            )
            .into_any_element(),
        )
    }

    /// Whether to fetch first, and from which remote, so a fork's
    /// `upstream` is as easy to pick as `origin`.
    fn render_fetch(&self, cx: &Context<Self>) -> gpui::AnyElement {
        let mut row = div().flex().flex_wrap().items_center().gap_2().child(
            Checkbox::new("new-agent-fetch")
                .small()
                .checked(self.fetch && self.remote.is_some())
                .disabled(self.remote.is_none())
                // With one remote there is nothing to pick, so it is named
                // here instead of shown as a lone chip.
                .label(match (&self.remote, self.remotes.len()) {
                    (None, _) => SharedString::from("Fetch first — the repository has no remotes"),
                    (Some(remote), 1) => format!("Fetch {remote} first").into(),
                    (Some(_), _) => "Fetch first from".into(),
                })
                .tooltip(
                    "Run git fetch on the remote picked here before planning, so the \
                     base branch is measured against it as it is now.",
                )
                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                    this.fetch = *checked;
                    cx.notify();
                })),
        );
        if self.remotes.len() > 1 {
            row = row.child(
                div()
                    .w(px(REMOTE_SELECT_WIDTH))
                    .child(Select::new(&self.remote_select).small().cleanable(false)),
            );
        }
        row = row.child(
            Checkbox::new("new-agent-fast-forward")
                .small()
                .checked(self.fast_forward && self.remote.is_some())
                .disabled(self.remote.is_none())
                .label("Fast-forward base branch")
                .tooltip(
                    "If the base branch is behind the remote, fast-forward it before \
                     the new branch is created from it. Where the base branch is \
                     checked out, its files are updated too.",
                )
                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                    this.fast_forward = *checked;
                    cx.notify();
                })),
        );
        row.into_any_element()
    }

    /// Give this task a command and environment of its own, starting from
    /// what the picked preset resolves to — which the fields already hold.
    pub(crate) fn customize(&mut self, cx: &mut Context<Self>) {
        self.customized = true;
        cx.notify();
    }

    /// Planning has started: the form waits, and an earlier error is gone.
    pub fn set_planning(&mut self, cx: &mut Context<Self>) {
        self.planning = true;
        self.error = None;
        self.ignorable = false;
        self.allow_behind = false;
        cx.notify();
    }

    /// Planning failed: the form is back for another try, saying why, and
    /// offering to go on anyway where that is the user's call.
    pub fn fail(&mut self, message: String, ignorable: bool, cx: &mut Context<Self>) {
        self.planning = false;
        self.error = Some(message);
        self.ignorable = ignorable;
        cx.notify();
    }

    /// The preset picked, flattened, if there is one.
    fn picked(&self) -> Option<&state::Resolved> {
        let index = self.preset?;
        self.selectable_presets
            .iter()
            .find(|(at, _)| *at == index)
            .map(|(_, preset)| preset)
    }

    /// What the task about to be spawned runs, and the environments it
    /// extends. A customized command left empty runs what the picked preset
    /// would have, and without one the built-in default; an empty
    /// environment is no environment.
    pub fn overrides(&self, cx: &App) -> (Runs, Vec<EnvId>) {
        let runs = match self.picked().filter(|_| !self.customized) {
            Some(preset) => Runs::Preset(preset.id.clone()),
            None => {
                let command = self.command.read(cx).value().trim().to_string();
                let command = match self.picked() {
                    Some(preset) if command.is_empty() => preset.command.clone(),
                    _ => state::or_default_command(&command),
                };
                // Customized from the picked preset, so most likely still
                // the CLI it runs, which takes its task the way it does.
                let (cli, setup) = self
                    .picked()
                    .map(|preset| (preset.cli.clone(), preset.setup.clone()))
                    .unwrap_or_default();
                Runs::Own {
                    command,
                    env: self.env.read(cx).value(cx),
                    cli,
                    setup,
                }
            }
        };
        (runs, self.attached.clone())
    }

    /// The form as it stands, for spawning.
    pub fn form(&self, cx: &App) -> SpawnForm {
        let (runs, env_presets) = self.overrides(cx);
        SpawnForm {
            agent: self.agent.clone(),
            project_path: self.project_path.clone(),
            task: self.task(cx),
            group: self.group.clone(),
            picked: self.picked().map(|preset| preset.id.clone()),
            workspace_mode: self.workspace_mode,
            base_branch: self.base_branch(cx),
            fetch: self.fetch,
            remote: self.remote.clone(),
            fast_forward: self.fast_forward,
            allow_behind: self.allow_behind,
            runs,
            env_presets,
            section_saves: self
                .sections
                .iter()
                .map(|section| section.save.clone())
                .collect(),
        }
    }

    /// The branch to fork from, if one is given. Never in the repository
    /// root, which has no branch of its own to fork — the field is greyed
    /// out there, and what it still holds does not apply.
    pub fn base_branch(&self, cx: &App) -> Option<String> {
        let branch = ui::text(&self.base_branch, cx);
        (!branch.is_empty() && self.workspace_mode != WorkspaceMode::RepoRoot).then_some(branch)
    }

    pub fn task(&self, cx: &App) -> String {
        self.input.read(cx).value().trim().to_string()
    }
}

impl FirstFocus for NewAgentForm {
    /// The field the keyboard belongs in when the dialog opens.
    fn first_focus(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl Render for NewAgentForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut panel = dialog_body("new-agent-body", NEW_AGENT_WIDTH)
            .unbounded(self.placement == Placement::Card)
            .child(ui::field(&self.input));

        // Preset selector.
        // Same gap the settings dialog sets between a label and its chips,
        // so a chip row reads the same wherever it appears.
        let mut chips = chip_box();
        for (index, preset) in self.selectable_presets.iter().map(|(i, p)| (*i, p)) {
            chips = chips.child(
                chip(("preset-chip", index), Some(index) == self.preset)
                    // Long preset names must not widen the dialog.
                    .max_w_full()
                    .truncate()
                    .tooltip(help(preset.command.clone()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.pick_preset(index, window, cx);
                    }))
                    .child(SharedString::from(crate::text::ellipsize(
                        &preset.name,
                        CHIP_LABEL_CHARS,
                    ))),
            );
        }
        if !self.customized {
            chips = chips.child(
                customize_button("new-agent-customize")
                    .tooltip(help(
                        "Give this task a command and environment of its own, starting \
                         from the preset's. It no longer follows the preset.",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.customize(cx))),
            );
        }
        panel = panel.child(labelled(
            help_label(
                "new-agent-preset-label",
                "Preset",
                "What the agent runs. It follows the preset: a change to it in Settings \
                 reaches the agent on its next start.",
            ),
            chips,
        ));
        if self.customized {
            panel = panel
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap_2()
                        .child(
                            help_label(
                                "new-agent-command-label",
                                "Command",
                                "What this task runs, as bash. The task description is \
                                 appended to it. Empty runs the picked preset's command.",
                            )
                            .pt_0p5(),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(ui::shell_field(&self.command, MAX_TASK_ROWS)),
                        ),
                )
                .children(self.render_env_presets(cx))
                .child(self.env.clone());
        } else {
            panel = panel.children(self.render_env_presets(cx));
        }

        panel = panel.children(render_sections(&self.sections));

        // Workspace selector. The task description still names the agent in
        // every mode; this only picks where it works.
        let mut modes = chip_box();
        for (index, mode) in WorkspaceMode::ALL.into_iter().enumerate() {
            let about = match mode {
                WorkspaceMode::Auto => {
                    "The planner decides from the task: a new worktree, or the \
                     repository's own checkout."
                }
                WorkspaceMode::NewWorktree => {
                    "A git worktree on a branch of its own, apart from every other agent."
                }
                WorkspaceMode::RepoRoot => {
                    "The project's own checkout, on whatever branch it has checked out."
                }
            };
            modes = modes.child(
                chip(("workspace-mode-chip", index), mode == self.workspace_mode)
                    .tooltip(help(about))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.workspace_mode = mode;
                        cx.notify();
                    }))
                    .child(mode.label()),
            );
        }
        panel = panel.child(labelled(
            help_label(
                "new-agent-workspace-label",
                "Workspace",
                "Where the agent works. Its name comes from the task in every mode.",
            ),
            modes,
        ));
        panel = panel.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(help_label(
                    "new-agent-base-branch-label",
                    "Base branch",
                    "The branch a new worktree forks from. Empty leaves it to the planner. \
                     A remote branch, like origin/main, forks from it as fetched, \
                     with no check that a local branch is behind. Not used in the repository root, which has no branch of its own to fork.",
                ))
                .child(div().flex_1().min_w_0().child(
                    if self.workspace_mode == WorkspaceMode::RepoRoot {
                        ui::disabled_field(&self.base_branch)
                    } else {
                        ui::field(&self.base_branch)
                    },
                )),
        );
        panel = panel.child(self.render_fetch(cx));
        if let Some(error) = &self.error {
            // Not closable: it says why the last try failed, until the next.
            let note = ui::error_note("new-agent-error", error.clone())
                .debug_selector(|| "new-agent-error".into());
            panel = panel.child(if self.ignorable {
                note.child(
                    ui::button("new-agent-ignore")
                        .px_3()
                        .tooltip(help(
                            "Spawn anyway: the new branch starts from the local base \
                             branch, without the commits it is missing.",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.allow_behind = true;
                            cx.emit(NewAgentEvent::Spawn);
                        }))
                        .child("Ignore"),
                )
            } else {
                note
            });
        }

        // Title above, buttons below, the fields between them scrolling: the
        // task field alone grows to twelve rows, and at a large font size
        // that is more than a short window has.
        let frame = match self.placement {
            // A page of its own, laid out like a page of the settings: the
            // same padding, the title at the same size. Where it spawns is
            // the sidebar entry's place, so the title does not repeat it.
            Placement::Page => div()
                .key_context(FORM_CONTEXT)
                .flex()
                .flex_col()
                .gap_2()
                .size_full()
                .p_4()
                .debug_selector(|| "new-agent-page".into())
                .child(div().text_lg().text_color(theme::fg()).child("New task")),
            // The page as tall as it is, in the card that pads it, under the
            // title saying who asks.
            Placement::Card => div()
                .key_context(FORM_CONTEXT)
                .flex()
                .flex_col()
                .gap_2()
                .debug_selector(|| "new-agent-card".into())
                .child(
                    div()
                        .text_lg()
                        .text_color(theme::fg())
                        .child(ui::selectable(
                            "new-agent-heading",
                            self.heading.clone().unwrap_or_else(|| "New task".into()),
                        )),
                ),
            Placement::Dialog => dialog_frame(window).child(
                div().text_color(theme::fg()).child(ui::selectable(
                    "new-agent-heading",
                    self.heading
                        .clone()
                        .unwrap_or_else(|| "New agent — describe the task".into()),
                )),
            ),
        };
        let frame = frame
            .on_action(cx.listener(|_, _: &Submit, _, cx| cx.emit(NewAgentEvent::Spawn)))
            .child(panel);

        frame.child(dialog_buttons_with(
            "Spawn",
            if self.placement == Placement::Page {
                "Discard"
            } else {
                "Cancel"
            },
            // Beside the buttons rather than in their place, so the form
            // can still be discarded while the planner runs.
            self.planning.then(|| {
                div()
                    .text_color(theme::warn())
                    .text_sm()
                    .child("Planning workspace with LLM…")
                    .into_any_element()
            }),
            cx,
            |_, _, cx| cx.emit(NewAgentEvent::Cancel),
            |_, _, cx| cx.emit(NewAgentEvent::Spawn),
        ))
    }
}

/// The button that shows what an agent would start, resolved. Offered
/// wherever a command is edited, because the fields show what was typed and
/// this shows what it becomes — the two differ by every variable in them.
fn resolved_button(id: &'static str) -> Stateful<Div> {
    ui::control(id)
        .flex_none()
        .px_3()
        .border_color(theme::border())
        .text_color(theme::fg())
        .hover(|s| s.bg(theme::hover_bg()))
        .debug_selector(move || id.to_string())
        .tooltip(|window, cx| {
            gpui_component::tooltip::Tooltip::new(
                "What this agent starts: the command as it will be spawned, \
                 every variable resolved, and the setup scripts, which are \
                 listed and not run. Resolving runs the `$(…)` in a value, \
                 as starting does — so a secret one fetches is shown here.",
            )
            .build(window, cx)
        })
        .child("Show resolved")
}

/// The button that turns following a preset into a command and environment
/// of the agent's own. Shared by the spawn form and the agent dialog, so the
/// one way out of a preset looks the same in both.
fn customize_button(id: &'static str) -> Stateful<Div> {
    ui::control(id)
        .flex_none()
        .px_3()
        .border_color(theme::border())
        .text_color(theme::fg())
        .hover(|s| s.bg(theme::hover_bg()))
        .debug_selector(move || id.to_string())
        .child("Customize")
}

// ---- Terminal search ----

pub enum AgentEvent {
    Save,
    Cancel,
    /// Show what this agent would actually start: see [`ResolvedDialog`].
    ShowResolved,
}

/// What the agent dialog edits, read out of its fields on save.
pub struct AgentValues {
    pub name: String,
    /// What the agent runs as the dialog leaves it.
    pub runs: Runs,
    /// The environments it is given.
    pub env_presets: Vec<EnvId>,
}

/// One entry in the agent dialog's preset dropdown. The value is the entry's
/// own position, so the command and environment it stands for are looked up
/// from one list rather than carried through the select.
#[derive(Clone)]
struct PresetOption {
    label: SharedString,
    row: usize,
}

impl SelectItem for PresetOption {
    type Value = usize;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.row
    }
}

type PresetSelect = SelectState<SearchableVec<PresetOption>>;

type RemoteSelect = SelectState<SearchableVec<String>>;

/// Wide enough for the usual remote names; a longer one is cut short in
/// the box but shown whole in the list.
const REMOTE_SELECT_WIDTH: f32 = 180.;

/// Editing one agent: what it is called, and what it runs.
///
/// An agent either follows a preset — the dialog then shows which, and the
/// environments it extends, and nothing else, because the command is the
/// preset's and is edited there — or has a command and environment of its
/// own, shown as fields. Customize turns the first into the second, starting
/// from what the preset resolves to now; Use turns the second back into the
/// first.
pub struct AgentDialog {
    name: Entity<InputState>,
    command: Entity<EditorState>,
    /// How far the command grows. Measured once, when the dialog opens: a
    /// window resized under an open dialog leaves the cap behind, and the
    /// body's scroll is what catches that.
    command_rows: usize,
    /// Picks a preset: for an agent that follows one, the one it follows;
    /// for one with its own command, the one Use links it to.
    preset: Entity<PresetSelect>,
    /// The presets the dropdown offers, already flattened — what running
    /// each would start. Templates are left out: a fragment is not something
    /// to run. Indexed by a `PresetOption`'s row.
    presets: Vec<state::Resolved>,
    picked: Option<usize>,
    /// The preset the agent follows; `None` while it has its own command.
    /// May be one that no longer exists, which is shown as such rather than
    /// quietly swapped for another.
    linked: Option<PresetId>,
    /// The agent's own environment, for when it has its own command. Shown
    /// because it is half of what a command means: the remote presets put
    /// the host in here and reference it from the command line.
    env: Entity<EnvEditor>,
    /// How the agent's own command takes its task and resume flag: the
    /// preset's it was customized away from. Not shown — it goes with the
    /// command, which is edited, not with anything to edit here.
    cli: state::AgentCli,
    /// Its setup, carried along like `cli`; see [`state::AgentRecord::setup`].
    setup: String,
    /// The named environments on offer, snapshotted when the dialog opened.
    env_presets: Vec<EnvPresetRecord>,
    /// The whole saved preset list, templates included, to tell which of
    /// them are valid for the preset the agent follows.
    all_presets: Vec<PresetRecord>,
    /// Which of them this agent is given. Ids, not indices: these outlive
    /// the dialog in the record, and a preset list that changes underneath
    /// would leave an index pointing at the wrong one.
    attached: Vec<EnvId>,
    /// What extensions add to the dialog.
    pub sections: Vec<FormSection>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<AgentEvent> for AgentDialog {}

impl AgentDialog {
    /// Empty; the caller fills it with [`Self::set_values`]. `presets` is the
    /// whole saved list — templates included, since a spawnable preset may
    /// extend one — and is flattened here, once, so the dropdown offers what
    /// running each would actually start.
    pub fn new(
        presets: &[PresetRecord],
        env_presets: &[EnvPresetRecord],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = Vec::new();
        let name = text_field("Agent name", "", window, cx);
        let command = shell_area(
            "Command — the task, --continue or the planner's flags are appended",
            "",
            window,
            cx,
        );
        let offered: Vec<state::Resolved> = presets
            .iter()
            .filter(|preset| !preset.template)
            .map(|preset| preset.resolved(presets))
            .collect();
        let options: Vec<PresetOption> = offered
            .iter()
            .enumerate()
            .map(|(row, preset)| PresetOption {
                label: crate::text::ellipsize(&preset.name, CHIP_LABEL_CHARS).into(),
                row,
            })
            .collect();
        let preset = cx.new(|cx| PresetSelect::new(SearchableVec::from(options), None, window, cx));
        let env = cx.new(|cx| EnvEditor::new("Env", &[], window, cx));
        subscriptions.push(cx.subscribe_in(
            &preset,
            window,
            |this: &mut Self, _, event: &SelectEvent<SearchableVec<PresetOption>>, window, cx| {
                let SelectEvent::Confirm(row) = event;
                this.pick_preset(*row, window, cx);
            },
        ));
        Self {
            name,
            command,
            command_rows: max_growth_rows(AGENT_DIALOG_CHROME, window),
            preset,
            presets: offered,
            picked: None,
            linked: None,
            env,
            cli: state::AgentCli::default(),
            setup: String::new(),
            env_presets: env_presets.to_vec(),
            all_presets: presets.to_vec(),
            attached: Vec::new(),
            sections: Vec::new(),
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        }
    }

    /// The named environments on offer, as chips that toggle. Chips rather
    /// than a dropdown because this is a set: several can be on at once, and
    /// a list of ticked names is what that looks like.
    ///
    /// They are applied in the order settings lists them, not the order they
    /// were ticked, so which of two overrides the other is visible in one
    /// place. Nothing is drawn when none are offered — an empty row of
    /// nothing is worse than no row.
    fn render_env_presets(&self, cx: &Context<Self>) -> Option<gpui::AnyElement> {
        let offered = offered_to_agent(
            &self.env_presets,
            self.linked.as_ref(),
            &self.all_presets,
            &self.attached,
        );
        if offered.is_empty() {
            return None;
        }
        let mut row = chip_box();
        for (index, preset) in offered {
            let id = preset.id.clone();
            let on = self.attached.contains(&id);
            row = row.child(
                chip(("agent-env-preset", index), on)
                    .max_w_full()
                    .truncate()
                    .debug_selector({
                        let id = id.clone();
                        move || format!("env-preset:{id}")
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_env_preset(&id, cx);
                    }))
                    .child(crate::text::ellipsize(&preset.name, CHIP_LABEL_CHARS)),
            );
        }
        Some(labelled(setting_label("Extends"), row).into_any_element())
    }

    fn toggle_env_preset(&mut self, id: &EnvId, cx: &mut Context<Self>) {
        if let Some(at) = self.attached.iter().position(|held| held == id) {
            self.attached.remove(at);
        } else {
            self.attached.push(id.clone());
        }
        cx.notify();
    }

    /// Follow the preset in `row` of the dropdown. An agent already following
    /// one switches at once, having nothing of its own to lose; one with a
    /// command or environment of its own is asked first, since they are
    /// dropped and nothing in the dialog brings them back.
    fn pick_preset(&mut self, row: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let previous = self.picked;
        self.picked = row;
        let Some(preset) = row.and_then(|row| self.presets.get(row)) else {
            return;
        };
        if self.linked.is_some() || !self.has_own_run(cx) {
            self.use_preset(cx);
            return;
        }
        confirm(
            format!("Follow “{}”?", preset.name),
            Some(
                "This agent's own command and environment are dropped, and it \
                 runs the preset from then on. Cancel on Edit agent still \
                 keeps them."
                    .into(),
            ),
            "Use preset",
            None,
            move |this: &mut Self, answer, window, cx| {
                if answer.confirmed {
                    this.use_preset(cx);
                } else {
                    this.keep_own_run(previous, window, cx);
                }
            },
            window,
            cx,
        );
    }

    /// Whether the command or environment fields hold anything to lose.
    fn has_own_run(&self, cx: &App) -> bool {
        !self.command.read(cx).value().trim().is_empty()
            || !self.env.read(cx).value(cx).vars().is_empty()
    }

    /// Put the dropdown back to what it showed before a pick that was
    /// declined, so it does not name a preset the agent does not follow.
    fn keep_own_run(
        &mut self,
        previous: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.picked = previous;
        self.preset.update(cx, |select, cx| {
            select.set_selected_value(&previous.unwrap_or(usize::MAX), window, cx)
        });
        cx.notify();
    }

    /// Make the agent follow the picked preset, and tick the environments
    /// that preset extends. Whatever command and environment of its own it
    /// had are given up — Save is still what makes that stick.
    fn use_preset(&mut self, cx: &mut Context<Self>) {
        let Some(preset) = self.picked.and_then(|row| self.presets.get(row)) else {
            return;
        };
        self.linked = Some(preset.id.clone());
        self.attached = preset.env_presets.clone();
        cx.notify();
    }

    /// Give the agent a command and environment of its own: what the preset
    /// it follows resolves to now, put in the fields to be edited. A preset
    /// that no longer exists has nothing to start from, so it is left as is.
    pub(crate) fn customize(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(preset) = self.linked_preset().cloned() else {
            return;
        };
        self.linked = None;
        self.cli = preset.cli;
        self.setup = preset.setup;
        self.command
            .update(cx, |state, cx| state.set_value(preset.command, window, cx));
        self.env.update(cx, |editor, cx| {
            editor.set_value(&state::chain_vars(&preset.env), window, cx)
        });
        cx.notify();
    }

    /// The preset the agent follows, flattened, if it follows one that is
    /// still there.
    fn linked_preset(&self) -> Option<&state::Resolved> {
        let id = self.linked.as_ref()?;
        self.presets.iter().find(|preset| preset.id == *id)
    }

    /// Put values into the fields — the counterpart of [`Self::values`].
    pub fn set_values(
        &mut self,
        name: &str,
        runs: &Runs,
        attached: &[EnvId],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.attached = attached.to_vec();
        self.name.update(cx, |state, cx| {
            state.set_value(name.to_string(), window, cx)
        });
        match runs {
            Runs::Preset(preset) => {
                self.linked = Some(preset.clone());
                self.picked = self
                    .presets
                    .iter()
                    .position(|offered| offered.id == *preset);
                let picked = self.picked;
                self.preset.update(cx, |select, cx| {
                    select.set_selected_value(&picked.unwrap_or(usize::MAX), window, cx)
                });
            }
            Runs::Own {
                command,
                env,
                cli,
                setup,
            } => {
                self.linked = None;
                self.cli = cli.clone();
                self.setup = setup.clone();
                self.command
                    .update(cx, |state, cx| state.set_value(command.clone(), window, cx));
                self.env
                    .update(cx, |editor, cx| editor.set_value(env.vars(), window, cx));
            }
        }
    }

    /// What the fields hold. An empty name keeps the one the agent had: a row
    /// with no label is unclickable, and the agent still has to be findable.
    pub fn values(&self, cx: &App) -> AgentValues {
        AgentValues {
            name: self.name.read(cx).value().trim().to_string(),
            runs: match &self.linked {
                Some(preset) => Runs::Preset(preset.clone()),
                None => Runs::Own {
                    command: self.command.read(cx).value().trim().to_string(),
                    env: self.env.read(cx).value(cx),
                    cli: self.cli.clone(),
                    setup: self.setup.clone(),
                },
            },
            env_presets: self.attached.clone(),
        }
    }
}

impl FirstFocus for AgentDialog {
    fn first_focus(&self, cx: &App) -> FocusHandle {
        self.name.focus_handle(cx)
    }
}

impl Render for AgentDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let row = |label: &'static str, field: gpui::AnyElement, top: bool| {
            div()
                .flex()
                // A label beside a one-line field centres; beside a box that
                // grows downwards it sits at the top, or it drifts down the
                // side of the box as the command gets longer.
                .items_start()
                .gap_2()
                .child(setting_label(label).when(!top, |label| label.pt_0p5()))
                .child(div().flex_1().min_w_0().child(field))
        };
        let select = div()
            .flex_1()
            .min_w_0()
            .child(Select::new(&self.preset).small().cleanable(false));
        let mut body =
            dialog_body("agent-body", AGENT_WIDTH).child(row("Name", ui::field(&self.name), false));
        let hint: SharedString = match &self.linked {
            Some(_) => {
                let gone = self.linked_preset().is_none();
                let mut preset_row = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(setting_label("Preset"))
                    .child(select);
                if !gone {
                    preset_row =
                        preset_row.child(customize_button("agent-customize").on_click(
                            cx.listener(|this, _, window, cx| this.customize(window, cx)),
                        ));
                }
                body = body.child(preset_row);
                if gone {
                    body = body.child(ui::error_note(
                        "agent-preset-gone",
                        "The preset it followed no longer exists, so this agent \
                         will not start until it is given another.",
                    ));
                }
                body = body.children(self.render_env_presets(cx));
                "Runs the preset as it is when the session starts, so editing \
                 the preset reaches this agent. Customize gives it a command \
                 and environment of its own instead, starting from the \
                 preset's. Changes take effect the next time this agent's \
                 session starts."
                    .into()
            }
            None => {
                body = body
                    .child(row(
                        "Command",
                        ui::shell_field(&self.command, self.command_rows).into_any_element(),
                        true,
                    ))
                    // Under the field it replaces: the way back to
                    // following a preset.
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(setting_label(""))
                            .child(select),
                    )
                    .children(self.render_env_presets(cx))
                    .child(self.env.clone());
                crate::platform::keys::label(
                    "Long commands wrap; enter adds a line and secondary-enter saves. \
                     Picking a preset drops this command and environment, and the \
                     agent follows the preset from then on. An extended \
                     environment is applied ahead of this one. Changes take \
                     effect the next time this agent's session starts.",
                )
                .into()
            }
        };
        body = body.child(
            div()
                .pl(FIELD_INDENT)
                .text_color(theme::fg_dim())
                .text_xs()
                .child(hint),
        );
        // Offered whichever shape the agent has: the fields above show what
        // was typed, and this shows what it becomes.
        body = body.child(
            // A flex row, so the button keeps its own width.
            div().flex().pl(FIELD_INDENT).child(
                resolved_button("agent-show-resolved")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(AgentEvent::ShowResolved))),
            ),
        );
        body = body.children(render_sections(&self.sections));
        dialog_frame(window)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|_, _: &Submit, _, cx| cx.emit(AgentEvent::Save)))
            .child(div().text_color(theme::fg()).child("Edit agent"))
            .child(body)
            .child(dialog_buttons(
                "Save",
                "Cancel",
                cx,
                |_, _, cx| cx.emit(AgentEvent::Cancel),
                |_, _, cx| cx.emit(AgentEvent::Save),
            ))
    }
}

pub use crate::launch::ResolvedLaunch;

pub struct ResolvedDialog {
    agent: String,
    launch: ResolvedLaunch,
    focus_handle: FocusHandle,
}

impl EventEmitter<ConfirmEvent> for ResolvedDialog {}

impl gpui::Focusable for ResolvedDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ResolvedDialog {
    pub fn new(agent: String, launch: ResolvedLaunch, cx: &mut Context<Self>) -> Self {
        Self {
            agent,
            launch,
            focus_handle: cx.focus_handle(),
        }
    }
}

impl Render for ResolvedDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let heading = |text: &'static str| {
            div()
                .pt_2()
                .text_color(theme::fg_dim())
                .text_xs()
                .child(text)
        };
        // Selectable throughout: the reason to open this is usually to copy
        // a line of it into a shell and see what the command really does.
        let line = |id: usize, text: String| {
            div()
                .font_family(theme::terminal_font().family)
                .text_xs()
                .child(ui::selectable(("resolved", id), text))
        };
        let mut body = dialog_body("resolved-body", AGENT_WIDTH);
        if let Some(problem) = &self.launch.problem {
            body = body.child(ui::error_note("resolved-problem", problem.clone()));
        }
        let mut id = 0;
        let mut next = || {
            id += 1;
            id
        };
        let error = |id: usize, text: String| {
            div()
                .pl_4()
                .text_color(theme::error())
                .font_family(theme::terminal_font().family)
                .text_xs()
                .child(ui::selectable(("resolved", id), text))
        };
        // What a variable came to, under the line that defines it.
        let result = |id: usize, text: String| {
            div()
                .pl_4()
                .text_color(theme::fg_dim())
                .font_family(theme::terminal_font().family)
                .text_xs()
                .child(ui::selectable(("resolved", id), text))
        };
        if !self.launch.argv.is_empty() {
            body = body.child(heading(
                "Command, as spawned on the next start: bash runs the script, \
                 with the arrays declared ahead of it. A first spawn appends \
                 the task to it.",
            ));
            for word in &self.launch.argv {
                for script_line in word.lines() {
                    body = body.child(line(next(), script_line.to_string()));
                }
            }
        }
        if let Some(words) = &self.launch.words {
            body = body.child(heading("Which expands to these arguments, one per line:"));
            match words {
                Ok(words) => {
                    for word in words {
                        body = body.child(line(next(), word.clone()));
                    }
                }
                Err(problem) => body = body.child(error(next(), problem.trim().to_string())),
            }
        }
        if !self.launch.task.is_empty() {
            body = body.child(heading("Task variables"));
            for (name, value) in &self.launch.task {
                body = body.child(line(next(), format!("{name}={value}")));
            }
        }
        if !self.launch.vars.is_empty() {
            // In resolution order, duplicates and all: an environment may
            // set a name another already did, and seeing only the winner
            // would hide where the value it was built from came from.
            body = body.child(heading(
                "Environment, each line as written and below it what it came \
                 to, in the order it is applied — where a name appears twice, \
                 the last is what the process gets.",
            ));
            for resolved in &self.launch.vars {
                let var = &resolved.var;
                let written = if var.expand {
                    format!("{}={}", var.name, var.value)
                } else if var.literal_array() {
                    format!(
                        "{}={}    (literal: one argument of text, not an array — tick Expand)",
                        var.name, var.value
                    )
                } else {
                    format!("{}={}    (literal)", var.name, var.value)
                };
                body = body.child(line(next(), written));
                match &resolved.result {
                    Ok(crate::launch::Resolution::Text(value)) => {
                        if var.expand {
                            body = body.child(result(next(), format!("→ {value}")));
                        }
                    }
                    Ok(crate::launch::Resolution::Array { elements, .. }) => {
                        if elements.is_empty() {
                            body = body.child(result(next(), "→ ( ) no elements".into()));
                        }
                        for (index, element) in elements.iter().enumerate() {
                            body = body.child(result(next(), format!("→ [{index}] {element}")));
                        }
                    }
                    Err(problem) => {
                        body = body.child(error(next(), problem.trim().to_string()));
                    }
                }
            }
        }
        // A preset's setup runs in place of the environments', which are
        // listed after it as what it is handed.
        let setups = self.launch.preset_setup.iter().map(|preset| {
            (
                format!(
                    "from {}, which runs in place of the ones below",
                    preset.from
                ),
                &preset.script,
            )
        });
        let handed = self.launch.preset_setup.is_some();
        let setups = setups.chain(self.launch.setups.iter().map(|setup| {
            let name = &setup.environment;
            let note = if handed {
                format!("{name}, handed to it")
            } else {
                format!("from `{name}`")
            };
            (note, &setup.script)
        }));
        for (note, script) in setups {
            body = body.child(heading("Setup"));
            body = body.child(div().text_color(theme::fg_dim()).text_xs().child(note));
            for script_line in script.lines() {
                body = body.child(line(next(), script_line.to_string()));
            }
        }
        dialog_frame(window)
            .track_focus(&self.focus_handle)
            .child(
                div()
                    .text_color(theme::fg())
                    .child(format!("{} — what it starts", self.agent)),
            )
            .child(body)
            .child(dialog_buttons(
                "Close",
                "Cancel",
                cx,
                |_, _, cx| cx.emit(ConfirmEvent::Cancel),
                |_, _, cx| cx.emit(ConfirmEvent::Cancel),
            ))
    }
}

pub enum ConfirmEvent {
    Confirm,
    Cancel,
}

/// What a confirmation came back with: whether it was agreed to, and the
/// state of its checkbox — `false` for the dialogs that have none.
#[derive(Clone, Copy, Debug)]
pub struct ConfirmAnswer {
    pub confirmed: bool,
    pub checked: bool,
    /// Not confirmed, but the third button pressed rather than Cancel — for
    /// the dialogs that have one (see [`confirm_or`]).
    pub alternative: bool,
}

/// A yes/no in front of something that cannot be undone. It only asks — the
/// workspace holds what to do and does it if this says yes, so the same
/// dialog serves every such action without knowing about any of them.
pub struct ConfirmDialog {
    question: SharedString,
    detail: Option<SharedString>,
    confirm_label: &'static str,
    /// An optional tick-box between the question and the buttons, for the
    /// confirmations that are not purely yes/no — restarting a session can
    /// also mean starting it over rather than continuing it. Its label is
    /// what it is; the caller reads the state back with the answer.
    checkbox: Option<&'static str>,
    checked: bool,
    /// A third button's label, beside Cancel: another way not to confirm,
    /// which the answer tells apart from cancelling.
    alternative: Option<&'static str>,
    chose_alternative: bool,
    /// More to pick before answering, between the detail and the buttons,
    /// held and read back by the caller.
    extra: Option<AnyView>,
    focus_handle: FocusHandle,
    /// The confirm button's. The dialog opens with the keyboard on it,
    /// since opening it was already the request: enter presses it, tab
    /// moves to Cancel.
    confirm_focus: FocusHandle,
}

impl ConfirmDialog {
    pub fn new(
        question: impl Into<SharedString>,
        detail: Option<SharedString>,
        confirm_label: &'static str,
        checkbox: Option<&'static str>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            question: question.into(),
            detail,
            confirm_label,
            checkbox,
            checked: false,
            alternative: None,
            chose_alternative: false,
            extra: None,
            focus_handle: cx.focus_handle(),
            confirm_focus: cx.focus_handle().tab_index(0).tab_stop(true),
        }
    }

    pub fn with_extra(mut self, extra: AnyView) -> Self {
        self.extra = Some(extra);
        self
    }

    /// What [`Self::with_extra`] put in, for a test to pick in it.
    #[cfg(test)]
    pub fn extra_for_test(&self) -> Option<AnyView> {
        self.extra.clone()
    }

    /// Tick the box from a test, where there is no pointer to click it.
    #[cfg(test)]
    pub fn set_checked_for_test(&mut self, checked: bool) {
        self.checked = checked;
    }

    pub fn answer(&self, confirmed: bool) -> ConfirmAnswer {
        ConfirmAnswer {
            confirmed,
            checked: self.checked,
            alternative: !confirmed && self.chose_alternative,
        }
    }
}

impl EventEmitter<ConfirmEvent> for ConfirmDialog {}

impl FirstFocus for ConfirmDialog {
    /// The confirm button — inside the dialog, so escape still reaches the
    /// layer rather than the terminal behind it.
    fn first_focus(&self, _cx: &App) -> FocusHandle {
        self.confirm_focus.clone()
    }
}

impl Render for ConfirmDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        dialog_frame(window)
            // Lets the frame be squeezed below its content where it is laid
            // out in a pane rather than a dialog shell (the Messages tab), so
            // the question scrolls instead of pushing the buttons away.
            .min_h_0()
            .track_focus(&self.focus_handle)
            // The question may be a whole message an agent wrote, of any
            // length: it scrolls, so the buttons below stay reachable.
            .child(
                dialog_body("confirm-body", CONFIRM_WIDTH).child(
                    div()
                        .text_color(theme::fg())
                        .child(ui::selectable("confirm-question", self.question.clone())),
                ),
            )
            .when_some(self.detail.clone(), |frame, detail| {
                frame.child(
                    div()
                        .text_color(theme::fg_dim())
                        .text_xs()
                        .child(ui::selectable("confirm-detail", detail)),
                )
            })
            .when_some(self.extra.clone(), |frame, extra| frame.child(extra))
            .when_some(self.checkbox, |frame, label| {
                frame.child(
                    Checkbox::new("confirm-option")
                        .small()
                        .checked(self.checked)
                        .label(label)
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.checked = *checked;
                            cx.notify();
                        })),
                )
            })
            .child(dialog_buttons_focused(
                self.confirm_label,
                "Cancel",
                Some(&self.confirm_focus),
                self.alternative.map(|label| {
                    // Leaves as Cancel does, remembered as this button.
                    ui::control("dialog-alternative")
                        .debug_selector(|| "dialog-alternative".into())
                        .px_3()
                        .text_color(theme::fg_dim())
                        .hover(|s| s.bg(theme::hover_bg()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.chose_alternative = true;
                            cx.emit(ConfirmEvent::Cancel);
                        }))
                        .child(label)
                        .into_any_element()
                }),
                cx,
                |_, _, cx| cx.emit(ConfirmEvent::Cancel),
                |_, _, cx| cx.emit(ConfirmEvent::Confirm),
            ))
    }
}

pub enum SearchEvent {
    /// Run one search step through the terminal behind the dialog.
    Search {
        forward: bool,
    },
    Close,
}

/// Search the visible terminal's scrollback. Matches are shown by selecting
/// them, so the dialog stays out of the way of the terminal itself and the
/// usual copy shortcut works on whatever it found. The search itself runs in
/// the workspace — the terminal is its state — which writes the result line
/// back into `status`.
pub struct SearchDialog {
    pub input: Entity<InputState>,
    pub match_case: bool,
    pub wrap: bool,
    /// Result of the last search — "no matches", "wrapped", …
    pub status: Option<String>,
    _subscription: Subscription,
}

impl EventEmitter<SearchEvent> for SearchDialog {}

impl SearchDialog {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = text_field("Find in terminal…", "", window, cx);
        // Enter walks forward through the matches: a search, not a submit,
        // so it is this field's and not the dialog's.
        let subscription = cx.subscribe(&input, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                cx.emit(SearchEvent::Search { forward: true });
            }
        });
        Self {
            input,
            match_case: false,
            wrap: true,
            status: None,
            _subscription: subscription,
        }
    }
}

impl FirstFocus for SearchDialog {
    fn first_focus(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl Render for SearchDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut panel = dialog_body("search-body", SEARCH_WIDTH)
            .child(ui::field(&self.input))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .child(
                        chip("search-match-case", self.match_case)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.match_case = !this.match_case;
                                cx.notify();
                            }))
                            .child("Match case"),
                    )
                    .child(
                        chip("search-wrap", self.wrap)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.wrap = !this.wrap;
                                cx.notify();
                            }))
                            .child("Wrap around"),
                    ),
            );

        if let Some(status) = &self.status {
            panel = panel.child(
                div()
                    .text_color(theme::fg_dim())
                    .text_sm()
                    .child(ui::selectable("search-status", status.clone())),
            );
        }

        let button = |id: &'static str, label: &'static str, primary: bool| {
            ui::control(id)
                .px_3()
                .bg(if primary {
                    theme::accent()
                } else {
                    theme::raised()
                })
                .border_color(if primary {
                    theme::accent()
                } else {
                    theme::border()
                })
                .text_color(if primary {
                    theme::on_accent()
                } else {
                    theme::fg()
                })
                .hover(move |s| {
                    if primary {
                        s.opacity(0.9)
                    } else {
                        s.bg(theme::hover_bg())
                    }
                })
                .child(label)
        };
        dialog_frame(window)
            .child(div().text_color(theme::fg()).child("Find in terminal"))
            .child(panel)
            .child(
                div()
                    .flex()
                    // Three buttons at a large font are wider than a 460px
                    // dialog, and an unwrapped row overflows to the *left*
                    // (it is justified to the end), taking Close off the
                    // panel entirely. Wrapping keeps every button reachable.
                    .flex_wrap()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    // Same tag as `dialog_buttons`: this dialog has three buttons
                    // rather than two, but the row plays the same part.
                    .debug_selector(|| "dialog-buttons".into())
                    .child(
                        ui::control("search-close")
                            .px_3()
                            .text_color(theme::fg_dim())
                            .hover(|s| s.text_color(theme::fg()))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(SearchEvent::Close)))
                            .child("Close"),
                    )
                    .child(button("search-prev", "Previous", false).on_click(
                        cx.listener(|_, _, _, cx| cx.emit(SearchEvent::Search { forward: false })),
                    ))
                    .child(button("search-next", "Next", true).on_click(
                        cx.listener(|_, _, _, cx| cx.emit(SearchEvent::Search { forward: true })),
                    )),
            )
    }
}

// ---- Settings ----

pub enum SettingsEvent {
    /// Apply and persist what the fields hold (see [`SettingsView::values`]).
    Save,
    Cancel,
    /// The +/- steppers. Font size applies immediately, not on save, so the
    /// workspace adjusts it as soon as the chip is clicked.
    AdjustFontSize(f32),
    /// The Light/Dark chips — applied immediately, like the font size.
    SetTheme(theme::ThemeMode),
}

/// One entry in a preset's **Extends** dropdown. The value is the row it
/// points at rather than a name, so the choice survives the parent being
/// renamed in the same visit — and `None`, the "Nothing" entry, is a value
/// like any other instead of a special case at the front of a list.
#[derive(Clone)]
struct ParentOption {
    label: SharedString,
    row: Option<usize>,
}

impl SelectItem for ParentOption {
    type Value = Option<usize>;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.row
    }
}

type ParentSelect = SelectState<SearchableVec<ParentOption>>;

/// Something an environment row is offered to: a preset row or another
/// environment row, held as rows so a rename in the same visit still points
/// at it — the reason an environment's extends are rows too.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ValidTarget {
    Preset(usize),
    Env(usize),
}

#[derive(Clone)]
struct ValidForOption {
    label: SharedString,
    target: ValidTarget,
}

impl SelectItem for ValidForOption {
    type Value = ValidTarget;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.target
    }
}

type ValidForSelect = ComboboxState<SearchableVec<SearchableGroup<ValidForOption>>>;

/// One environment variable, edited as the two halves it is rather than as
/// the `NAME=value` word it is stored as.
struct EnvInputs {
    name: Entity<InputState>,
    value: Entity<EditorState>,
    /// See [`state::EnvVar::expand`].
    expand: bool,
}

/// An environment, edited one variable to a line: a name, a value that wraps,
/// a `+` under the last one, and a `×` that asks before it drops anything.
///
/// A view of its own rather than a block inside one dialog, because two of
/// them hold an environment — a preset's, and the copy an agent keeps of the
/// one it was spawned with — and an environment edited two different ways in
/// two places is two sets of quoting bugs.
pub struct EnvEditor {
    vars: Vec<EnvInputs>,
    /// Distinguishes this editor's element ids from every other editor's in
    /// the same window: settings draws one per preset row.
    instance: usize,
    /// Drawn in the label column beside the first row. The settings rows are
    /// a list of fields that each need naming; an agent dialog says it once.
    label: &'static str,
    /// What the label says on hover, where the editor is not self-evident.
    label_help: Option<&'static str>,
    /// Shown, selectable, but not changed: an environment harmonium
    /// provides rather than one the user wrote.
    read_only: bool,
    subscriptions: Vec<Subscription>,
}

impl EnvEditor {
    pub fn with_help(mut self, help: &'static str) -> Self {
        self.label_help = Some(help);
        self
    }

    /// The label column: the label where `shown`, empty otherwise.
    fn label_cell(&self, shown: bool) -> gpui::AnyElement {
        match (shown, self.label_help) {
            (true, Some(text)) => {
                help_label(("env-label", self.instance), self.label, text).into_any_element()
            }
            (true, None) => setting_label(self.label).into_any_element(),
            (false, _) => setting_label("").into_any_element(),
        }
    }

    pub fn new(
        label: &'static str,
        vars: &[state::EnvVar],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let mut editor = Self {
            vars: Vec::new(),
            instance: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            label,
            label_help: None,
            read_only: false,
            subscriptions: Vec::new(),
        };
        editor.set_value(vars, window, cx);
        editor
    }

    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// Replace everything in it with `vars`, one row each, in order.
    pub fn set_value(
        &mut self,
        vars: &[state::EnvVar],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.vars.clear();
        self.subscriptions.clear();
        for var in vars {
            let var = self.make_var(&var.name, &var.value, var.expand, window, cx);
            self.vars.push(var);
        }
        cx.notify();
    }

    /// What is in it, as a record holds it. Whitespace around a value is
    /// dropped: it is never what was meant.
    ///
    /// Two rows under one name are two assignments, in the order they are
    /// shown: the second is resolved with the first in scope, the way a
    /// shell reads two of them.
    pub fn value(&self, cx: &App) -> Env {
        Env::from_vars(self.vars.iter().map(|var| state::EnvVar {
            name: ui::text(&var.name, cx),
            value: ui::text(&var.value, cx),
            expand: var.expand,
        }))
    }

    /// The pair of fields for one variable. The value is a box that wraps,
    /// for the ones that are a long path or a whole nested command; the name
    /// is a word and stays a single line.
    fn make_var(
        &mut self,
        name: &str,
        value: &str,
        expand: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> EnvInputs {
        let subs = &mut self.subscriptions;
        let name = text_field("NAME", name, window, cx);
        let value = shell_area("value", value, window, cx);
        // Redrawn as it is typed, for the warning under a literal array.
        subs.push(cx.subscribe(&value, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        }));
        EnvInputs {
            name,
            value,
            expand,
        }
    }

    /// Add an empty variable at the end, and put the cursor in it — the
    /// point of pressing this is to type a name. Literal until ticked.
    fn add_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let var = self.make_var("", "", false, window, cx);
        window.focus(&var.name.focus_handle(cx), cx);
        self.vars.push(var);
        cx.notify();
    }

    /// Ask, then drop the variable. Asked because there is no undo here and
    /// the value may be the only copy of a long path; stacked on top of the
    /// dialog holding this, which stays open underneath with everything else
    /// that has been typed into it.
    fn remove_row(&mut self, slot: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(var) = self.vars.get(slot) else {
            return;
        };
        let name = var.name.read(cx).value().trim().to_string();
        let question = if name.is_empty() {
            "Remove this variable?".to_string()
        } else {
            format!("Remove “{name}”?")
        };
        confirm(
            question,
            Some("It is gone once this dialog is saved.".into()),
            "Remove",
            None,
            move |this: &mut Self, answer, _window, cx| {
                if answer.confirmed {
                    this.drop_row(slot, cx);
                }
            },
            window,
            cx,
        );
    }

    /// Drop the variable, once it has been agreed to. Bounds-checked rather
    /// than trusted: the row this was asked about is the only thing that has
    /// been on screen since, but an index outliving what it points at is how
    /// lists go wrong.
    fn drop_row(&mut self, slot: usize, cx: &mut Context<Self>) {
        if slot < self.vars.len() {
            self.vars.remove(slot);
        }
        cx.notify();
    }
}

impl Render for EnvEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let id = |name: &'static str, slot: usize| (name, self.instance * MAX_ENV_ROWS + slot);
        let mut list = div().flex().flex_col().gap_1();
        let read_only = self.read_only;
        for (slot, var) in self.vars.iter().enumerate() {
            list =
                list.child(
                    div()
                        .flex()
                        // The value grows downwards, so everything beside it sits
                        // at the top rather than drifting down as it gets longer.
                        .items_start()
                        .gap_2()
                        // Only the first line is labelled. A column of the same
                        // word would read as several fields rather than one list.
                        .child(div().pt_0p5().child(self.label_cell(slot == 0)))
                        .child(
                            div()
                                .w(relative(ENV_NAME_SHARE))
                                .flex_none()
                                .child(env_field(&var.name, read_only)),
                        )
                        .child(div().flex_1().min_w_0().child(
                            ui::shell_field(&var.value, MAX_ENV_VALUE_ROWS).readonly(read_only),
                        ))
                        .child(
                            Checkbox::new(id("env-expand", slot))
                                .small()
                                .checked(var.expand)
                                .disabled(read_only)
                                .label("Expand")
                                .tooltip(
                                    "Evaluated by bash: $NAME, ${…} and $(…) are replaced. \
                                 Unticked, the value is used exactly as written.",
                                )
                                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                    if let Some(var) = this.vars.get_mut(slot) {
                                        var.expand = *checked;
                                    }
                                    cx.notify();
                                }))
                                .pt_0p5(),
                        )
                        .when(!read_only, |row| {
                            row.child(row_button(id("env-remove", slot), "×", true).on_click(
                                cx.listener(move |this, _, window, cx| {
                                    this.remove_row(slot, window, cx)
                                }),
                            ))
                        }),
                );
            let typed = state::EnvVar::literal("", ui::text(&var.value, cx));
            if !var.expand && typed.literal_array() {
                list = list.child(
                    div().flex().gap_2().child(self.label_cell(false)).child(
                        ui::warning_note(
                            id("env-not-expanded", slot),
                            "Not ticked Expand, so this is one piece of text, not an array: \
                             a command naming it as \"${NAME[@]}\" gets the parentheses and \
                             quotes as a single argument.",
                        )
                        .flex_1()
                        .min_w_0(),
                    ),
                );
            }
        }
        if read_only {
            return list;
        }
        // One `+`, under the last variable rather than on every one of them:
        // a list is written top to bottom, so the end is where the next line
        // goes. It carries the label when there is nothing above it to.
        list.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(self.label_cell(self.vars.is_empty()))
                .child(
                    row_button(id("env-add", 0), "+", false)
                        .on_click(cx.listener(move |this, _, window, cx| this.add_row(window, cx))),
                ),
        )
    }
}

struct PresetInputs {
    /// What the row is saved as: the preset's own, or a fresh one for a row
    /// added in this visit. A rename keeps it, so what refers to the preset
    /// follows it without being told.
    id: PresetId,
    name: Entity<InputState>,
    command: Entity<EditorState>,
    env: Entity<EnvEditor>,
    /// Row of the preset this one extends, held as an index rather than a
    /// name so renaming the parent in this same visit still points at it.
    /// The dropdown below shows it; this stays the source of truth, because
    /// its options are rebuilt whenever another row's name changes.
    parent_row: Option<usize>,
    parent: Entity<ParentSelect>,
    /// Extended but never run; see [`PresetRecord::template`].
    template: bool,
    /// See [`PresetRecord::never_default`].
    never_default: bool,
    /// Environments this preset extends; see [`PresetRecord::env_presets`].
    environments: Vec<EnvChoice>,
    cli: CliInputs,
    /// See [`PresetRecord::setup`]; folded like an environment's.
    setup: Entity<EditorState>,
    setup_open: bool,
}

/// Whose setup script a settings row shows.
#[derive(Clone, Copy)]
enum SetupHolder {
    Env(usize),
    Preset(usize),
}

/// What each of a preset's [`state::AgentCli`] fields is for, shown on
/// hovering its label: prompt, resume, one-shot, model flag, planner model.
const CLI_HELP: [&str; 5] = [
    "Put in front of the task when a new agent starts, e.g. --prompt. \
     Empty: the default agent's; positional is none, the task a plain argument.",
    "Added to the command to continue the agent's last session instead of starting \
     a new one, e.g. --continue.",
    "Make the agent run once on a prompt and exit, printing its answer: what the \
     planner runs it as, e.g. -p, or a subcommand such as run.",
    "Comes before the planner's model in a one-shot run, e.g. --model. \
     Empty: no model is passed and the agent uses its own default.",
    "The model the planner runs this agent with, as the agent names it: one \
     agent's haiku is another's anthropic/claude-haiku-4-5. Empty: the planner's model \
     from the Planner settings.",
];

/// What a preset's setup is handed, shown on hovering its label.
fn preset_setup_help() -> String {
    format!(
        "Runs instead of the agent's environments' setups, which it is handed: \
         {map} maps each environment's name to its script, {names} lists the names \
         in order. An empty setup runs them all:\n\n{default}\n\n\
         eval \"${parent}\" runs the setup of the preset this one extends, or that \
         loop when it extends none.",
        map = state::ENV_SETUPS_VAR,
        names = state::ENV_SETUP_NAMES_VAR,
        default = state::DEFAULT_PRESET_SETUP,
        parent = state::PARENT_SETUP_VAR,
    )
}

/// A preset's [`state::AgentCli`], one field each. Empty is unset: the
/// default agent's spelling, which the placeholders show. Only a preset extending nothing
/// sets them; one that extends takes its parent's.
struct CliInputs {
    prompt_flag: Entity<InputState>,
    resume_flag: Entity<InputState>,
    oneshot_flags: Entity<InputState>,
    model_flag: Entity<InputState>,
    planner_model: Entity<InputState>,
}

impl CliInputs {
    fn all(&self) -> [&Entity<InputState>; 5] {
        [
            &self.prompt_flag,
            &self.resume_flag,
            &self.oneshot_flags,
            &self.model_flag,
            &self.planner_model,
        ]
    }

    fn value(&self, cx: &App) -> state::AgentCli {
        let set =
            |input: &Entity<InputState>| Some(ui::text(input, cx)).filter(|text| !text.is_empty());
        state::AgentCli {
            prompt_flag: set(&self.prompt_flag),
            resume_flag: set(&self.resume_flag),
            oneshot_flags: set(&self.oneshot_flags),
            model_flag: set(&self.model_flag),
            planner_model: set(&self.planner_model),
        }
    }
}

/// An environment a preset row extends: one of the rows below, held as a
/// row so renaming it in the same visit still points at it, or one
/// harmonium provides, which has no row and is never renamed.
#[derive(Clone, Debug, PartialEq)]
enum EnvChoice {
    Row(usize),
    Provided(EnvId),
}

/// What ticks environments in the settings dialog.
#[derive(Clone, Copy)]
enum EnvHolder {
    Preset(usize),
    Planner,
}

/// An environment an extension provides, as the settings dialog shows it.
struct ProvidedInputs {
    id: EnvId,
    name: SharedString,
    /// What the extension sets, read-only.
    fixed: Entity<EnvEditor>,
    /// What the user adds to it.
    additions: Entity<EnvEditor>,
    default_additions: Env,
    /// Its setup, read-only; `None` when it has none.
    setup: Option<Entity<EditorState>>,
}

/// An environment card in the settings dialog, in the order they are shown:
/// a row of the user's, or one harmonium provides, by index into the list
/// of its kind.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum EnvSlot {
    Own(usize),
    Provided(usize),
}

/// One named-environment row in the settings dialog.
struct EnvPresetInputs {
    name: Entity<InputState>,
    /// What the row is saved as; see [`PresetInputs::id`].
    id: EnvId,
    env: Entity<EnvEditor>,
    /// Rows this one extends, held as indices so renaming one in the same
    /// visit still points at it — the same reason an agent preset's parent
    /// is a row and not a name.
    extends: Vec<usize>,
    /// See [`EnvPresetRecord::agents_only`].
    agents_only: bool,
    /// See [`EnvPresetRecord::valid_for`]; empty is everywhere. The
    /// dropdown below shows it, and like a preset's parent this stays the
    /// source of truth, because its options are rebuilt on every rename.
    valid_for: Vec<ValidTarget>,
    valid_for_select: Entity<ValidForSelect>,
    /// See [`EnvPresetRecord::setup`].
    setup: Entity<EditorState>,
    /// Whether the script is shown whole. Only ever asked of a script with
    /// more lines than [`SETUP_PREVIEW_LINES`]; a short one is always whole.
    setup_open: bool,
}

/// `targets` with `removed` gone, and the rows of its kind after it moved up
/// one, as they do when it is taken out of the list.
fn renumber_valid_for(targets: &mut Vec<ValidTarget>, removed: ValidTarget) {
    targets.retain(|target| *target != removed);
    for target in targets.iter_mut() {
        match (target, removed) {
            (ValidTarget::Preset(row), ValidTarget::Preset(gone))
            | (ValidTarget::Env(row), ValidTarget::Env(gone))
                if *row > gone =>
            {
                *row -= 1
            }
            _ => {}
        }
    }
}

/// Everything the settings dialog edits, read out of its fields on save.
pub struct SettingsValues {
    pub planner_command: String,
    pub planner_model: String,
    pub terminal_font: String,
    pub ui_font: String,
    pub presets: Vec<PresetRecord>,
    pub env_presets: Vec<EnvPresetRecord>,
    /// The preset the planner runs through, unless its row is dropped.
    /// `None` is the default agent.
    pub planner_preset: Option<PresetId>,
    pub planner_env_presets: Vec<EnvId>,
    /// The preset the spawn dialog opens on, like `planner_preset`. `None`
    /// opens on the last one used.
    pub default_preset: Option<PresetId>,
    /// What was added to each environment an extension provides; `None`
    /// where that is still the default, so a later default reaches it.
    pub env_additions: Vec<(EnvId, Option<Env>)>,
    /// See [`SettingsRecord::environment_order`].
    pub environment_order: Vec<EnvId>,
    pub raise_project_on_turn_finish: bool,
}

pub struct SettingsView {
    /// Focus target for the panel itself, so the modal always owns the
    /// keyboard even when it has no input to focus (no presets yet).
    focus_handle: FocusHandle,
    planner_command: Entity<EditorState>,
    planner_model: Entity<InputState>,
    terminal_font: Entity<InputState>,
    ui_font: Entity<InputState>,
    preset_inputs: Vec<PresetInputs>,
    /// The preset rows in the order shown and saved. Rows themselves stay
    /// where they are, since what refers to one holds its index.
    preset_list: ReorderList<usize>,
    /// The page's scroller, which the lists scroll while an item is held.
    body_scroll: ScrollHandle,
    /// Which preset row the planner should run through, as an index into
    /// `preset_inputs` so a rename in the same visit still points at the
    /// row the user picked. `None` is the default agent.
    planner_preset_row: Option<usize>,
    /// Which preset row the spawn dialog opens on, kept by row like
    /// `planner_preset_row`. `None` is the last one used.
    default_preset_row: Option<usize>,
    planner_environments: Vec<EnvChoice>,
    /// One row per named environment: its name, its variables, and which
    /// other rows it is built on.
    env_preset_inputs: Vec<EnvPresetInputs>,
    /// Sections extensions contribute, each a page after harmonium's own,
    /// with its title.
    pub extra_sections: Vec<(SharedString, gpui::AnyView)>,
    /// The page on the right of the view's sidebar.
    page: SettingsPage,
    about: Entity<crate::about::AboutPage>,
    /// Environments harmonium provides.
    provided_environments: Vec<ProvidedInputs>,
    /// Every environment card, the user's and the provided, in the order
    /// shown and saved.
    env_list: ReorderList<EnvSlot>,
    /// The order saved, by id, to place the provided environments among
    /// the user's once they are known.
    saved_env_order: Vec<EnvId>,
    raise_project_on_turn_finish: bool,
    subscriptions: Vec<Subscription>,
}

impl EventEmitter<SettingsEvent> for SettingsView {}

impl SettingsView {
    pub fn new(settings: &SettingsRecord, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut subscriptions = Vec::new();
        let mut preset_inputs: Vec<PresetInputs> = settings
            .presets
            .iter()
            .map(|p| Self::make_preset_inputs(p, &mut subscriptions, window, cx))
            .collect();
        for (row, preset) in settings.presets.iter().enumerate() {
            preset_inputs[row].parent_row = preset.parent.as_ref().and_then(|id| {
                settings
                    .presets
                    .iter()
                    .position(|candidate| candidate.id == *id)
            });
        }
        let planner_command = shell_area(
            "Full command; leave empty to use the model below",
            &settings.planner_command,
            window,
            cx,
        );
        let planner_model = text_field(planner::DEFAULT_MODEL, &settings.planner_model, window, cx);
        let terminal_font = text_field(
            theme::DEFAULT_TERMINAL_FONT,
            &settings.terminal_font,
            window,
            cx,
        );
        let ui_font = text_field(theme::DEFAULT_UI_FONT, &settings.ui_font, window, cx);
        let mut env_preset_inputs: Vec<EnvPresetInputs> = settings
            .env_presets
            .iter()
            .map(|preset| EnvPresetInputs {
                name: Self::make_env_name_input(&preset.name, &mut subscriptions, window, cx),
                id: preset.id.clone(),
                env: cx.new(|cx| EnvEditor::new("Env", preset.env.vars(), window, cx)),
                extends: Vec::new(),
                agents_only: preset.agents_only,
                // Resolved against the rows once those exist, below.
                valid_for: Vec::new(),
                valid_for_select: Self::make_valid_for_select(&mut subscriptions, window, cx),
                setup: shell_area(
                    "Setup (bash, run before an agent starts)",
                    &preset.setup,
                    window,
                    cx,
                ),
                setup_open: false,
            })
            .collect();
        // Ids resolved to rows once, here, where the saved list is still
        // what the rows were built from.
        let env_row = |id: &EnvId| {
            settings
                .env_presets
                .iter()
                .position(|candidate| candidate.id == *id)
        };
        let preset_row = |id: &PresetId| {
            settings
                .presets
                .iter()
                .position(|candidate| candidate.id == *id)
        };
        let choices = |ids: &[EnvId]| -> Vec<EnvChoice> {
            ids.iter()
                .map(|id| match env_row(id) {
                    Some(row) => EnvChoice::Row(row),
                    None => EnvChoice::Provided(id.clone()),
                })
                .collect()
        };
        for (row, preset) in settings.presets.iter().enumerate() {
            preset_inputs[row].environments = choices(&preset.env_presets);
        }
        let planner_environments = choices(&settings.planner_env_presets);
        for (row, preset) in settings.env_presets.iter().enumerate() {
            // An id nothing answers to any more is dropped: there is no row
            // to show it as, and nothing it could be offered to.
            let presets = preset.valid_for.presets.iter().filter_map(preset_row);
            let environments = preset.valid_for.environments.iter().filter_map(env_row);
            env_preset_inputs[row].valid_for = presets
                .map(ValidTarget::Preset)
                .chain(environments.map(ValidTarget::Env))
                .collect();
            env_preset_inputs[row].extends = preset.extends.iter().filter_map(env_row).collect();
        }
        let planner_preset_row = settings.planner_preset.as_ref().and_then(preset_row);
        let default_preset_row = settings.default_preset.as_ref().and_then(preset_row);
        let body_scroll = ScrollHandle::new();
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            planner_command,
            planner_model,
            terminal_font,
            ui_font,
            preset_list: ReorderList::new("preset-list", (0..preset_inputs.len()).collect())
                .scrolling_in(body_scroll.clone()),
            body_scroll: body_scroll.clone(),
            preset_inputs,
            planner_preset_row,
            default_preset_row,
            planner_environments,
            env_list: ReorderList::new(
                "env-list",
                (0..env_preset_inputs.len()).map(EnvSlot::Own).collect(),
            )
            .scrolling_in(body_scroll),
            env_preset_inputs,
            extra_sections: Vec::new(),
            page: SettingsPage::General,
            about: cx.new(|_| crate::about::AboutPage::default()),
            provided_environments: Vec::new(),
            saved_env_order: settings.environment_order.clone(),
            raise_project_on_turn_finish: settings.raise_project_on_turn_finish,
            subscriptions,
        };
        this.refresh_parent_options(window, cx);
        this.refresh_valid_for_options(window, cx);
        this
    }

    /// List environments harmonium provides beside the user's: what they
    /// set, to read, and what the user added to them, `additions` by id.
    pub fn show_provided_environments(
        &mut self,
        environments: &[ProvidedEnvironment],
        additions: &std::collections::BTreeMap<EnvId, Env>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.provided_environments = environments
            .iter()
            .map(|environment| {
                let added = additions
                    .get(&environment.id())
                    .unwrap_or(&environment.default_additions);
                ProvidedInputs {
                    id: environment.id(),
                    name: SharedString::from(environment.name.clone()),
                    fixed: cx.new(|cx| {
                        EnvEditor::new("Env", environment.fixed.vars(), window, cx).read_only()
                    }),
                    additions: cx.new(|cx| EnvEditor::new("Added", added.vars(), window, cx)),
                    default_additions: environment.default_additions.clone(),
                    setup: (!environment.setup.is_empty())
                        .then(|| shell_area("", &environment.setup, window, cx)),
                }
            })
            .collect();
        self.env_list
            .order
            .retain(|slot| matches!(slot, EnvSlot::Own(_)));
        self.env_list
            .order
            .extend((0..self.provided_environments.len()).map(EnvSlot::Provided));
        let mut slots: Vec<(EnvSlot, EnvId)> = self
            .env_list
            .order
            .iter()
            .map(|slot| (*slot, self.env_slot_id(*slot)))
            .collect();
        state::sort_by_environment_order(&mut slots, &self.saved_env_order, |(_, id)| id);
        self.env_list.order = slots.into_iter().map(|(slot, _)| slot).collect();
        cx.notify();
    }

    /// The id an environment card is saved under.
    fn env_slot_id(&self, slot: EnvSlot) -> EnvId {
        match slot {
            EnvSlot::Own(row) => self.env_preset_inputs[row].id.clone(),
            EnvSlot::Provided(index) => self.provided_environments[index].id.clone(),
        }
    }

    /// An environment's name field: also what the other rows' **Valid for**
    /// dropdowns call it, so they are rebuilt as it is typed.
    fn make_env_name_input(
        value: &str,
        subscriptions: &mut Vec<Subscription>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let name = text_field("Name", value, window, cx);
        subscriptions.push(
            cx.subscribe_in(&name, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.refresh_valid_for_options(window, cx);
                }
            }),
        );
        name
    }

    /// The **Valid for** dropdown of an environment row; its options are
    /// filled in by [`Self::refresh_valid_for_options`].
    fn make_valid_for_select(
        subscriptions: &mut Vec<Subscription>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ValidForSelect> {
        let select = cx.new(|cx| {
            ValidForSelect::new(
                SearchableVec::new(Vec::<SearchableGroup<ValidForOption>>::new()),
                Vec::new(),
                window,
                cx,
            )
            .multiple(true)
            .searchable(true)
        });
        subscriptions.push(cx.subscribe_in(
            &select,
            window,
            |this,
             state,
             event: &ComboboxEvent<SearchableVec<SearchableGroup<ValidForOption>>>,
             _,
             cx| {
                let ComboboxEvent::Change(values) = event else {
                    return;
                };
                // By identity, for the reason the parent dropdown is.
                let Some(row) = this
                    .env_preset_inputs
                    .iter()
                    .position(|inputs| inputs.valid_for_select.entity_id() == state.entity_id())
                else {
                    return;
                };
                this.env_preset_inputs[row].valid_for = values.clone();
                cx.notify();
            },
        ));
        select
    }

    fn make_preset_inputs(
        preset: &PresetRecord,
        subscriptions: &mut Vec<Subscription>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PresetInputs {
        let name = text_field("Preset name", &preset.name, window, cx);
        let command = shell_area(
            "Command (task, --continue or planner flags appended)",
            &preset.command,
            window,
            cx,
        );
        // A row is labelled by its name, or by its command when unnamed, so
        // every other row's dropdown has to be rebuilt when either changes.
        let refresh =
            |this: &mut Self, event: &InputEvent, window: &mut Window, cx: &mut Context<Self>| {
                if matches!(event, InputEvent::Change) {
                    this.refresh_parent_options(window, cx);
                    this.refresh_valid_for_options(window, cx);
                }
            };
        subscriptions.push(
            cx.subscribe_in(&name, window, move |this, _, event, window, cx| {
                refresh(this, event, window, cx)
            }),
        );
        subscriptions.push(
            cx.subscribe_in(&command, window, move |this, _, event, window, cx| {
                refresh(this, event, window, cx)
            }),
        );
        // Options are filled in by `refresh_parent_options`, which is the
        // only place the other rows are known.
        let parent = cx.new(|cx| {
            ParentSelect::new(
                SearchableVec::from(Vec::<ParentOption>::new()),
                None,
                window,
                cx,
            )
        });
        subscriptions.push(cx.subscribe_in(
            &parent,
            window,
            |this, state, event: &SelectEvent<SearchableVec<ParentOption>>, _, cx| {
                let SelectEvent::Confirm(value) = event;
                // Found by identity rather than by a captured index: rows are
                // removed, and a stale index would re-parent its neighbour.
                let Some(row) = this
                    .preset_inputs
                    .iter()
                    .position(|inputs| inputs.parent.entity_id() == state.entity_id())
                else {
                    return;
                };
                this.preset_inputs[row].parent_row = value.flatten();
                cx.notify();
            },
        ));
        let default = state::default_agent();
        let mut flag = |placeholder: &'static str, value: &Option<String>| {
            text_field(placeholder, value.as_deref().unwrap_or(""), window, cx)
        };
        let cli = CliInputs {
            prompt_flag: flag(
                match default.prompt_flag {
                    "" => "positional",
                    flag => flag,
                },
                &preset.cli.prompt_flag,
            ),
            resume_flag: flag(default.resume_flag, &preset.cli.resume_flag),
            oneshot_flags: flag(default.oneshot_flags, &preset.cli.oneshot_flags),
            model_flag: flag(default.model_flag, &preset.cli.model_flag),
            planner_model: flag("the planner's model", &preset.cli.planner_model),
        };
        // Whether any is set decides whether Extends can be picked.
        for input in cli.all() {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                |_, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                },
            ));
        }
        PresetInputs {
            cli,
            id: preset.id.clone(),
            name,
            command,
            env: cx.new(|cx| EnvEditor::new("Env", preset.env.vars(), window, cx)),
            parent_row: None,
            parent,
            template: preset.template,
            never_default: preset.never_default,
            // Resolved against the rows once those exist; see `new`.
            environments: Vec::new(),
            setup: shell_area(
                "Setup (bash, before the agent starts): empty is the parent's, or \
                 running its environments' setups in order",
                &preset.setup,
                window,
                cx,
            ),
            setup_open: false,
        }
    }

    /// Refill every row's **Extends** dropdown from the names as they stand
    /// now, and re-select what each row already points at.
    ///
    /// The options are other rows, and a row's label is whatever is typed in
    /// it, so the lists go stale on every keystroke in a name or command
    /// field — hence rebuilding them from one place rather than holding them
    /// anywhere. A parent that has since been emptied out drops back to
    /// "Nothing": there is nothing left to extend.
    fn refresh_parent_options(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let labels: Vec<Option<SharedString>> = self
            .preset_inputs
            .iter()
            .map(|inputs| {
                let name = inputs.name.read(cx).value().trim().to_string();
                let command = inputs.command.read(cx).value().trim().to_string();
                let label = match (name.is_empty(), command.is_empty()) {
                    (true, true) => return None,
                    (true, false) => command,
                    _ => name,
                };
                Some(crate::text::ellipsize(&label, CHIP_LABEL_CHARS).into())
            })
            .collect();

        for row in 0..self.preset_inputs.len() {
            let mut options = vec![ParentOption {
                label: "Nothing".into(),
                row: None,
            }];
            options.extend(labels.iter().enumerate().filter_map(|(candidate, label)| {
                // Not itself, and not a row that is about to be dropped.
                (candidate != row).then(|| {
                    label.as_ref().map(|label| ParentOption {
                        label: label.clone(),
                        row: Some(candidate),
                    })
                })?
            }));
            let selected = self.preset_inputs[row]
                .parent_row
                .filter(|parent| options.iter().any(|option| option.row == Some(*parent)));
            self.preset_inputs[row].parent_row = selected;
            let state = self.preset_inputs[row].parent.clone();
            state.update(cx, |state, cx| {
                state.set_items(SearchableVec::from(options), window, cx);
                state.set_selected_value(&selected, window, cx);
            });
        }
    }

    /// Refill every environment row's **Valid for** dropdown from the preset
    /// and environment names as they stand now, and re-select what each row
    /// already holds — for the same reason, and in the same way, as
    /// [`Self::refresh_parent_options`]. Rows that would be dropped on save
    /// are not offered.
    fn refresh_valid_for_options(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let presets: Vec<ValidForOption> = self
            .preset_inputs
            .iter()
            .enumerate()
            .filter_map(|(row, inputs)| {
                let name = inputs.name.read(cx).value().trim().to_string();
                let label = match name.is_empty() {
                    true => inputs.command.read(cx).value().trim().to_string(),
                    false => name,
                };
                (!label.is_empty()).then(|| ValidForOption {
                    label: crate::text::ellipsize(&label, CHIP_LABEL_CHARS).into(),
                    target: ValidTarget::Preset(row),
                })
            })
            .collect();
        let environments: Vec<ValidForOption> = self
            .env_preset_inputs
            .iter()
            .enumerate()
            .filter_map(|(row, inputs)| {
                let name = inputs.name.read(cx).value().trim().to_string();
                (!name.is_empty()).then(|| ValidForOption {
                    label: crate::text::ellipsize(&name, CHIP_LABEL_CHARS).into(),
                    target: ValidTarget::Env(row),
                })
            })
            .collect();
        for row in 0..self.env_preset_inputs.len() {
            let mut groups = Vec::new();
            if !presets.is_empty() {
                groups.push(SearchableGroup::new("Agent presets").items(presets.clone()));
            }
            // Not itself: an environment extending itself is a loop.
            let others: Vec<ValidForOption> = environments
                .iter()
                .filter(|option| option.target != ValidTarget::Env(row))
                .cloned()
                .collect();
            if !others.is_empty() {
                groups.push(SearchableGroup::new("Environments").items(others));
            }
            let selected = self.env_preset_inputs[row].valid_for.clone();
            let state = self.env_preset_inputs[row].valid_for_select.clone();
            state.update(cx, |state, cx| {
                state.set_items(SearchableVec::new(groups), window, cx);
                // Also refreshes the labels the trigger shows, which the
                // selection holds copies of.
                state.set_selected_values(&selected, window, cx);
            });
        }
    }

    /// `row` and the preset rows it extends, nearest first.
    fn preset_row_lineage(&self, row: usize) -> Vec<usize> {
        let mut lineage = vec![row];
        let mut current = row;
        while let Some(parent) = self
            .preset_inputs
            .get(current)
            .and_then(|inputs| inputs.parent_row)
        {
            if lineage.contains(&parent) {
                break;
            }
            lineage.push(parent);
            current = parent;
        }
        lineage
    }

    /// Whether the environment row `env` is valid for the preset row
    /// `preset` — `None` being no preset, the planner's built-in default.
    fn env_valid_for_preset(&self, env: usize, preset: Option<usize>) -> bool {
        let valid = &self.env_preset_inputs[env].valid_for;
        valid.is_empty()
            || preset.is_some_and(|row| {
                self.preset_row_lineage(row)
                    .into_iter()
                    .any(|row| valid.contains(&ValidTarget::Preset(row)))
            })
    }

    /// What the fields hold, ready for the workspace to apply and persist.
    pub fn values(&self, cx: &App) -> SettingsValues {
        // What each row will be saved under, or `None` for a row about to be
        // dropped. Both the planner and a preset's parent point at rows, and
        // a row that survives can name one that does not, so the mapping has
        // to exist before any of them is resolved.
        let saved_name: Vec<Option<String>> = self
            .preset_inputs
            .iter()
            .map(|inputs| {
                let (name, command) = (ui::text(&inputs.name, cx), ui::text(&inputs.command, cx));
                match (name.is_empty(), command.is_empty()) {
                    (true, true) => None,
                    (true, false) => Some(command),
                    _ => Some(name),
                }
            })
            .collect();
        let saved_preset = |row: usize| {
            saved_name
                .get(row)
                .and_then(Option::as_ref)
                .map(|_| self.preset_inputs[row].id.clone())
        };
        // Rows with no name are dropped, as agent preset rows are: a
        // nameless environment is one nothing could ask for.
        let env_names: Vec<Option<String>> = self
            .env_preset_inputs
            .iter()
            .map(|inputs| {
                let name = ui::text(&inputs.name, cx);
                (!name.is_empty()).then_some(name)
            })
            .collect();
        let saved_env = |row: usize| {
            env_names
                .get(row)
                .and_then(Option::as_ref)
                .map(|_| self.env_preset_inputs[row].id.clone())
        };
        // One whose row was left nameless is dropped with it.
        let env_id = |choice: &EnvChoice| match choice {
            EnvChoice::Row(row) => saved_env(*row),
            EnvChoice::Provided(id) => Some(id.clone()),
        };
        let mut presets: Vec<PresetRecord> = Vec::new();
        let mut planner_preset = None;
        let mut default_preset = None;
        for &row in &self.preset_list.order {
            let inputs = &self.preset_inputs[row];
            let Some(name) = saved_name[row].clone() else {
                continue;
            };
            if self.planner_preset_row == Some(row) && !inputs.template {
                planner_preset = Some(inputs.id.clone());
            }
            if self.default_preset_row == Some(row) && !inputs.template && !inputs.never_default {
                default_preset = Some(inputs.id.clone());
            }
            let env = inputs.env.read(cx).value(cx);
            presets.push(PresetRecord {
                id: inputs.id.clone(),
                name,
                command: ui::text(&inputs.command, cx),
                resume_command: None,
                env,
                template: inputs.template,
                never_default: inputs.never_default,
                env_presets: inputs.environments.iter().filter_map(env_id).collect(),
                // A parent whose row was left empty is dropped rather than
                // kept dangling: there is no preset left to extend.
                parent: inputs.parent_row.and_then(saved_preset),
                // Hidden while extending, so whatever they still hold is
                // not saved: the parent's are what runs.
                cli: if inputs.parent_row.is_some() {
                    state::AgentCli::default()
                } else {
                    inputs.cli.value(cx)
                },
                setup: ui::text(&inputs.setup, cx),
            });
        }
        let env_presets: Vec<EnvPresetRecord> = self
            .env_preset_inputs
            .iter()
            .enumerate()
            .filter_map(|(row, inputs)| {
                Some(EnvPresetRecord {
                    id: inputs.id.clone(),
                    name: env_names[row].clone()?,
                    env: inputs.env.read(cx).value(cx),
                    setup: ui::text(&inputs.setup, cx),
                    // A row left nameless is dropped, so what extended it
                    // loses that link rather than keeping a dangling one.
                    extends: inputs
                        .extends
                        .iter()
                        .filter_map(|row| saved_env(*row))
                        .collect(),
                    agents_only: inputs.agents_only,
                    // Like extends, a target whose row is dropped is dropped.
                    valid_for: state::ValidFor {
                        presets: inputs
                            .valid_for
                            .iter()
                            .filter_map(|target| match target {
                                ValidTarget::Preset(row) => saved_preset(*row),
                                ValidTarget::Env(_) => None,
                            })
                            .collect(),
                        environments: inputs
                            .valid_for
                            .iter()
                            .filter_map(|target| match target {
                                ValidTarget::Env(row) => saved_env(*row),
                                ValidTarget::Preset(_) => None,
                            })
                            .collect(),
                    },
                })
            })
            .collect();

        SettingsValues {
            planner_command: ui::text(&self.planner_command, cx),
            planner_model: ui::text(&self.planner_model, cx),
            terminal_font: ui::text(&self.terminal_font, cx),
            ui_font: ui::text(&self.ui_font, cx),
            presets,
            env_presets,
            planner_preset,
            planner_env_presets: self
                .planner_environments
                .iter()
                .filter_map(env_id)
                .collect(),
            default_preset,
            env_additions: self
                .provided_environments
                .iter()
                .map(|provided| {
                    let added = provided.additions.read(cx).value(cx);
                    let changed = added != provided.default_additions;
                    (provided.id.clone(), changed.then_some(added))
                })
                .collect(),
            environment_order: self
                .env_list
                .order
                .iter()
                .filter_map(|slot| match *slot {
                    EnvSlot::Own(row) => saved_env(row),
                    EnvSlot::Provided(index) => Some(self.provided_environments[index].id.clone()),
                })
                .collect(),
            raise_project_on_turn_finish: self.raise_project_on_turn_finish,
        }
    }

    fn add_preset_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut subscriptions = Vec::new();
        let new = PresetRecord {
            id: PresetId::new(),
            ..PresetRecord::default()
        };
        let inputs = Self::make_preset_inputs(&new, &mut subscriptions, window, cx);
        // Typing should land in the row that was just added.
        window.focus(&inputs.name.focus_handle(cx), cx);
        self.preset_list.order.push(self.preset_inputs.len());
        self.preset_inputs.push(inputs);
        self.subscriptions.extend(subscriptions);
        self.refresh_parent_options(window, cx);
        self.refresh_valid_for_options(window, cx);
        cx.notify();
    }

    /// Add `presets` as new rows, each but one listed exactly as it would
    /// be: what a fresh install starts with, for a list saved before those
    /// changed. One whose name another preset has is added under a name of
    /// its own, which is all it may differ by — beside its id — to count as
    /// listed, so adding them twice adds nothing; a preset extending one
    /// already listed extends that one.
    fn add_presets(
        &mut self,
        presets: Vec<PresetRecord>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let listed = self.values(cx).presets;
        let row_named = |this: &Self, name: &str, cx: &Context<Self>| {
            this.preset_inputs
                .iter()
                .position(|inputs| ui::text(&inputs.name, cx) == name)
        };
        // The preset already listed in place of one of these, by its id.
        let mut listed_as: std::collections::HashMap<PresetId, PresetId> = Default::default();
        let mut subscriptions = Vec::new();
        for preset in presets {
            let preset = PresetRecord {
                parent: preset
                    .parent
                    .map(|parent| listed_as.get(&parent).cloned().unwrap_or(parent)),
                ..preset
            };
            let unnamed = |p: &PresetRecord| PresetRecord {
                id: PresetId::default(),
                name: String::new(),
                ..p.clone()
            };
            let same = listed
                .iter()
                .filter(|candidate| unnamed(candidate) == unnamed(&preset))
                .min_by_key(|candidate| candidate.name != preset.name);
            if let Some(same) = same {
                listed_as.insert(preset.id, same.id.clone());
                continue;
            }
            let mut name = preset.name.clone();
            for n in 1.. {
                if row_named(self, &name, cx).is_none() {
                    break;
                }
                name = match n {
                    1 => format!("{} (default)", preset.name),
                    n => format!("{} (default {n})", preset.name),
                };
            }
            let named = PresetRecord {
                name: name.clone(),
                ..preset.clone()
            };
            let mut inputs = Self::make_preset_inputs(&named, &mut subscriptions, window, cx);
            inputs.parent_row = preset.parent.as_ref().and_then(|parent| {
                self.preset_inputs
                    .iter()
                    .position(|inputs| inputs.id == *parent)
            });
            inputs.environments = preset
                .env_presets
                .iter()
                .map(|environment| {
                    match self
                        .env_preset_inputs
                        .iter()
                        .position(|inputs| inputs.id == *environment)
                    {
                        Some(row) => EnvChoice::Row(row),
                        None => EnvChoice::Provided(environment.clone()),
                    }
                })
                .collect();
            self.preset_list.order.push(self.preset_inputs.len());
            self.preset_inputs.push(inputs);
        }
        self.subscriptions.extend(subscriptions);
        self.refresh_parent_options(window, cx);
        self.refresh_valid_for_options(window, cx);
        cx.notify();
    }

    fn remove_preset_row(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index < self.preset_inputs.len() {
            self.preset_inputs.remove(index);
        }
        self.preset_list.order.retain(|row| *row != index);
        for row in &mut self.preset_list.order {
            if *row > index {
                *row -= 1;
            }
        }
        // Every row above the removed one has shifted down, and anything
        // pointing at those rows has to follow.
        for inputs in &mut self.preset_inputs {
            inputs.parent_row = match inputs.parent_row {
                Some(row) if row == index => None,
                Some(row) if row > index => Some(row - 1),
                other => other,
            };
        }
        for picked in [&mut self.planner_preset_row, &mut self.default_preset_row] {
            *picked = match *picked {
                Some(row) if row == index => None,
                Some(row) if row > index => Some(row - 1),
                other => other,
            };
        }
        for inputs in &mut self.env_preset_inputs {
            renumber_valid_for(&mut inputs.valid_for, ValidTarget::Preset(index));
        }
        self.refresh_parent_options(window, cx);
        self.refresh_valid_for_options(window, cx);
        cx.notify();
    }

    fn render_font_size_row(&self, cx: &Context<Self>) -> impl IntoElement {
        let base = theme::base_font_size(cx);
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(setting_label("Base font size"))
            .child(
                ui::control("font-size-dec")
                    .px_2()
                    .bg(theme::raised())
                    .border_color(theme::border())
                    .text_color(theme::fg())
                    .hover(|s| s.bg(theme::hover_bg()))
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(SettingsEvent::AdjustFontSize(-1.));
                        cx.notify();
                    }))
                    .child("-"),
            )
            .child(
                div()
                    .w_8()
                    .text_center()
                    .text_color(theme::fg())
                    .child(SharedString::from(format!("{base:.0}"))),
            )
            .child(
                ui::control("font-size-inc")
                    .px_2()
                    .bg(theme::raised())
                    .border_color(theme::border())
                    .text_color(theme::fg())
                    .hover(|s| s.bg(theme::hover_bg()))
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(SettingsEvent::AdjustFontSize(1.));
                        cx.notify();
                    }))
                    .child("+"),
            )
    }

    fn render_theme_row(&self, cx: &Context<Self>) -> impl IntoElement {
        let current = theme::mode();
        let theme_chip = |label: &'static str, mode: theme::ThemeMode, cx: &Context<Self>| {
            chip(label, current == mode)
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(SettingsEvent::SetTheme(mode));
                    cx.notify();
                }))
                .child(label)
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(setting_label("Theme"))
            .child(theme_chip("Light", theme::ThemeMode::Light, cx))
            .child(theme_chip("Dark", theme::ThemeMode::Dark, cx))
    }

    /// The agent preset at `position` in the order shown.
    fn render_preset_card(
        &self,
        position: usize,
        lifted: bool,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let index = self.preset_list.order[position];
        let inputs = &self.preset_inputs[index];
        let label = |text: &'static str| setting_label(text);
        Self::card_frame(lifted)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        self.preset_list
                            .grip(position, cx, |this| &mut this.preset_list),
                    )
                    .child(label("Name"))
                    .child(div().flex_1().min_w_0().child(ui::field(&inputs.name)))
                    .child(
                        row_button(("preset-remove", index), "×", true).on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.remove_preset_row(index, window, cx);
                            },
                        )),
                    ),
            )
            .child(
                div()
                    .flex()
                    // The command box grows downwards, so its label
                    // sits at the top rather than drifting down the
                    // side of it as the command gets longer.
                    .items_start()
                    .gap_2()
                    // Tagged so a test can measure the row: the panel
                    // around it is capped at a share of the window and
                    // is that tall whatever is in it, so the row's own
                    // height is the only place a wrap shows.
                    .debug_selector(|| "preset-command".into())
                    .child(label("Command").pt_0p5())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(ui::shell_field(&inputs.command, MAX_PRESET_COMMAND_ROWS)),
                    ),
            )
            .when(inputs.parent_row.is_none(), |card| {
                card.child(Self::render_cli_row(index, &inputs.cli))
            })
            .child(inputs.env.clone())
            .children(self.render_environments(EnvHolder::Preset(index), cx))
            .child(self.render_setup(SetupHolder::Preset(index), cx))
            .child(self.render_preset_parent_row(index, cx))
            .child(self.render_preset_options_row(index, cx))
            .into_any_element()
    }

    /// The box every preset and environment card is drawn in; `lifted`
    /// while it is being dragged.
    fn card_frame(lifted: bool) -> Div {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .rounded(theme::CORNER_RADIUS)
            .border_1()
            .border_color(if lifted {
                theme::accent()
            } else {
                theme::border()
            })
            .when(lifted, |card| card.bg(theme::raised()).shadow_lg())
    }

    /// The card at `position`, the user's or a provided one.
    fn render_env_card(
        &self,
        position: usize,
        lifted: bool,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        match self.env_list.order[position] {
            EnvSlot::Own(row) => self.render_env_preset_row(row, position, lifted, cx),
            EnvSlot::Provided(index) => {
                let provided = &self.provided_environments[index];
                Self::card_frame(lifted)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(self.env_list.grip(position, cx, |this| &mut this.env_list))
                            .child(setting_label("Name"))
                            .child(div().flex_1().text_sm().child(provided.name.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::fg_dim())
                                    .child("provided by harmonium"),
                            ),
                    )
                    .child(provided.fixed.clone())
                    .child(provided.additions.clone())
                    .when_some(provided.setup.as_ref(), |card, setup| {
                        card.child(
                            div()
                                .flex()
                                .items_start()
                                .gap_2()
                                .child(div().pt_0p5().child(setting_label("Setup")))
                                .child(
                                    div().flex_1().min_w_0().child(
                                        ui::shell_field(setup, MAX_SETUP_ROWS).readonly(true),
                                    ),
                                ),
                        )
                    })
                    .into_any_element()
            }
        }
    }

    /// One named environment: its name, what it extends, and its variables.
    ///
    /// What it extends is a row of chips rather than a dropdown, because
    /// several are allowed at once — that is the difference between these
    /// and an agent preset, which has one parent and a `Select` to pick it.
    fn render_env_preset_row(
        &self,
        row: usize,
        position: usize,
        lifted: bool,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let inputs = &self.env_preset_inputs[row];
        let mut extends = chip_box();
        let candidates = self.env_extends_options(row, cx);
        let offered = candidates.len();
        for (other, name) in candidates {
            let on = inputs.extends.contains(&other);
            extends = extends.child(
                chip(("env-extends", row * MAX_ENV_ROWS + other), on)
                    .max_w_full()
                    .truncate()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_env_extends(row, other, cx);
                    }))
                    .child(crate::text::ellipsize(&name, CHIP_LABEL_CHARS)),
            );
        }

        Self::card_frame(lifted)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(self.env_list.grip(position, cx, |this| &mut this.env_list))
                    .child(setting_label("Name"))
                    .child(div().flex_1().min_w_0().child(ui::field(&inputs.name)))
                    .child(
                        Checkbox::new(("env-preset-agents-only", row))
                            .small()
                            .checked(inputs.agents_only)
                            .label("Agents only")
                            .tooltip("Offered when starting or editing an agent, not to presets or the planner")
                            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                this.env_preset_inputs[row].agents_only = *checked;
                                cx.notify();
                            })),
                    )
                    .child(
                        row_button(("env-preset-remove", row), "×", true).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.remove_env_preset_row(row, window, cx);
                            }),
                        ),
                    ),
            )
            // Only once there is something else to extend.
            .when(offered > 0, |card| {
                card.child(labelled(setting_label("Extends"), extends))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(setting_label("Valid for"))
                    .child(
                        div().flex_1().min_w_0().child(
                            Combobox::new(&inputs.valid_for_select)
                                .small()
                                .cleanable(true)
                                .placeholder("Everything")
                                .search_placeholder("Search presets and environments"),
                        ),
                    ),
            )
            .child(inputs.env.clone())
            .child(self.render_setup(SetupHolder::Env(row), cx))
            .into_any_element()
    }

    /// An environment's setup script: the field, and — once it is longer
    /// than [`SETUP_PREVIEW_LINES`] — an ellipsis and a chevron that folds
    /// it out. Folding clips the field rather than swapping it for a label,
    /// so the first lines stay editable either way and nothing moves under
    /// the cursor when a third line becomes a fourth.
    ///
    /// A preset's says what it is handed in a tooltip on its label: unlike
    /// an environment's, it is hardly writable without knowing.
    fn render_setup(&self, holder: SetupHolder, cx: &Context<Self>) -> gpui::AnyElement {
        let (setup, open, fold_id) = match holder {
            SetupHolder::Env(row) => {
                let inputs = &self.env_preset_inputs[row];
                (&inputs.setup, inputs.setup_open, ("env-setup-fold", row))
            }
            SetupHolder::Preset(row) => {
                let inputs = &self.preset_inputs[row];
                (&inputs.setup, inputs.setup_open, ("preset-setup-fold", row))
            }
        };
        let lines = ui::text(setup, cx).lines().count();
        let long = lines > SETUP_PREVIEW_LINES;
        let folded = long && !open;
        let rem = theme::rem_size(cx);
        let preview = theme::CONTROL_LINE_HEIGHT.to_pixels(rem) * SETUP_PREVIEW_LINES as f32;
        let label = match holder {
            SetupHolder::Env(_) => setting_label("Setup").into_any_element(),
            SetupHolder::Preset(row) => setting_label("Setup")
                .id(("preset-setup-help", row))
                .tooltip(|window, cx| {
                    // Wider than a line fits: wrapped, not run off the window.
                    gpui_component::tooltip::Tooltip::new(preset_setup_help())
                        .max_w(px(560.))
                        .build(window, cx)
                })
                .into_any_element(),
        };
        // In the label column like the command, the fold beside the field's
        // first line, so a script takes the field column and nothing more.
        div()
            .flex()
            .items_start()
            .gap_2()
            .child(div().pt_0p5().child(label))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .when(folded, |field| field.max_h(preview).overflow_hidden())
                    .child(ui::shell_field(setup, MAX_SETUP_ROWS)),
            )
            .when(long, |row| {
                row.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme::fg_dim())
                                .child(if folded {
                                    format!("… {lines} lines")
                                } else {
                                    format!("{lines} lines")
                                }),
                        )
                        .child(chevron_button(fold_id, folded).on_click(cx.listener(
                            move |this, _, _, cx| {
                                let open = match holder {
                                    SetupHolder::Env(row) => {
                                        &mut this.env_preset_inputs[row].setup_open
                                    }
                                    SetupHolder::Preset(row) => {
                                        &mut this.preset_inputs[row].setup_open
                                    }
                                };
                                *open = !*open;
                                cx.notify();
                            },
                        ))),
                )
            })
            .into_any_element()
    }

    /// The rows `row` could extend, with their names: not itself, and not a
    /// row with nothing to call it — that one is dropped on save, so
    /// extending it would extend nothing.
    ///
    /// An agents-only row is offered only to another agents-only one: built
    /// into one that is not, it would reach the presets through that one.
    /// A row valid only for some things is offered only to an environment
    /// among them. What `row` already extends stays, for the reason
    /// [`Self::environment_options`] keeps it.
    fn env_extends_options(&self, row: usize, cx: &App) -> Vec<(usize, String)> {
        let inputs = &self.env_preset_inputs[row];
        self.env_preset_inputs
            .iter()
            .enumerate()
            .filter(|(other, candidate)| {
                *other != row
                    && (inputs.extends.contains(other)
                        || ((!candidate.agents_only || inputs.agents_only)
                            && (candidate.valid_for.is_empty()
                                || candidate.valid_for.contains(&ValidTarget::Env(row)))))
            })
            .map(|(other, candidate)| (other, candidate.name.read(cx).value().trim().to_string()))
            .filter(|(_, name)| !name.is_empty())
            .collect()
    }

    fn toggle_env_extends(&mut self, row: usize, other: usize, cx: &mut Context<Self>) {
        let Some(inputs) = self.env_preset_inputs.get_mut(row) else {
            return;
        };
        if let Some(at) = inputs.extends.iter().position(|held| *held == other) {
            inputs.extends.remove(at);
        } else {
            inputs.extends.push(other);
        }
        cx.notify();
    }

    fn add_env_preset_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut subscriptions = Vec::new();
        let inputs = EnvPresetInputs {
            name: Self::make_env_name_input("", &mut subscriptions, window, cx),
            id: EnvId::new(),
            env: cx.new(|cx| EnvEditor::new("Env", &[], window, cx)),
            extends: Vec::new(),
            agents_only: false,
            valid_for: Vec::new(),
            valid_for_select: Self::make_valid_for_select(&mut subscriptions, window, cx),
            setup: shell_area("Setup (bash, run before an agent starts)", "", window, cx),
            setup_open: false,
        };
        window.focus(&inputs.name.focus_handle(cx), cx);
        self.env_list
            .order
            .push(EnvSlot::Own(self.env_preset_inputs.len()));
        self.env_preset_inputs.push(inputs);
        self.subscriptions.extend(subscriptions);
        self.refresh_valid_for_options(window, cx);
        cx.notify();
    }

    /// Ask, then drop the row — and renumber what the others extend, since
    /// those are row indices and everything after this one shifts down.
    fn remove_env_preset_row(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let name = self
            .env_preset_inputs
            .get(row)
            .map(|inputs| inputs.name.read(cx).value().trim().to_string())
            .unwrap_or_default();
        let question = if name.is_empty() {
            "Remove this environment?".to_string()
        } else {
            format!("Remove “{name}”?")
        };
        confirm(
            question,
            Some("Agents extending it stop doing so when settings are saved.".into()),
            "Remove",
            None,
            move |this: &mut Self, answer, window, cx| {
                if !answer.confirmed || row >= this.env_preset_inputs.len() {
                    return;
                }
                this.env_preset_inputs.remove(row);
                this.env_list
                    .order
                    .retain(|slot| *slot != EnvSlot::Own(row));
                for slot in &mut this.env_list.order {
                    if let EnvSlot::Own(other) = slot {
                        if *other > row {
                            *other -= 1;
                        }
                    }
                }
                let holders = this
                    .preset_inputs
                    .iter_mut()
                    .map(|inputs| &mut inputs.environments)
                    .chain([&mut this.planner_environments]);
                for environments in holders {
                    environments.retain(|choice| *choice != EnvChoice::Row(row));
                    for choice in environments.iter_mut() {
                        if let EnvChoice::Row(other) = choice {
                            if *other > row {
                                *other -= 1;
                            }
                        }
                    }
                }
                for inputs in &mut this.env_preset_inputs {
                    inputs.extends.retain(|other| *other != row);
                    for other in &mut inputs.extends {
                        if *other > row {
                            *other -= 1;
                        }
                    }
                    renumber_valid_for(&mut inputs.valid_for, ValidTarget::Env(row));
                }
                this.refresh_valid_for_options(window, cx);
                cx.notify();
            },
            window,
            cx,
        );
    }

    fn environments_of(&mut self, holder: EnvHolder) -> &mut Vec<EnvChoice> {
        match holder {
            EnvHolder::Preset(row) => &mut self.preset_inputs[row].environments,
            EnvHolder::Planner => &mut self.planner_environments,
        }
    }

    /// The environments `holder` could extend, with their names: every
    /// named environment row, then those harmonium provides.
    ///
    /// An agents-only row, and one not valid for `holder`'s preset, is left
    /// out unless `holder` already extends it: then it stays, so what the preset carries is still in sight and taken
    /// off by hand, never dropped behind the user's back.
    fn environment_options(&self, holder: EnvHolder, cx: &App) -> Vec<(EnvChoice, String)> {
        let held = self.held_environments(holder);
        let preset = match holder {
            EnvHolder::Preset(row) => Some(row),
            EnvHolder::Planner => self.planner_preset_row,
        };
        self.env_list
            .order
            .iter()
            .filter_map(|slot| match *slot {
                EnvSlot::Own(other) => {
                    let inputs = &self.env_preset_inputs[other];
                    let offered = held.contains(&EnvChoice::Row(other))
                        || (!inputs.agents_only && self.env_valid_for_preset(other, preset));
                    let name = inputs.name.read(cx).value().trim().to_string();
                    (offered && !name.is_empty()).then_some((EnvChoice::Row(other), name))
                }
                EnvSlot::Provided(index) => {
                    let provided = &self.provided_environments[index];
                    let choice = EnvChoice::Provided(provided.id.clone());
                    Some((choice, provided.name.to_string()))
                }
            })
            .collect()
    }

    fn held_environments(&self, holder: EnvHolder) -> &Vec<EnvChoice> {
        match holder {
            EnvHolder::Preset(row) => &self.preset_inputs[row].environments,
            EnvHolder::Planner => &self.planner_environments,
        }
    }

    /// The environments `holder` extends, as chips that toggle; see
    /// [`Self::environment_options`]. Nothing when there are none to offer.
    fn render_environments(
        &self,
        holder: EnvHolder,
        cx: &Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let offered = self.environment_options(holder, cx);
        if offered.is_empty() {
            return None;
        }
        let mut chips = chip_box();
        let held = self.held_environments(holder);
        let id = match holder {
            EnvHolder::Preset(row) => row + 1,
            EnvHolder::Planner => 0,
        };
        for (index, (choice, name)) in offered.into_iter().enumerate() {
            let on = held.contains(&choice);
            chips = chips.child(
                chip(("environment-chip", id * MAX_ENV_ROWS + index), on)
                    .max_w_full()
                    .truncate()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let held = this.environments_of(holder);
                        match held.iter().position(|other| *other == choice) {
                            Some(at) => {
                                held.remove(at);
                            }
                            None => held.push(choice.clone()),
                        }
                        cx.notify();
                    }))
                    .child(crate::text::ellipsize(&name, CHIP_LABEL_CHARS)),
            );
        }
        Some(labelled(setting_label("Environments"), chips).into_any_element())
    }

    /// How the preset's CLI takes what harmonium appends to its command, all
    /// on one line: each is a word or two, and more rows of them would bury
    /// the command they belong to. Each label says on hover what its flag is
    /// for; left empty, a flag is the default agent's, which the placeholder
    /// shows.
    fn render_cli_row(row: usize, cli: &CliInputs) -> gpui::AnyElement {
        const LABELS: [&str; 5] = [
            "Prompt Arg",
            "Resume Arg",
            "One-shot Arg",
            "Model Arg",
            "Planner Model",
        ];
        let mut line = div()
            .flex()
            .items_center()
            .gap_2()
            .debug_selector(|| "preset-cli".into());
        for (at, (input, text)) in cli.all().into_iter().zip(LABELS).enumerate() {
            let help = CLI_HELP[at];
            // The first lines up with the labels above; the rest only take
            // what their word needs, or they would not fit.
            let label = if at == 0 {
                setting_label(text)
            } else {
                div()
                    .flex_none()
                    .text_color(theme::fg_dim())
                    .text_xs()
                    .child(text)
            };
            line = line
                .child(
                    label
                        .id(SharedString::from(format!("preset-cli-{row}-{text}")))
                        .tooltip(move |window, cx| {
                            gpui_component::tooltip::Tooltip::new(help).build(window, cx)
                        }),
                )
                .child(div().flex_1().min_w_0().child(ui::field(input)));
        }
        line.into_any_element()
    }

    /// Picks which preset row `row` extends.
    /// A chain that loops back on itself is caught when the preset is
    /// resolved, which is the only place the whole chain is known.
    ///
    /// A preset that sets its own CLI flags cannot extend: those are only
    /// shown, and saved, on one extending nothing, so picking a parent would
    /// hide them and drop them. Emptying them unlocks it, and hovering says
    /// so.
    fn render_preset_parent_row(&self, row: usize, cx: &Context<Self>) -> gpui::AnyElement {
        let inputs = &self.preset_inputs[row];
        let locked =
            inputs.parent_row.is_none() && inputs.cli.value(cx) != state::AgentCli::default();
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(setting_label("Extends"))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    // No clear button: "Nothing" is already in the list, and
                    // a second way to say it would be one too many.
                    .id(("preset-parent", row))
                    .child(
                        Select::new(&inputs.parent)
                            .small()
                            .cleanable(false)
                            .disabled(locked),
                    )
                    .when(locked, |field| {
                        field.tooltip(|window, cx| {
                            gpui_component::tooltip::Tooltip::new(
                                "This preset sets its own prompt, resume, one-shot or model \
                                 flags. Only a preset extending nothing can: empty them to \
                                 extend another, which then supplies them.",
                            )
                            .build(window, cx)
                        })
                    }),
            )
            .into_any_element()
    }

    /// Whether preset row `row` is a template, and whether it may be
    /// preselected for a new task.
    fn render_preset_options_row(&self, row: usize, cx: &Context<Self>) -> gpui::AnyElement {
        let inputs = &self.preset_inputs[row];
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(setting_label("Options"))
            .child(
                Checkbox::new(("preset-template", row))
                    .small()
                    .checked(inputs.template)
                    .label("Template")
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        this.preset_inputs[row].template = *checked;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id(("preset-never-default-help", row))
                    .ml_4()
                    .tooltip(|window, cx| {
                        gpui_component::tooltip::Tooltip::new(
                            "Never what a new task opens on, as the default or as the \
                             last one used: for a preset that may be unsafe, which only \
                             runs when picked on purpose.",
                        )
                        .build(window, cx)
                    })
                    .child(
                        Checkbox::new(("preset-never-default", row))
                            .small()
                            .checked(inputs.never_default)
                            .label("Never preselect")
                            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                this.preset_inputs[row].never_default = *checked;
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element()
    }

    /// The planner model the preset selected for the planner sets itself, as
    /// typed in its row — which the planner runs with over the settings'
    /// own.
    fn planner_preset_own_model(&self, cx: &App) -> Option<String> {
        let inputs = self.preset_inputs.get(self.planner_preset_row?)?;
        Some(ui::text(&inputs.cli.planner_model, cx)).filter(|model| !model.trim().is_empty())
    }

    /// Picks which agent preset the planner runs through, or the spawn
    /// dialog opens on: `pick` is which of the two. Reads the preset *rows*
    /// rather than the saved list, so a name edited in this same visit is
    /// what you choose from.
    fn render_preset_pick_row(&self, pick: PresetPick, cx: &Context<Self>) -> gpui::AnyElement {
        let (id, label, none_label, selected) = match pick {
            PresetPick::Planner => (
                "planner-preset",
                "Preset",
                match state::default_agent().command {
                    "" => "None".to_string(),
                    agent => format!("Default ({agent})"),
                },
                self.planner_preset_row,
            ),
            PresetPick::Spawn => (
                "default-preset",
                "Spawn with",
                "Last used".to_string(),
                self.default_preset_row,
            ),
        };
        let preset_chip = |label: SharedString, row: Option<usize>, cx: &Context<Self>| {
            chip((id, row.map(|r| r + 1).unwrap_or(0)), row == selected)
                // A long preset name must not widen the dialog past the
                // window: the chip is capped and its label ellipsized.
                .max_w_full()
                .truncate()
                .on_click(cx.listener(move |this, _, _, cx| {
                    match pick {
                        PresetPick::Planner => this.planner_preset_row = row,
                        PresetPick::Spawn => this.default_preset_row = row,
                    }
                    cx.notify();
                }))
                .child(label)
        };
        let mut row = chip_box().child(preset_chip(none_label.into(), None, cx));
        for &index in &self.preset_list.order {
            let inputs = &self.preset_inputs[index];
            // A template is a fragment to extend, not a command to run, and
            // one never to be preselected cannot be the spawn default.
            if inputs.template || (pick == PresetPick::Spawn && inputs.never_default) {
                continue;
            }
            let name = inputs.name.read(cx).value().trim().to_string();
            let command = inputs.command.read(cx).value().trim().to_string();
            if name.is_empty() && command.is_empty() {
                continue;
            }
            let label = if name.is_empty() { command } else { name };
            row = row.child(preset_chip(
                crate::text::ellipsize(&label, CHIP_LABEL_CHARS).into(),
                Some(index),
                cx,
            ));
        }
        labelled(setting_label(label), row).into_any_element()
    }
}

/// Which preset choice a row of chips in the settings dialog makes.
#[derive(Clone, Copy, PartialEq)]
enum PresetPick {
    Planner,
    Spawn,
}

impl FirstFocus for SettingsView {
    /// The view itself: it opens on a page of choices, not on a field.
    fn first_focus(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// What the settings view shows to the right of its sidebar.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum SettingsPage {
    General,
    /// Presets, environments and the planner: everything about what an
    /// agent runs.
    Agents,
    /// An extension's section, by its index in `extra_sections`.
    Extension(usize),
    /// The build, its license and the third-party notices.
    About,
}

impl SettingsPage {
    fn title(self, view: &SettingsView) -> SharedString {
        match self {
            Self::General => "General".into(),
            Self::Agents => "Agents".into(),
            Self::About => "About".into(),
            Self::Extension(index) => view
                .extra_sections
                .get(index)
                .map(|(title, _)| title.clone())
                .unwrap_or_default(),
        }
    }
}

impl SettingsView {
    pub fn show_page(&mut self, page: SettingsPage, cx: &mut Context<Self>) {
        self.page = page;
        cx.notify();
    }

    /// The pages, grouped as the sidebar lists them: harmonium's own without
    /// a label, then the extensions'.
    fn page_groups(&self) -> Vec<(Option<&'static str>, Vec<SettingsPage>)> {
        let mut groups = vec![(None, vec![SettingsPage::General, SettingsPage::Agents])];
        if !self.extra_sections.is_empty() {
            groups.push((
                Some("Extensions"),
                (0..self.extra_sections.len())
                    .map(SettingsPage::Extension)
                    .collect(),
            ));
        }
        groups.push((Some("Harmonium"), vec![SettingsPage::About]));
        groups
    }

    fn render_sidebar(&self, cx: &Context<Self>) -> impl IntoElement {
        use gpui_component::sidebar::{Sidebar, SidebarMenu, SidebarMenuItem};
        let groups = self.page_groups().into_iter().map(|(label, pages)| {
            PageGroup::new(
                label,
                SidebarMenu::new().children(pages.into_iter().map(|page| {
                    SidebarMenuItem::new(page.title(self))
                        .active(page == self.page)
                        .on_click(cx.listener(move |this, _, _, cx| this.show_page(page, cx)))
                })),
            )
        });
        Sidebar::new("settings-sidebar")
            .collapsible(false)
            .w(theme::rem_size(cx) * 14.)
            .header(
                div()
                    .flex_1()
                    .text_lg()
                    .text_color(theme::fg())
                    .child("Settings"),
            )
            .children(groups)
    }

    fn render_page(&self, cx: &Context<Self>) -> Vec<gpui::AnyElement> {
        // A heading within a page, with what it is about under it if that
        // needs saying. The first one sits right under the page's title.
        let section = |text: &'static str, about: Option<&'static str>, first: bool| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .when(!first, |s| s.mt_4())
                .child(
                    div()
                        .text_color(theme::fg())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(text),
                )
                .children(
                    about.map(|about| div().text_color(theme::fg_dim()).text_xs().child(about)),
                )
                .into_any_element()
        };
        let field = |text: &'static str, input: &Entity<InputState>| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(setting_label(text))
                .child(div().flex_1().min_w_0().child(ui::field(input)))
                .into_any_element()
        };
        match self.page {
            SettingsPage::General => vec![
                section("Appearance", None, true),
                self.render_font_size_row(cx).into_any_element(),
                self.render_theme_row(cx).into_any_element(),
                section("Fonts", None, false),
                field("Terminal", &self.terminal_font),
                field("UI", &self.ui_font),
                section("Sidebar", None, false),
                Checkbox::new("raise-project-on-turn-finish")
                    .small()
                    .checked(self.raise_project_on_turn_finish)
                    .label("Move a project to the top when an agent finishes a turn")
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.raise_project_on_turn_finish = *checked;
                        cx.notify();
                    }))
                    .into_any_element(),
            ],
            SettingsPage::Agents => {
                let mut rows = vec![
                    section(
                        "Presets",
                        Some("The task description is appended to the command, after the prompt flag if there is one. Env holds variables given to the agent, its resumes and its shell tabs. Use claude-isol for sandboxed runs (github.com/tehrengruber/claude-container-isolation)."),
                        true,
                    ),
                    self.render_preset_pick_row(PresetPick::Spawn, cx),
                    self.preset_list
                        .render(cx, |this| &mut this.preset_list, |position, lifted| {
                            self.render_preset_card(position, lifted, cx)
                        })
                        .into_any_element(),
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            ui::control("preset-add")
                                .px_2()
                                .text_color(theme::accent())
                                .hover(|s| s.bg(theme::hover_bg()))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.add_preset_row(window, cx);
                                }))
                                .child("+ Add preset"),
                        )
                        .child(
                            ui::control("preset-add-defaults")
                                .px_2()
                                .text_color(theme::accent())
                                .hover(|s| s.bg(theme::hover_bg()))
                                .tooltip(help(
                                    "Add the presets harmonium starts with, each \
                                     unless it is listed exactly so already",
                                ))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.add_presets(state::default_presets(), window, cx);
                                }))
                                .child("+ Add default presets"),
                        )
                        .into_any_element(),
                    section(
                        "Environments",
                        Some("Named sets of variables an agent can be given several of, each able to build on others. Applied ahead of the agent's own environment, in the order listed here, and re-read on every session start — so a fix here reaches every agent extending it."),
                        false,
                    ),
                    self.env_list
                        .render(cx, |this| &mut this.env_list, |position, lifted| {
                            self.render_env_card(position, lifted, cx)
                        })
                        .into_any_element(),
                    ui::control("env-preset-add")
                        .px_2()
                        .text_color(theme::accent())
                        .hover(|s| s.bg(theme::hover_bg()))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.add_env_preset_row(window, cx);
                        }))
                        .child("+ Add environment")
                        .into_any_element(),
                    section(
                        "Planner",
                        Some("Derives the branch and agent name from the task description."),
                        false,
                    ),
                    self.render_preset_pick_row(PresetPick::Planner, cx),
                ];
                rows.extend(self.render_environments(EnvHolder::Planner, cx));
                rows.push(
                    div()
                        .flex()
                        .items_start()
                        .gap_2()
                        .child(setting_label("Command").pt_0p5())
                        .child(div().flex_1().min_w_0().child(ui::shell_field(
                            &self.planner_command,
                            MAX_PRESET_COMMAND_ROWS,
                        )))
                        .into_any_element(),
                );
                rows.push(field("Model", &self.planner_model));
                if !self.planner_command.read(cx).value().trim().is_empty() {
                    rows.push(
                        div()
                            .pl(FIELD_INDENT)
                            .text_color(theme::fg_dim())
                            .text_xs()
                            .child("The model is unused while a command is set.")
                            .into_any_element(),
                    );
                }
                if let Some(model) = self.planner_preset_own_model(cx) {
                    rows.push(
                        div()
                            .pl(FIELD_INDENT)
                            .text_color(theme::fg_dim())
                            .text_xs()
                            .child(format!(
                                "The planner's preset names its own model, {model}, \
                                 which it runs with instead."
                            ))
                            .into_any_element(),
                    );
                }
                rows
            }
            SettingsPage::Extension(index) => self
                .extra_sections
                .get(index)
                .map(|(_, view)| view.clone().into_any_element())
                .into_iter()
                .collect(),
            SettingsPage::About => vec![self.about.clone().into_any_element()],
        }
    }
}

/// A group of pages in the settings' sidebar. The library's own group
/// draws its label a size below the entries under it, which read as a
/// mismatch; this one labels it at their size, dimmed.
#[derive(Clone)]
struct PageGroup {
    label: Option<SharedString>,
    menu: gpui_component::sidebar::SidebarMenu,
}

impl PageGroup {
    fn new(label: Option<&'static str>, menu: gpui_component::sidebar::SidebarMenu) -> Self {
        Self {
            label: label.map(SharedString::from),
            menu,
        }
    }
}

impl gpui_base::component_traits::Collapsible for PageGroup {
    // The settings' sidebar never collapses.
    fn collapsed(self, _: bool) -> Self {
        self
    }

    fn is_collapsed(&self) -> bool {
        false
    }
}

impl gpui_component::sidebar::SidebarItem for PageGroup {
    fn render(
        self,
        id: impl Into<ElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> impl IntoElement {
        let id = id.into();
        div()
            .flex()
            .flex_col()
            .children(self.label.map(|label| {
                div()
                    .px_2()
                    // The space between groups is above each label, so
                    // that a label sits with what it names.
                    .pt_4()
                    .pb_1()
                    .text_sm()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme::fg_dim())
                    .child(label)
            }))
            .child(self.menu.render(id, window, cx))
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A drag let go off a list puts the order back.
        self.env_list.settle(cx);
        self.preset_list.settle(cx);
        let page = self.page;
        // The whole window: the pages on the left, gpui-component's own
        // sidebar, and the one picked on the right — its title, what it
        // holds scrolling, and the buttons that end the visit under it.
        div()
            .id("settings-view")
            .key_context(
                gpui::KeyContext::parse(&format!("{SETTINGS_CONTEXT} {FORM_CONTEXT}"))
                    .expect("two identifiers"),
            )
            .on_action(cx.listener(|_, _: &Submit, _, cx| cx.emit(SettingsEvent::Save)))
            .on_action(cx.listener(|_, _: &LeaveSettings, _, cx| cx.emit(SettingsEvent::Cancel)))
            // Wherever the keyboard is, the page shown.
            .on_action(cx.listener(|this, _: &PageUp, _, cx| {
                this.body_scroll.page(false);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &PageDown, _, cx| {
                this.body_scroll.page(true);
                cx.notify();
            }))
            // Focus target of last resort: with no field to hold the
            // keyboard, it would fall back to a terminal that isn't shown.
            .track_focus(&self.focus_handle)
            .flex()
            .size_full()
            .bg(theme::surface())
            .debug_selector(|| "settings-view".into())
            .child(self.render_sidebar(cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .gap_2()
                    .p_4()
                    .child(
                        div()
                            .text_color(theme::fg())
                            .text_lg()
                            .debug_selector(|| "settings-page-title".into())
                            .child(page.title(self)),
                    )
                    .child(
                        dialog_body("settings-body", SETTINGS_WIDTH)
                            .wheel_scrolls_body()
                            .track_scroll(&self.body_scroll)
                            .children(self.render_page(cx)),
                    )
                    .child(dialog_buttons(
                        "Save",
                        "Cancel",
                        cx,
                        |_, _, cx| cx.emit(SettingsEvent::Cancel),
                        |_, _, cx| cx.emit(SettingsEvent::Save),
                    )),
            )
    }
}

#[cfg(test)]
mod tests {
    /// The floor for a dialog's rows has to fit *inside* the dialog. The
    /// shell pads 24px a side, so one asking for 26 rems has 26 rems minus
    /// fifty to put rows in, and a floor above that overflows by the
    /// difference — a scrollbar drawn across the last row at every window
    /// size, which is what the spawn dialog looked like when the floor was
    /// measured against the panel instead of its inside.
    ///
    /// Checked here rather than through a rendered dialog because the
    /// margin is pixels, and only the narrow dialogs show it: a dialog that
    /// follows the window has so much room that the floor never binds.
    #[gpui::test]
    fn a_dialogs_floor_fits_inside_it(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            for (name, width) in [("confirm", CONFIRM_WIDTH), ("search", SEARCH_WIDTH)] {
                let DialogWidth::Rems(rems) = width else {
                    continue;
                };
                let rem = f32::from(theme::rem_size(cx));
                let room = rem * rems - f32::from(DIALOG_SHELL_H_CHROME);
                let floor = f32::from(min_content_width(width, cx));
                assert!(
                    floor <= room,
                    "the {name} dialog asks its rows for {floor}px inside {room}px of room"
                );
            }
        });
    }

    use super::*;
    use crate::state::SettingsRecord;

    /// A settings dialog over one preset with `env`, in a window shaped like
    /// the real one: gpui-component's `Root` owns "a dialog is open", so the
    /// confirmation raised from inside this one has somewhere to go.
    fn settings_over(
        cx: &mut gpui::TestAppContext,
        env: state::Env,
    ) -> (Entity<SettingsView>, &mut gpui::VisualTestContext) {
        cx.update(gpui_component::init);
        let settings = SettingsRecord {
            presets: vec![PresetRecord {
                id: "preset".into(),
                name: "preset".into(),
                command: "claude".into(),
                resume_command: None,
                env,
                parent: None,
                template: false,
                never_default: false,
                env_presets: Vec::new(),
                cli: Default::default(),
                setup: Default::default(),
            }],
            ..SettingsRecord::default()
        };
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let dialog = cx.new(|cx| SettingsView::new(&settings, window, cx));
            *keep.borrow_mut() = Some(dialog.clone());
            gpui_component::Root::new(gpui::AnyView::from(dialog), window, cx)
        });
        let dialog = holder.borrow().clone().expect("the dialog was built");
        (dialog, cx)
    }

    /// What an agent with a command of its own runs.
    fn own(command: &str, env: &str) -> Runs {
        Runs::Own {
            command: command.into(),
            env: state::test_env(env),
            cli: Default::default(),
            setup: Default::default(),
        }
    }

    /// An agent dialog over `presets`, in a window shaped like the real one.
    fn agent_over(
        cx: &mut gpui::TestAppContext,
        presets: Vec<PresetRecord>,
    ) -> (Entity<AgentDialog>, &mut gpui::VisualTestContext) {
        agent_over_with(cx, presets, Vec::new())
    }

    fn agent_over_with(
        cx: &mut gpui::TestAppContext,
        presets: Vec<PresetRecord>,
        env_presets: Vec<EnvPresetRecord>,
    ) -> (Entity<AgentDialog>, &mut gpui::VisualTestContext) {
        cx.update(gpui_component::init);
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let dialog = cx.new(|cx| AgentDialog::new(&presets, &env_presets, window, cx));
            *keep.borrow_mut() = Some(dialog.clone());
            gpui_component::Root::new(gpui::AnyView::from(dialog), window, cx)
        });
        let dialog = holder.borrow().clone().expect("the dialog was built");
        (dialog, cx)
    }

    /// The presets the agent dialog offers, one a template the other extends.
    fn site_presets() -> Vec<PresetRecord> {
        let preset = |name: &str, command: &str, env: &str, parent: Option<&str>| PresetRecord {
            id: name.into(),
            name: name.into(),
            command: command.into(),
            resume_command: None,
            env: state::test_env(env),
            parent: parent.map(PresetId::from),
            template: parent.is_none(),
            never_default: false,
            env_presets: if parent.is_some() {
                vec!["cluster".into()]
            } else {
                Vec::new()
            },
            cli: Default::default(),
            setup: Default::default(),
        };
        vec![
            preset(
                "site base",
                "slurm-run $SITE_HOST",
                "SALLOC_ACCOUNT=proj01",
                None,
            ),
            preset(
                "site gpu",
                &format!("${} -- claude-isol", state::PARENT_COMMAND_VAR),
                "SITE_HOST=gpu01",
                Some("site base"),
            ),
        ]
    }

    /// Two environments of one name are two chips: clicking one ticks that
    /// one, not every environment the name would have stood for.
    #[gpui::test]
    fn clicking_one_of_two_environments_of_one_name_ticks_only_it(cx: &mut gpui::TestAppContext) {
        let env = |id: &str| EnvPresetRecord {
            id: id.into(),
            name: "scratch".into(),
            ..EnvPresetRecord::default()
        };
        let (dialog, cx) = agent_over_with(cx, site_presets(), vec![env("1"), env("2")]);
        cx.update(|window, cx| {
            dialog.update(cx, |dialog, cx| {
                dialog.set_values("agent", &Runs::Preset("site gpu".into()), &[], window, cx)
            })
        });
        cx.run_until_parked();
        let click = |chip: &'static str, cx: &mut gpui::VisualTestContext| {
            let chip = cx.debug_bounds(chip).expect("the chip is drawn").center();
            cx.simulate_click(chip, gpui::Modifiers::default());
            dialog.read_with(cx, |dialog, cx| dialog.values(cx).env_presets)
        };
        assert_eq!(click("env-preset:2", cx), ["2"]);
        assert_eq!(click("env-preset:1", cx), ["2", "1"]);
        assert_eq!(click("env-preset:2", cx), ["1"]);
    }

    /// Picking a preset, on an agent with a command of its own, asks, and
    /// agreeing makes it follow the preset — by id, not by copying what the preset says now —
    /// and the command and environment it had are given up with it.
    #[gpui::test]
    fn using_a_preset_makes_the_agent_follow_it(cx: &mut gpui::TestAppContext) {
        let (dialog, cx) = agent_over(cx, site_presets());
        cx.update(|window, cx| {
            dialog.update(cx, |dialog, cx| {
                dialog.set_values("agent", &own("claude", "KEEP=me"), &[], window, cx)
            })
        });

        // The template is a fragment, not something to run.
        dialog.update(cx, |dialog, _| {
            assert_eq!(
                dialog.presets.len(),
                1,
                "only the spawnable preset is offered"
            );
        });

        // Picking asks before the agent's own command is dropped. Emitted
        // through the select rather than set on the dialog, so the handler
        // that decides what a pick does is the one under test.
        let select = dialog.read_with(cx, |dialog, _| dialog.preset.clone());
        select.update(cx, |_, cx| {
            cx.emit(SelectEvent::<SearchableVec<PresetOption>>::Confirm(Some(0)))
        });
        cx.run_until_parked();
        assert!(
            cx.update(|window, cx| window.has_active_dialog(cx)),
            "the command was dropped without asking"
        );
        let untouched = dialog.read_with(cx, |dialog, cx| dialog.values(cx));
        assert_eq!(untouched.runs, own("claude", "KEEP=me"));

        // Agreeing is what switches it.
        dialog.update(cx, |dialog, cx| dialog.use_preset(cx));
        let used = dialog.read_with(cx, |dialog, cx| dialog.values(cx));
        assert_eq!(used.runs, Runs::Preset("site gpu".into()));
        assert_eq!(
            used.env_presets,
            ["cluster"],
            "the preset's environments come ticked"
        );
    }

    /// Customize is the way out of a preset: the agent gets a command and an
    /// environment of its own, starting from what the preset resolves to —
    /// its ancestors' command spliced in and their environment in front of
    /// its own, since a command full of `$VAR`s and no environment to resolve
    /// them is not a working agent.
    #[gpui::test]
    fn customizing_turns_the_preset_into_the_agents_own_command(cx: &mut gpui::TestAppContext) {
        let (dialog, cx) = agent_over(cx, site_presets());
        cx.update(|window, cx| {
            dialog.update(cx, |dialog, cx| {
                dialog.set_values("agent", &Runs::Preset("site gpu".into()), &[], window, cx)
            })
        });
        let linked = dialog.read_with(cx, |dialog, cx| dialog.values(cx));
        assert_eq!(linked.runs, Runs::Preset("site gpu".into()));

        cx.update(|window, cx| dialog.update(cx, |dialog, cx| dialog.customize(window, cx)));
        let customized = dialog.read_with(cx, |dialog, cx| dialog.values(cx));
        assert_eq!(
            customized.runs,
            own(
                "slurm-run $SITE_HOST -- claude-isol",
                "SALLOC_ACCOUNT=proj01 SITE_HOST=gpu01"
            ),
            "the chain is flattened into the agent's own"
        );
    }

    /// An agent following a preset that has since been removed keeps its
    /// name — the dialog says it is gone rather than quietly showing another
    /// — and has nothing to customize from.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn a_removed_preset_is_kept_and_cannot_be_customized(cx: &mut gpui::TestAppContext) {
        let (dialog, cx) = agent_over(cx, site_presets());
        cx.update(|window, cx| {
            dialog.update(cx, |dialog, cx| {
                dialog.set_values("agent", &Runs::Preset("gone".into()), &[], window, cx)
            })
        });
        cx.update(|window, cx| dialog.update(cx, |dialog, cx| dialog.customize(window, cx)));
        let values = dialog.read_with(cx, |dialog, cx| dialog.values(cx));
        assert_eq!(values.runs, Runs::Preset("gone".into()));
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("agent-customize").is_none(),
            "a Customize button with nothing behind it"
        );

        // Picking one in the dropdown is how it is given another.
        let select = dialog.read_with(cx, |dialog, _| dialog.preset.clone());
        select.update(cx, |_, cx| {
            cx.emit(SelectEvent::<SearchableVec<PresetOption>>::Confirm(Some(0)))
        });
        cx.run_until_parked();
        let values = dialog.read_with(cx, |dialog, cx| dialog.values(cx));
        assert_eq!(values.runs, Runs::Preset("site gpu".into()));
        assert!(cx.debug_bounds("agent-customize").is_some());
    }

    /// A row saved under another name than it opened with keeps its id, so
    /// what follows it still does; a removed row and a new one do not share
    /// one — even when the new one takes the removed one's place and name.
    #[gpui::test]
    fn a_renamed_preset_row_keeps_its_id_and_a_new_one_does_not_take_it(
        cx: &mut gpui::TestAppContext,
    ) {
        let (dialog, cx) = settings_over(cx, state::Env::default());
        let unchanged = dialog.read_with(cx, |dialog, cx| dialog.values(cx));
        let id = unchanged.presets[0].id.clone();

        let name = dialog.read_with(cx, |dialog, _| dialog.preset_inputs[0].name.clone());
        cx.update(|window, cx| {
            name.update(cx, |state, cx| {
                state.set_value("renamed".to_string(), window, cx)
            })
        });
        let renamed = dialog.read_with(cx, |dialog, cx| dialog.values(cx));
        assert_eq!(renamed.presets[0].name, "renamed");
        assert_eq!(renamed.presets[0].id, id);

        cx.update(|window, cx| {
            dialog.update(cx, |dialog, cx| {
                dialog.remove_preset_row(0, window, cx);
                dialog.add_preset_row(window, cx);
                let name = dialog.preset_inputs[0].name.clone();
                name.update(cx, |state, cx| {
                    state.set_value("preset".to_string(), window, cx)
                });
            })
        });
        let replaced = dialog.read_with(cx, |dialog, cx| dialog.values(cx));
        assert_eq!(replaced.presets.len(), 1);
        assert_ne!(replaced.presets[0].id, id);
    }

    /// The default presets are added but for those listed exactly so; one
    /// whose name is taken gets its own, and a preset extending it extends
    /// the one added.
    #[gpui::test]
    fn default_presets_are_added_unless_listed_as_they_are(cx: &mut gpui::TestAppContext) {
        let (dialog, cx) = settings_over(cx, state::Env::default());
        let listed = dialog.read_with(cx, |dialog, cx| dialog.values(cx).presets);
        // Ids of their own, as `state::default_presets` gives them.
        let preset = |name: &str, command: &str, parent: Option<&str>| PresetRecord {
            id: format!("default {name}").into(),
            name: name.into(),
            command: command.into(),
            parent: parent.map(|parent| format!("default {parent}").into()),
            env_presets: vec!["harmonium".into()],
            ..PresetRecord::default()
        };
        let defaults = vec![
            PresetRecord {
                id: "default listed".into(),
                ..listed[0].clone()
            },
            preset("preset", "claude --other", None),
            preset("child", "$HARMONIUM_PARENT_PRESET_CMD --x", Some("preset")),
        ];
        let add = |defaults: &[PresetRecord], cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                dialog.update(cx, |dialog, cx| {
                    dialog.add_presets(defaults.to_vec(), window, cx)
                })
            });
            dialog.read_with(cx, |dialog, cx| dialog.values(cx))
        };
        // The first is listed as it is; the second's name is taken.
        let values = add(&defaults, cx);
        let name_of = |id: &PresetId| {
            let parent = values.presets.iter().find(|p| p.id == *id);
            parent.map(|parent| parent.name.as_str())
        };
        let summary: Vec<(&str, &str, Option<&str>)> = values
            .presets
            .iter()
            .map(|p| {
                let parent = p.parent.as_ref().and_then(name_of);
                (p.name.as_str(), p.command.as_str(), parent)
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("preset", "claude", None),
                ("preset (default)", "claude --other", None),
                (
                    "child",
                    "$HARMONIUM_PARENT_PRESET_CMD --x",
                    Some("preset (default)")
                ),
            ]
        );
        assert_eq!(values.presets[2].env_presets, ["harmonium"]);
        assert_eq!(values.presets[0].id, listed[0].id, "the listed one is kept");
        let added_again = add(&defaults, cx);
        assert_eq!(added_again.presets, values.presets, "added twice");
    }

    /// What is on screen is the variables, not the string they are stored
    /// as: two rows, and the quoting of a value with spaces undone.
    #[gpui::test]
    fn a_presets_environment_opens_as_one_row_per_variable(cx: &mut gpui::TestAppContext) {
        let (dialog, cx) = settings_over(
            cx,
            state::env_of([("MODE", "sandbox"), ("GREETING", "hello there")]),
        );
        let editor = dialog.read_with(cx, |dialog, _| dialog.preset_inputs[0].env.clone());
        editor.update(cx, |editor, cx| {
            assert_eq!(editor.vars.len(), 2, "one row per variable");
            assert_eq!(editor.vars[1].name.read(cx).value(), "GREETING");
            assert_eq!(
                editor.vars[1].value.read(cx).value(),
                "hello there",
                "a value is what was typed into it, spaces and all"
            );
        });
    }

    /// Added at the end, under the `+` that was pressed — and an empty row is
    /// not yet a variable, so saving before it is filled in writes out what
    /// was there before.
    #[gpui::test]
    fn adding_a_variable_appends_it_and_saves_nothing_until_named(cx: &mut gpui::TestAppContext) {
        let (dialog, cx) = settings_over(cx, state::test_env("A=1 B=2"));
        let editor = dialog.read_with(cx, |dialog, _| dialog.preset_inputs[0].env.clone());
        cx.update(|window, cx| editor.update(cx, |editor, cx| editor.add_row(window, cx)));
        editor.update(cx, |editor, cx| {
            assert_eq!(editor.vars.len(), 3);
            assert_eq!(editor.vars[0].name.read(cx).value(), "A");
            assert_eq!(editor.vars[1].name.read(cx).value(), "B");
            assert_eq!(
                editor.vars[2].name.read(cx).value(),
                "",
                "the new row is last"
            );
        });
        let values = dialog.read_with(cx, |dialog, cx| dialog.values(cx));
        assert_eq!(state::env_text(values.presets[0].env.vars()), "A=1 B=2");
    }

    /// Nothing is dropped on the press alone: the question goes up and the
    /// list is untouched until it is answered. The dialog underneath — a
    /// settings panel with everything else typed into it — stays open.
    #[gpui::test]
    fn removing_a_variable_asks_before_it_drops_anything(cx: &mut gpui::TestAppContext) {
        let (dialog, cx) = settings_over(cx, state::test_env("A=1 B=2"));
        let editor = dialog.read_with(cx, |dialog, _| dialog.preset_inputs[0].env.clone());
        cx.update(|window, cx| editor.update(cx, |editor, cx| editor.remove_row(0, window, cx)));
        cx.run_until_parked();

        assert!(
            cx.update(|window, cx| window.has_active_dialog(cx)),
            "the variable was dropped without asking"
        );
        editor.update(cx, |editor, _| {
            assert_eq!(editor.vars.len(), 2, "nothing goes until it is agreed to");
        });

        // And the answer is what actually drops it.
        editor.update(cx, |editor, cx| {
            editor.drop_row(0, cx);
            assert_eq!(editor.vars.len(), 1);
            assert_eq!(editor.vars[0].name.read(cx).value(), "B");
        });
    }

    /// A named environment survives a visit to the settings panel: its
    /// variables, and what it extends — which is stored by *name* but edited
    /// as rows, so the trip out and back is where that conversion can go
    /// wrong.
    /// An environment harmonium provides is listed with the user's: what
    /// it sets, which is not theirs to change, and what they add to it,
    /// which is kept only once it differs from the default — so a later
    /// default still reaches someone who never touched it.
    #[gpui::test]
    fn a_provided_environment_keeps_only_what_the_user_changed(cx: &mut gpui::TestAppContext) {
        let (dialog, cx) = settings_over(cx, state::Env::default());
        let provided = ProvidedEnvironment {
            name: "provided".into(),
            fixed: state::test_env("A=1 B=two"),
            default_additions: state::test_env("C=3"),
            agent_only: Vec::new(),
            setup: String::new(),
        };
        cx.update(|window, cx| {
            dialog.update(cx, |dialog, cx| {
                dialog.show_provided_environments(&[provided], &Default::default(), window, cx)
            })
        });
        cx.run_until_parked();
        let additions = dialog.read_with(cx, |dialog, cx| {
            let provided = &dialog.provided_environments[0];
            assert_eq!(provided.name.as_ref(), "provided");
            assert_eq!(
                state::env_text(provided.fixed.read(cx).value(cx).vars()),
                "A=1 B=two"
            );
            assert!(provided.fixed.read(cx).read_only);
            assert_eq!(
                state::env_text(provided.additions.read(cx).value(cx).vars()),
                "C=3"
            );
            assert!(!provided.additions.read(cx).read_only);
            let values = dialog.values(cx);
            assert!(values.env_presets.is_empty(), "it became one of the user's");
            assert_eq!(values.env_additions, [("provided".into(), None)]);
            provided.additions.clone()
        });
        cx.update(|window, cx| {
            additions.update(cx, |editor, cx| {
                editor.set_value(state::test_env("C=4 D=5").vars(), window, cx)
            })
        });
        let values = dialog.read_with(cx, |dialog, cx| dialog.values(cx));
        assert_eq!(
            values.env_additions,
            [("provided".into(), Some(state::test_env("C=4 D=5")))]
        );
    }

    /// Environments are listed, and saved, in the order the user put them,
    /// the provided ones among the user's; a new one goes at the end.
    #[gpui::test]
    fn environments_keep_the_order_they_are_put_in(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let settings = SettingsRecord {
            env_presets: vec![EnvPresetRecord {
                id: "own".into(),
                name: "own".into(),
                env: state::Env::default(),
                extends: Vec::new(),
                agents_only: false,
                valid_for: Default::default(),
                setup: String::new(),
            }],
            environment_order: vec!["provided".into(), "own".into()],
            ..SettingsRecord::default()
        };
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let dialog = cx.new(|cx| SettingsView::new(&settings, window, cx));
            *keep.borrow_mut() = Some(dialog.clone());
            gpui_component::Root::new(gpui::AnyView::from(dialog), window, cx)
        });
        let dialog = holder.borrow().clone().expect("the dialog was built");
        let provided = ProvidedEnvironment {
            name: "provided".into(),
            fixed: state::Env::default(),
            default_additions: state::Env::default(),
            agent_only: Vec::new(),
            setup: String::new(),
        };
        cx.update(|window, cx| {
            dialog.update(cx, |dialog, cx| {
                dialog.show_provided_environments(&[provided], &Default::default(), window, cx);
                dialog.add_env_preset_row(window, cx);
                dialog.env_preset_inputs[1].name.update(cx, |state, cx| {
                    state.set_value("new".to_string(), window, cx)
                });
            })
        });
        // By name: the new one's id is made up as it is added, and a
        // provided one's is its name.
        let order = |dialog: &Entity<SettingsView>, cx: &mut gpui::VisualTestContext| {
            let values = dialog.read_with(cx, |dialog, cx| dialog.values(cx));
            let name = |id: &EnvId| {
                let own = values.env_presets.iter().find(|env| env.id == *id);
                own.map_or_else(|| id.to_string(), |env| env.name.clone())
            };
            values
                .environment_order
                .iter()
                .map(name)
                .collect::<Vec<_>>()
        };
        assert_eq!(order(&dialog, cx), ["provided", "own", "new"]);

        dialog.update(cx, |dialog, _| {
            dialog.env_list.move_item(2, 1);
            dialog.env_list.move_item(0, 1);
            // Past either end, nothing moves.
            dialog.env_list.move_item(0, 3);
            dialog.env_list.move_item(3, 0);
        });
        assert_eq!(order(&dialog, cx), ["new", "provided", "own"]);
        let offered: Vec<String> = dialog.read_with(cx, |dialog, cx| {
            dialog
                .environment_options(EnvHolder::Planner, cx)
                .into_iter()
                .map(|(_, name)| name)
                .collect()
        });
        assert_eq!(offered, ["new", "provided", "own"]);
    }

    /// Presets are saved in the order they are dragged into, which is the
    /// order the spawn dialog offers them in, and a removed one leaves the
    /// rest in theirs.
    #[gpui::test]
    fn presets_keep_the_order_they_are_put_in(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let preset = |name: &str| PresetRecord {
            id: name.into(),
            name: name.into(),
            command: "claude".into(),
            ..PresetRecord::default()
        };
        let settings = SettingsRecord {
            presets: vec![preset("a"), preset("b"), preset("c")],
            ..SettingsRecord::default()
        };
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let dialog = cx.new(|cx| SettingsView::new(&settings, window, cx));
            *keep.borrow_mut() = Some(dialog.clone());
            gpui_component::Root::new(gpui::AnyView::from(dialog), window, cx)
        });
        let dialog = holder.borrow().clone().expect("the dialog was built");
        let names = |dialog: &Entity<SettingsView>, cx: &mut gpui::VisualTestContext| {
            dialog.read_with(cx, |dialog, cx| {
                dialog
                    .values(cx)
                    .presets
                    .into_iter()
                    .map(|preset| preset.name)
                    .collect::<Vec<_>>()
            })
        };

        dialog.update(cx, |dialog, _| dialog.preset_list.move_item(2, 0));
        assert_eq!(names(&dialog, cx), ["c", "a", "b"]);
        cx.update(|window, cx| {
            dialog.update(cx, |dialog, cx| dialog.remove_preset_row(0, window, cx))
        });
        assert_eq!(names(&dialog, cx), ["c", "b"]);
    }

    #[gpui::test]
    fn environments_round_trip_through_the_settings_panel(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let settings = SettingsRecord {
            env_presets: vec![
                EnvPresetRecord {
                    id: "cluster".into(),
                    name: "cluster".into(),
                    env: state::test_env("ACCOUNT=proj01"),
                    extends: Vec::new(),
                    agents_only: false,
                    valid_for: Default::default(),
                    setup: String::new(),
                },
                EnvPresetRecord {
                    id: "gpu".into(),
                    name: "gpu".into(),
                    env: state::test_env("GPUS=4"),
                    extends: vec!["cluster".into()],
                    agents_only: false,
                    valid_for: Default::default(),
                    setup: String::new(),
                },
            ],
            planner_env_presets: vec!["gpu".into(), "provided".into()],
            // A preset extending one of them, and one harmonium provides.
            presets: vec![PresetRecord {
                id: "p".into(),
                name: "p".into(),
                command: "claude".into(),
                env_presets: vec!["cluster".into(), "provided".into()],
                ..PresetRecord::default()
            }],
            ..SettingsRecord::default()
        };
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let dialog = cx.new(|cx| SettingsView::new(&settings, window, cx));
            *keep.borrow_mut() = Some(dialog.clone());
            gpui_component::Root::new(gpui::AnyView::from(dialog), window, cx)
        });
        let dialog = holder.borrow().clone().expect("the dialog was built");

        // Untouched, it comes back as it went in.
        let values = dialog.read_with(cx, |dialog, cx| dialog.values(cx));
        assert_eq!(values.env_presets.len(), 2);
        assert_eq!(values.env_presets[1].name, "gpu");
        assert_eq!(state::env_text(values.env_presets[1].env.vars()), "GPUS=4");
        assert_eq!(values.env_presets[1].extends, ["cluster"]);
        assert_eq!(values.presets[0].env_presets, ["cluster", "provided"]);
        assert_eq!(values.planner_env_presets, ["gpu", "provided"]);

        // Renaming the parent in this visit follows through: what a row
        // extends is a row, saved as its id, which the rename leaves be.
        cx.update(|window, cx| {
            dialog.update(cx, |dialog, cx| {
                dialog.env_preset_inputs[0].name.update(cx, |state, cx| {
                    state.set_value("cluster-2".to_string(), window, cx)
                });
            })
        });
        let values = dialog.read_with(cx, |dialog, cx| dialog.values(cx));
        assert_eq!(values.env_presets[0].name, "cluster-2");
        assert_eq!(values.env_presets[1].extends, ["cluster"]);
        assert_eq!(values.presets[0].env_presets, ["cluster", "provided"]);

        // Extending a second one is a toggle, and both are kept.
        dialog.update(cx, |dialog, cx| dialog.toggle_env_extends(0, 1, cx));
        let values = dialog.read_with(cx, |dialog, cx| dialog.values(cx));
        assert_eq!(values.env_presets[0].extends, ["gpu"]);
    }

    /// An agents-only environment is not offered to a preset, the planner,
    /// or an environment that is not agents-only itself — except where one
    /// already extends it, which keeps it, shown, until it is taken off.
    #[gpui::test]
    fn an_environment_is_offered_only_where_it_is_valid(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let valid_for = |presets: &[&str], environments: &[&str]| state::ValidFor {
            presets: presets.iter().map(|name| (*name).into()).collect(),
            environments: environments.iter().map(|name| (*name).into()).collect(),
        };
        let env = |name: &str, valid_for: state::ValidFor| EnvPresetRecord {
            id: name.into(),
            name: name.into(),
            valid_for,
            ..EnvPresetRecord::default()
        };
        let preset = |name: &str, parent: Option<&str>| PresetRecord {
            id: name.into(),
            name: name.into(),
            command: "claude".into(),
            parent: parent.map(Into::into),
            ..PresetRecord::default()
        };
        let settings = SettingsRecord {
            env_presets: vec![
                env("anywhere", state::ValidFor::default()),
                env("sandboxed", valid_for(&["base"], &[])),
                env("helper", valid_for(&[], &["anywhere"])),
            ],
            presets: vec![
                preset("base", None),
                preset("child", Some("base")),
                preset("plain", None),
            ],
            planner_preset: Some("plain".into()),
            ..SettingsRecord::default()
        };
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let dialog = cx.new(|cx| SettingsView::new(&settings, window, cx));
            *keep.borrow_mut() = Some(dialog.clone());
            gpui_component::Root::new(gpui::AnyView::from(dialog), window, cx)
        });
        let dialog = holder.borrow().clone().expect("the dialog was built");

        let names = |options: Vec<(EnvChoice, String)>| -> Vec<String> {
            options.into_iter().map(|(_, name)| name).collect()
        };
        dialog.read_with(cx, |dialog, cx| {
            assert_eq!(
                dialog.env_preset_inputs[1].valid_for,
                [ValidTarget::Preset(0)]
            );
            assert_eq!(
                names(dialog.environment_options(EnvHolder::Preset(0), cx)),
                ["anywhere", "sandboxed"]
            );
            // Through what it extends.
            assert_eq!(
                names(dialog.environment_options(EnvHolder::Preset(1), cx)),
                ["anywhere", "sandboxed"]
            );
            assert_eq!(
                names(dialog.environment_options(EnvHolder::Preset(2), cx)),
                ["anywhere"]
            );
            assert_eq!(
                names(dialog.environment_options(EnvHolder::Planner, cx)),
                ["anywhere"]
            );
            let rows = |row| -> Vec<usize> {
                dialog
                    .env_extends_options(row, cx)
                    .into_iter()
                    .map(|(row, _)| row)
                    .collect()
            };
            assert_eq!(rows(0), [2]);
            assert_eq!(rows(1), [0]);
            let values = dialog.values(cx);
            assert_eq!(values.env_presets[1].valid_for, valid_for(&["base"], &[]));
            assert_eq!(
                values.env_presets[2].valid_for,
                valid_for(&[], &["anywhere"])
            );
        });

        // Removing a preset it is valid for drops that one, and the rows
        // after it move up.
        dialog.update_in(cx, |dialog, window, cx| {
            dialog.env_preset_inputs[1]
                .valid_for
                .push(ValidTarget::Preset(2));
            dialog.remove_preset_row(0, window, cx);
        });
        dialog.read_with(cx, |dialog, cx| {
            assert_eq!(
                dialog.env_preset_inputs[1].valid_for,
                [ValidTarget::Preset(1)]
            );
            assert_eq!(
                dialog.values(cx).env_presets[1].valid_for,
                valid_for(&["plain"], &[])
            );
        });
    }

    #[test]
    fn an_agent_is_offered_what_is_valid_for_its_preset() {
        let presets = [
            PresetRecord {
                id: "base".into(),
                name: "base".into(),
                template: true,
                ..PresetRecord::default()
            },
            PresetRecord {
                id: "child".into(),
                name: "child".into(),
                parent: Some("base".into()),
                ..PresetRecord::default()
            },
            PresetRecord {
                id: "plain".into(),
                name: "plain".into(),
                ..PresetRecord::default()
            },
        ];
        let sandboxed = EnvPresetRecord {
            id: "sandboxed".into(),
            name: "sandboxed".into(),
            valid_for: state::ValidFor {
                presets: vec!["base".into()],
                ..Default::default()
            },
            ..EnvPresetRecord::default()
        };
        let environments = [
            EnvPresetRecord {
                id: "anywhere".into(),
                name: "anywhere".into(),
                ..Default::default()
            },
            sandboxed,
        ];
        let names = |preset: Option<&str>, attached: &[EnvId]| -> Vec<String> {
            let preset = preset.map(PresetId::from);
            offered_to_agent(&environments, preset.as_ref(), &presets, attached)
                .into_iter()
                .map(|(_, env)| env.name.clone())
                .collect()
        };
        assert_eq!(names(Some("child"), &[]), ["anywhere", "sandboxed"]);
        assert_eq!(names(Some("plain"), &[]), ["anywhere"]);
        assert_eq!(names(None, &[]), ["anywhere"]);
        // Ticked already: never hidden.
        assert_eq!(
            names(None, &["sandboxed".into()]),
            ["anywhere", "sandboxed"]
        );
    }

    #[gpui::test]
    fn an_agents_only_environment_is_offered_only_where_already_held(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let env = |name: &str, agents_only: bool| EnvPresetRecord {
            id: name.into(),
            name: name.into(),
            agents_only,
            ..EnvPresetRecord::default()
        };
        let settings = SettingsRecord {
            env_presets: vec![
                env("shared", false),
                env("mine", true),
                env("also-mine", true),
                // Built on it before it was marked.
                EnvPresetRecord {
                    extends: vec!["mine".into()],
                    ..env("legacy", false)
                },
            ],
            presets: vec![
                PresetRecord {
                    id: "fresh".into(),
                    name: "fresh".into(),
                    command: "claude".into(),
                    ..PresetRecord::default()
                },
                PresetRecord {
                    id: "old".into(),
                    name: "old".into(),
                    command: "claude".into(),
                    env_presets: vec!["mine".into()],
                    ..PresetRecord::default()
                },
            ],
            ..SettingsRecord::default()
        };
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let dialog = cx.new(|cx| SettingsView::new(&settings, window, cx));
            *keep.borrow_mut() = Some(dialog.clone());
            gpui_component::Root::new(gpui::AnyView::from(dialog), window, cx)
        });
        let dialog = holder.borrow().clone().expect("the dialog was built");

        let names = |options: Vec<(EnvChoice, String)>| -> Vec<String> {
            options.into_iter().map(|(_, name)| name).collect()
        };
        dialog.read_with(cx, |dialog, cx| {
            assert_eq!(
                names(dialog.environment_options(EnvHolder::Preset(0), cx)),
                ["shared", "legacy"]
            );
            assert_eq!(
                names(dialog.environment_options(EnvHolder::Planner, cx)),
                ["shared", "legacy"]
            );
            // Already extended: still listed, and still saved.
            assert_eq!(
                names(dialog.environment_options(EnvHolder::Preset(1), cx)),
                ["shared", "mine", "legacy"]
            );
            let values = dialog.values(cx);
            assert_eq!(values.presets[1].env_presets, ["mine"]);
            assert!(values.env_presets[1].agents_only);
            assert!(!values.env_presets[0].agents_only);

            // An environment that is not agents-only cannot be built on one;
            // one that is can.
            let rows = |row| -> Vec<usize> {
                dialog
                    .env_extends_options(row, cx)
                    .into_iter()
                    .map(|(row, _)| row)
                    .collect()
            };
            assert_eq!(rows(0), [3]);
            assert_eq!(rows(1), [0, 2, 3]);
            // ...and one already built on it keeps it.
            assert_eq!(rows(3), [0, 1]);
            assert_eq!(values.env_presets[3].extends, ["mine"]);
        });

        // Unticking the box offers it everywhere again, and is saved.
        dialog.update(cx, |dialog, _| {
            dialog.env_preset_inputs[1].agents_only = false
        });
        dialog.read_with(cx, |dialog, cx| {
            assert_eq!(
                names(dialog.environment_options(EnvHolder::Preset(0), cx)),
                ["shared", "mine", "legacy"]
            );
            assert!(!dialog.values(cx).env_presets[1].agents_only);
        });
    }

    /// The spawn dialog opens on the default preset ahead of the one the
    /// project last used, and on that one while the default cannot be
    /// spawned. A preset marked never to be preselected is opened on in
    /// neither role, nor as the first one.
    #[gpui::test]
    fn the_spawn_dialog_opens_on_the_default_preset(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let preset = |name: &str| PresetRecord {
            id: name.into(),
            name: name.into(),
            command: "claude".into(),
            template: name == "fragment",
            never_default: name.starts_with("unsafe"),
            ..PresetRecord::default()
        };
        let opens_on = |names: &[&str],
                        default: Option<&str>,
                        last: Option<&str>,
                        cx: &mut gpui::TestAppContext| {
            let settings = SettingsRecord {
                presets: names.iter().map(|name| preset(name)).collect(),
                default_preset: default.map(Into::into),
                ..SettingsRecord::default()
            };
            let last = last.map(PresetId::from);
            let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
            let keep = holder.clone();
            let (_root, cx) = cx.add_window_view(move |window, cx| {
                let dialog = cx.new(|cx| {
                    let path = PathBuf::from("/repo");
                    NewAgentForm::new(
                        path,
                        None,
                        last.as_ref(),
                        &settings,
                        Offered::fixed(Vec::new(), Vec::new()),
                        window,
                        cx,
                    )
                });
                *keep.borrow_mut() = Some(dialog.clone());
                gpui_component::Root::new(gpui::AnyView::from(dialog), window, cx)
            });
            let dialog = holder.borrow().clone().expect("the dialog was built");
            dialog.read_with(cx, |dialog, cx| dialog.overrides(cx)).0
        };
        let names = [
            "unsafe first",
            "first",
            "last",
            "default",
            "fragment",
            "unsafe",
        ];
        let last = Some("last");
        let mut opens = |default, last| opens_on(&names, default, last, cx);
        assert_eq!(opens(Some("default"), last), Runs::Preset("default".into()));
        assert_eq!(opens(None, last), Runs::Preset("last".into()));
        assert_eq!(opens(Some("fragment"), last), Runs::Preset("last".into()));
        assert_eq!(opens(Some("gone"), last), Runs::Preset("last".into()));
        assert_eq!(opens(Some("unsafe"), last), Runs::Preset("last".into()));
        assert_eq!(opens(None, None), Runs::Preset("first".into()));
        assert_eq!(
            opens(Some("unsafe"), Some("unsafe")),
            Runs::Preset("first".into())
        );
        // With only presets never to be preselected, none is.
        assert!(matches!(
            opens_on(&["unsafe"], None, Some("unsafe"), cx),
            Runs::Own { command, .. } if command == state::default_agent().command
        ));
    }

    /// The spawn dialog fills its command and environment from the picked
    /// preset, and picking a different one refills them — the chips are the
    /// choice of what to start from, so they have to show what that one
    /// says. What is typed afterwards is what gets spawned.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn the_spawn_dialog_fills_from_the_preset_and_keeps_edits(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let preset = |name: &str, command: &str, env: &str| PresetRecord {
            id: name.into(),
            name: name.into(),
            command: command.into(),
            resume_command: None,
            env: state::test_env(env),
            parent: None,
            template: false,
            never_default: false,
            env_presets: Vec::new(),
            cli: Default::default(),
            setup: Default::default(),
        };
        let settings = SettingsRecord {
            presets: vec![
                preset("plain", "claude", "A=1"),
                PresetRecord {
                    env_presets: vec!["cluster".into()],
                    ..preset("sandboxed", "claude-isol --", "B=2")
                },
            ],
            env_presets: vec![EnvPresetRecord {
                id: "cluster".into(),
                name: "cluster".into(),
                env: state::test_env("ACCOUNT=proj01"),
                extends: Vec::new(),
                agents_only: false,
                valid_for: Default::default(),
                setup: String::new(),
            }],
            legacy_last_spawned_preset: None,
            legacy_last_preset: None,
            ..SettingsRecord::default()
        };
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let dialog = cx.new(|cx| {
                let environments = settings.env_presets.clone();
                NewAgentForm::new(
                    PathBuf::from("/repo"),
                    None,
                    None,
                    &settings,
                    Offered::fixed(environments, settings.presets.clone()),
                    window,
                    cx,
                )
            });
            *keep.borrow_mut() = Some(dialog.clone());
            gpui_component::Root::new(gpui::AnyView::from(dialog), window, cx)
        });
        let dialog = holder.borrow().clone().expect("the dialog was built");

        let runs = |dialog: &Entity<NewAgentForm>, cx: &mut gpui::VisualTestContext| {
            dialog.read_with(cx, |dialog, cx| dialog.overrides(cx))
        };

        // Opens on the remembered preset, followed rather than copied.
        let (opened, attached) = runs(&dialog, cx);
        assert_eq!(opened, Runs::Preset("plain".into()));
        assert!(attached.is_empty());
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("new-agent-customize").is_some(),
            "a followed preset is the preset and its environments, and a way out"
        );

        // Picking another follows that one, and ticks the environments it
        // extends.
        cx.update(|window, cx| dialog.update(cx, |dialog, cx| dialog.pick_preset(1, window, cx)));
        let (picked, attached) = runs(&dialog, cx);
        assert_eq!(picked, Runs::Preset("sandboxed".into()));
        assert_eq!(attached, ["cluster"]);

        // Customized, the task gets the preset's command and environment as
        // its own, to edit.
        dialog.update(cx, |dialog, cx| dialog.customize(cx));
        let (customized, _) = runs(&dialog, cx);
        assert_eq!(customized, own("claude-isol --", "B=2"));
        cx.run_until_parked();
        assert!(cx.debug_bounds("new-agent-customize").is_none());

        // Edited afterwards, the edit is what comes out.
        cx.update(|window, cx| {
            dialog.update(cx, |dialog, cx| {
                dialog.command.update(cx, |state, cx| {
                    state.set_value("claude-isol -v /x:/x --".to_string(), window, cx)
                });
                let env = dialog.env.clone();
                env.update(cx, |editor, cx| {
                    editor.set_value(state::test_env("B=3 C=4").vars(), window, cx)
                });
            })
        });
        assert_eq!(
            runs(&dialog, cx).0,
            own("claude-isol -v /x:/x --", "B=3 C=4")
        );

        // Picking a chip again goes back to following it, the edits with it.
        cx.update(|window, cx| dialog.update(cx, |dialog, cx| dialog.pick_preset(0, window, cx)));
        assert_eq!(runs(&dialog, cx).0, Runs::Preset("plain".into()));
        dialog.update(cx, |dialog, cx| dialog.customize(cx));
        assert_eq!(
            runs(&dialog, cx).0,
            own("claude", "A=1"),
            "refilled from the pick"
        );

        // And the environments are this task's to change, before it is
        // spawned rather than only after it has started.
        dialog.update(cx, |dialog, _| dialog.attached.clear());
        assert!(runs(&dialog, cx).1.is_empty());
    }

    /// A spawn asked for by an agent opens on what that agent runs: the
    /// preset it follows, linked the way a picked chip is, or — for one with
    /// a command of its own, or a preset that is not there to follow — that
    /// command, with no chip picked.
    #[gpui::test]
    fn a_requested_spawn_follows_the_requesters_preset(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let settings = SettingsRecord {
            presets: vec![
                PresetRecord {
                    id: "plain".into(),
                    name: "plain".into(),
                    command: "claude".into(),
                    ..PresetRecord::default()
                },
                PresetRecord {
                    id: "sandboxed".into(),
                    name: "sandboxed".into(),
                    command: "claude-isol --".into(),
                    ..PresetRecord::default()
                },
            ],
            legacy_last_spawned_preset: None,
            legacy_last_preset: None,
            ..SettingsRecord::default()
        };
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let dialog = cx.new(|cx| {
                NewAgentForm::new(
                    PathBuf::from("/repo"),
                    None,
                    None,
                    &settings,
                    Offered::fixed(Vec::new(), Vec::new()),
                    window,
                    cx,
                )
            });
            *keep.borrow_mut() = Some(dialog.clone());
            gpui_component::Root::new(gpui::AnyView::from(dialog), window, cx)
        });
        let dialog = holder.borrow().clone().expect("the dialog was built");
        let request = |preset: Option<&str>| crate::extension::SpawnRequest {
            task: "t".into(),
            preset: preset.map(PresetId::from),
            command: "requester --own".into(),
            env: state::test_env("MODE=own"),
            env_presets: vec!["cluster".into()],
            ..Default::default()
        };
        let opened = |preset: Option<&str>, cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                dialog.update(cx, |dialog, cx| {
                    dialog.prefill(&request(preset), window, cx)
                })
            });
            dialog.read_with(cx, |dialog, cx| (dialog.preset, dialog.overrides(cx)))
        };
        let cluster = vec![EnvId::from("cluster")];
        assert_eq!(
            opened(Some("sandboxed"), cx),
            (Some(1), (Runs::Preset("sandboxed".into()), cluster.clone())),
            "the requester's environments, not the preset's"
        );
        for preset in [None, Some("gone")] {
            assert_eq!(
                opened(preset, cx),
                (None, (own("requester --own", "MODE=own"), cluster.clone())),
                "{preset:?}"
            );
        }
    }

    fn opencode_cli() -> state::AgentCli {
        state::AgentCli {
            prompt_flag: Some("--prompt".into()),
            oneshot_flags: Some("run".into()),
            ..Default::default()
        }
    }

    /// The flags are edited where the command is, an empty field is an unset
    /// one, and a preset that sets none comes back setting none — which is
    /// what keeps it out of state.json.
    #[gpui::test]
    fn the_settings_dialog_edits_a_presets_cli_flags(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let settings = SettingsRecord {
            presets: vec![
                PresetRecord {
                    id: "claude".into(),
                    name: "claude".into(),
                    command: "claude".into(),
                    ..PresetRecord::default()
                },
                PresetRecord {
                    id: "oc".into(),
                    name: "oc".into(),
                    command: "opencode".into(),
                    cli: opencode_cli(),
                    ..PresetRecord::default()
                },
            ],
            ..SettingsRecord::default()
        };
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let dialog = cx.new(|cx| SettingsView::new(&settings, window, cx));
            *keep.borrow_mut() = Some(dialog.clone());
            gpui_component::Root::new(gpui::AnyView::from(dialog), window, cx)
        });
        let dialog = holder.borrow().clone().expect("the dialog was built");
        let cli = |cx: &mut gpui::VisualTestContext| {
            let values = dialog.read_with(cx, |dialog, cx| dialog.values(cx));
            values
                .presets
                .into_iter()
                .map(|preset| preset.cli)
                .collect::<Vec<_>>()
        };
        assert_eq!(cli(cx), [state::AgentCli::default(), opencode_cli()]);

        let type_in = |row: usize,
                       pick: fn(&CliInputs) -> &Entity<InputState>,
                       text: &str,
                       cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                dialog.update(cx, |dialog, cx| {
                    pick(&dialog.preset_inputs[row].cli).update(cx, |state, cx| {
                        state.set_value(text.to_string(), window, cx)
                    });
                })
            });
        };
        type_in(
            1,
            |cli| &cli.resume_flag,
            " --session $HARMONIUM_TASK_AGENT_ID ",
            cx,
        );
        type_in(1, |cli| &cli.prompt_flag, "  ", cx);
        let edited = &cli(cx)[1];
        assert_eq!(
            edited.resume_flag.as_deref(),
            Some("--session $HARMONIUM_TASK_AGENT_ID")
        );
        assert_eq!(
            edited.prompt_flag, None,
            "blank is unset, not an empty flag"
        );
        assert_eq!(edited.oneshot_flags.as_deref(), Some("run"));
    }

    /// The flags are only shown, and saved, on a preset extending nothing:
    /// one that extends — say, from a state file written before this — has
    /// what it still holds dropped, and runs with its parent's.
    #[gpui::test]
    fn an_extending_preset_saves_no_cli_flags(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let settings = SettingsRecord {
            presets: vec![
                PresetRecord {
                    id: "oc".into(),
                    name: "oc".into(),
                    command: "opencode".into(),
                    cli: opencode_cli(),
                    ..PresetRecord::default()
                },
                PresetRecord {
                    id: "child".into(),
                    name: "child".into(),
                    command: "$HARMONIUM_PARENT_PRESET_CMD".into(),
                    parent: Some("oc".into()),
                    cli: opencode_cli(),
                    ..PresetRecord::default()
                },
            ],
            ..SettingsRecord::default()
        };
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let dialog = cx.new(|cx| SettingsView::new(&settings, window, cx));
            *keep.borrow_mut() = Some(dialog.clone());
            gpui_component::Root::new(gpui::AnyView::from(dialog), window, cx)
        });
        let dialog = holder.borrow().clone().expect("the dialog was built");
        let values = dialog.read_with(cx, |dialog, cx| dialog.values(cx));
        assert_eq!(values.presets[0].cli, opencode_cli());
        assert_eq!(values.presets[1].parent, Some("oc".into()));
        assert_eq!(values.presets[1].cli, state::AgentCli::default());
    }

    /// A command customized from the picked preset is still that preset's
    /// CLI, so it takes the task and resumes the way the preset said —
    /// in the spawn dialog and in Edit agent alike.
    #[gpui::test]
    fn a_command_customized_from_a_preset_keeps_its_cli(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let oc = PresetRecord {
            id: "oc".into(),
            name: "oc".into(),
            command: "opencode".into(),
            cli: opencode_cli(),
            ..PresetRecord::default()
        };
        let settings = SettingsRecord {
            presets: vec![oc.clone()],
            ..SettingsRecord::default()
        };
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let dialog = cx.new(|cx| {
                NewAgentForm::new(
                    PathBuf::from("/repo"),
                    None,
                    None,
                    &settings,
                    Offered::fixed(Vec::new(), Vec::new()),
                    window,
                    cx,
                )
            });
            *keep.borrow_mut() = Some(dialog.clone());
            gpui_component::Root::new(gpui::AnyView::from(dialog), window, cx)
        });
        let dialog = holder.borrow().clone().expect("the dialog was built");
        let request = crate::extension::SpawnRequest {
            task: "t".into(),
            preset: Some("oc".into()),
            ..Default::default()
        };
        cx.update(|window, cx| {
            dialog.update(cx, |dialog, cx| dialog.prefill(&request, window, cx))
        });
        dialog.update(cx, |dialog, cx| dialog.customize(cx));
        let (runs, _) = dialog.read_with(cx, |dialog, cx| dialog.overrides(cx));
        let Runs::Own { cli, .. } = runs else {
            panic!("customized: {runs:?}")
        };
        assert_eq!(cli, opencode_cli());

        let (agent, cx) = agent_over(cx, vec![oc]);
        cx.update(|window, cx| {
            agent.update(cx, |dialog, cx| {
                dialog.set_values("a", &Runs::Preset("oc".into()), &[], window, cx);
                dialog.customize(window, cx);
            })
        });
        let Runs::Own { cli, command, .. } =
            agent.read_with(cx, |dialog, cx| dialog.values(cx)).runs
        else {
            panic!("customized")
        };
        assert_eq!((command.as_str(), cli), ("opencode", opencode_cli()));
    }

    /// A view with nothing in it but somewhere to put the answer, so the
    /// confirmation can be driven the way a dialog drives it.
    struct ConfirmHost {
        answer: Option<ConfirmAnswer>,
    }

    impl Render for ConfirmHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    /// A confirmation with a tick-box is two answers, not one, and the
    /// second is the state of a box nobody has to touch — so it has to reach
    /// the action alongside the yes, and be false when the box is not there.
    #[gpui::test]
    fn a_confirmations_checkbox_reaches_the_action(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let host = cx.new(|_| ConfirmHost { answer: None });
            *keep.borrow_mut() = Some(host.clone());
            gpui_component::Root::new(gpui::AnyView::from(host), window, cx)
        });
        let host = holder.borrow().clone().expect("the host was built");

        let ask = |cx: &mut gpui::VisualTestContext, checkbox: Option<&'static str>| {
            cx.update(|window, cx| {
                host.update(cx, |_, cx| {
                    confirm(
                        "Restart?",
                        None,
                        "Restart",
                        checkbox,
                        |this: &mut ConfirmHost, answer, _, _| this.answer = Some(answer),
                        window,
                        cx,
                    )
                })
            })
        };

        // Ticked, then agreed to: both halves arrive.
        let dialog = ask(cx, Some("Start a new session"));
        dialog.update(cx, |dialog, _| dialog.checked = true);
        dialog.update(cx, |_, cx| cx.emit(ConfirmEvent::Confirm));
        cx.run_until_parked();
        let answer = host.read_with(cx, |host, _| host.answer).expect("answered");
        assert!(answer.confirmed);
        assert!(answer.checked, "the tick did not reach the action");

        // A confirmation without a box says false rather than nothing.
        host.update(cx, |host, _| host.answer = None);
        let dialog = ask(cx, None);
        dialog.update(cx, |_, cx| cx.emit(ConfirmEvent::Confirm));
        cx.run_until_parked();
        let answer = host.read_with(cx, |host, _| host.answer).expect("answered");
        assert!(answer.confirmed);
        assert!(!answer.checked);
    }

    /// Ctrl-enter saves from anywhere in the dialog, once, and enter from
    /// nowhere: not a one-line field, where it used to, nor a box that grows,
    /// where it adds a line.
    #[gpui::test]
    fn only_ctrl_enter_submits_and_from_anywhere_in_the_dialog(cx: &mut gpui::TestAppContext) {
        let (dialog, cx) = agent_over(cx, Vec::new());
        cx.update(|window, cx| {
            init(cx);
            dialog.update(cx, |dialog, cx| {
                dialog.set_values("agent", &own("claude", "NAME=value"), &[], window, cx)
            })
        });
        let saves = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = saves.clone();
        let _guard = cx.update(|_, cx| {
            cx.subscribe(&dialog, move |_, event: &AgentEvent, _| {
                if matches!(event, AgentEvent::Save) {
                    seen.set(seen.get() + 1);
                }
            })
        });
        let (name, value, own_focus) = dialog.update(cx, |dialog, cx| {
            let editor = dialog.env.read(cx);
            (
                editor.vars[0].name.focus_handle(cx),
                editor.vars[0].value.focus_handle(cx),
                dialog.focus_handle.clone(),
            )
        });
        let mut press = |focus: &FocusHandle, keys: &str| {
            cx.update(|window, cx| window.focus(focus, cx));
            cx.simulate_keystrokes(keys);
            saves.get()
        };

        assert_eq!(
            press(&name, "enter"),
            0,
            "enter saved from a one-line field"
        );
        assert_eq!(
            press(&value, "enter"),
            0,
            "enter saved from a box that grows"
        );
        assert_eq!(press(&name, "ctrl-enter"), 1, "from a one-line field");
        assert_eq!(press(&value, "ctrl-enter"), 2, "from a box that grows");
        assert_eq!(press(&own_focus, "ctrl-enter"), 3, "from outside any field");
    }

    struct FormHost;

    impl Render for FormHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    /// The new-task form spawns on ctrl-enter from anywhere in it, once, and
    /// never on enter — as a page in the pane, where drafts show it, and as a
    /// dialog, where enter in a one-line field would otherwise reach the
    /// dialog layer and close it with the task in it.
    #[gpui::test]
    fn the_new_task_form_spawns_on_ctrl_enter_from_anywhere_in_it(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            init(cx);
        });
        for in_pane in [true, false] {
            let mode = if in_pane { "page" } else { "dialog" };
            let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
            let keep = holder.clone();
            let (_root, cx) = cx.add_window_view(move |window, cx| {
                let form = cx.new(|cx| {
                    let mut form = NewAgentForm::new(
                        "/repo".into(),
                        None,
                        None,
                        &SettingsRecord::default(),
                        Offered::fixed(Vec::new(), Vec::new()),
                        window,
                        cx,
                    );
                    if in_pane {
                        form.placement = Placement::Page;
                    }
                    form
                });
                let host = cx.new(|_| FormHost);
                *keep.borrow_mut() = Some((form.clone(), host.clone()));
                let root = if in_pane {
                    gpui::AnyView::from(form)
                } else {
                    gpui::AnyView::from(host)
                };
                gpui_component::Root::new(root, window, cx)
            });
            let (form, host) = holder.borrow().clone().expect("the form was built");
            if !in_pane {
                cx.update(|window, cx| {
                    host.update(cx, |_, cx| {
                        present_focused(&form, NEW_AGENT_WIDTH, window, cx)
                    })
                });
            }
            let spawned = std::rc::Rc::new(std::cell::Cell::new(0));
            let seen = spawned.clone();
            let _guard = cx.update(|_, cx| {
                cx.subscribe(&form, move |_, event: &NewAgentEvent, _| {
                    if matches!(event, NewAgentEvent::Spawn) {
                        seen.set(seen.get() + 1);
                    }
                })
            });
            let (task, base_branch) = form.read_with(cx, |form, cx| {
                (
                    form.input.focus_handle(cx),
                    form.base_branch.focus_handle(cx),
                )
            });
            let press =
                |cx: &mut gpui::VisualTestContext, focus: Option<&FocusHandle>, keys: &str| {
                    if let Some(focus) = focus {
                        cx.update(|window, cx| window.focus(focus, cx));
                    }
                    cx.simulate_keystrokes(keys);
                    spawned.get()
                };

            assert_eq!(
                press(cx, Some(&task), "h i enter"),
                0,
                "{mode}: enter spawned from the task"
            );
            assert_eq!(
                press(cx, Some(&base_branch), "m a i n enter"),
                0,
                "{mode}: enter spawned from the base branch"
            );
            if !in_pane {
                assert!(
                    cx.update(|window, cx| window.has_active_dialog(cx)),
                    "enter closed the dialog, and the task in it"
                );
            }
            assert_eq!(
                press(cx, Some(&task), "ctrl-enter"),
                1,
                "{mode}: from the task"
            );
            assert_eq!(
                press(cx, Some(&base_branch), "ctrl-enter"),
                2,
                "{mode}: from the base branch"
            );
            // Off the fields, onto whatever control comes next.
            press(cx, Some(&base_branch), "tab");
            let stack = cx.update(|window, _| window.context_stack());
            assert!(
                !stack.iter().any(|context| context.contains("Input")),
                "{mode}: tab stayed in a field: {stack:?}"
            );
            assert_eq!(
                press(cx, None, "ctrl-enter"),
                3,
                "{mode}: from a control that is not a field"
            );
        }
    }

    /// The agent dialog holds the same editor over the agent's own copy of an
    /// environment, so what a command refers to is visible beside it rather
    /// than only in state.json.
    #[gpui::test]
    fn an_agents_environment_is_editable_beside_its_command(cx: &mut gpui::TestAppContext) {
        let (dialog, cx) = agent_over(cx, Vec::new());
        cx.update(|window, cx| {
            dialog.update(cx, |dialog, cx| {
                dialog.set_values(
                    "agent",
                    &own("claude", "MODE=sandbox HOST=gpu01"),
                    &[],
                    window,
                    cx,
                )
            })
        });
        let editor = dialog.read_with(cx, |dialog, _| dialog.env.clone());
        editor.update(cx, |editor, cx| {
            assert_eq!(editor.vars.len(), 2);
            assert_eq!(editor.vars[1].name.read(cx).value(), "HOST");
        });
        // Edited here, it comes back out of the dialog the way a record
        // stores it.
        editor.update(cx, |editor, cx| editor.drop_row(0, cx));
        assert_eq!(
            dialog.read_with(cx, |dialog, cx| dialog.values(cx)).runs,
            own("claude", "HOST=gpu01")
        );
    }

    /// A field of one line over rows enough that the body has to scroll.
    struct PagedForm {
        name: Entity<InputState>,
    }

    impl Render for PagedForm {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            // As tall as the window, as the settings' body is.
            div().size_full().flex().flex_col().child(
                dialog_body("paged-body", SETTINGS_WIDTH)
                    .child(
                        div()
                            .debug_selector(|| "paged-field".into())
                            .child(ui::field(&self.name)),
                    )
                    .children((0..200).map(|row| div().child(format!("row {row}")))),
            )
        }
    }

    /// Page Up and Down page a dialog's body from a field in it, a screen
    /// at a time, and the field keeps the keyboard.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn a_body_pages_from_a_field_in_it(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            crate::paging::init(cx);
        });
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_, cx) = cx.add_window_view(move |window, cx| {
            let name = cx.new(|cx| InputState::new(window, cx));
            *keep.borrow_mut() = Some(name.clone());
            let form = cx.new(|_| PagedForm { name });
            gpui_component::Root::new(form, window, cx)
        });
        let name = holder.borrow().clone().expect("the form was built");
        cx.update(|window, cx| window.focus(&name.focus_handle(cx), cx));
        cx.run_until_parked();
        let field = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            cx.debug_bounds("paged-field")
                .expect("the field was never drawn")
                .origin
                .y
        };
        let body = cx
            .debug_bounds("dialog-body")
            .expect("the body was never drawn");
        let start = field(cx);
        cx.simulate_keystrokes("pagedown");
        let down = field(cx);
        assert!(down < start, "the body did not page: field at {start:?}");
        cx.simulate_keystrokes("pagedown");
        let screen = down - field(cx);
        assert_eq!(start - down, screen, "a screen each time");
        assert!(screen < body.size.height, "past what the body holds");
        cx.simulate_keystrokes("pageup pageup pageup");
        assert_eq!(field(cx), start, "back at the top, and no further");
        assert!(cx.update(|window, cx| name.focus_handle(cx).is_focused(window)));
    }

    /// A body of fields: a shell box holding `lines` lines, shown `rows`
    /// high, with enough rows under it that the body has to scroll.
    struct WheelForm {
        command: Entity<EditorState>,
        rows: usize,
        wheel_scrolls_body: bool,
    }

    impl Render for WheelForm {
        fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let body = dialog_body("wheel-body", SETTINGS_WIDTH);
            let body = if self.wheel_scrolls_body {
                body.wheel_scrolls_body()
            } else {
                body
            };
            dialog_frame(window).child(
                body.child(
                    div()
                        .debug_selector(|| "wheel-field".into())
                        .child(ui::shell_field(&self.command, self.rows)),
                )
                .children((0..200).map(|row| div().child(format!("row {row}")))),
            )
        }
    }

    fn wheel_form(
        cx: &mut gpui::TestAppContext,
        lines: usize,
        rows: usize,
        wheel_scrolls_body: bool,
    ) -> (Entity<EditorState>, &mut gpui::VisualTestContext) {
        cx.update(gpui_component::init);
        let text = (0..lines)
            .map(|line| format!("echo {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_, cx) = cx.add_window_view(move |window, cx| {
            let command = shell_area("", &text, window, cx);
            *keep.borrow_mut() = Some(command.clone());
            WheelForm {
                command,
                rows,
                wheel_scrolls_body,
            }
        });
        cx.run_until_parked();
        let command = holder.borrow().clone().expect("the form was built");
        (command, cx)
    }

    fn wheel_down_over_field(cx: &mut gpui::VisualTestContext) {
        let field = cx
            .debug_bounds("wheel-field")
            .expect("the field was never drawn");
        cx.simulate_event(gpui::ScrollEvent {
            position: field.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-40.))),
            ..Default::default()
        });
        cx.run_until_parked();
    }

    /// A one-line command has nowhere to scroll to: the editor's habit of
    /// leaving room below the last line scrolled it out of its own box.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn a_one_line_command_does_not_scroll_out_of_its_box(cx: &mut gpui::TestAppContext) {
        let (command, cx) = wheel_form(cx, 1, 6, false);
        wheel_down_over_field(cx);
        let offset = command.read_with(cx, |state, _| state.scroll_offset());
        assert_eq!(offset.y, px(0.), "the command scrolled out of its box");
    }

    /// Over a box with more to show than it has room for, the wheel still
    /// scrolls the page around it and leaves the box where it is.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn the_wheel_over_a_field_scrolls_the_body(cx: &mut gpui::TestAppContext) {
        let (command, cx) = wheel_form(cx, 30, 3, true);
        let before = cx
            .debug_bounds("wheel-field")
            .expect("the field was never drawn")
            .origin
            .y;
        wheel_down_over_field(cx);
        let after = cx
            .debug_bounds("wheel-field")
            .expect("the field was never drawn")
            .origin
            .y;
        assert!(after < before, "the body did not scroll: field at {before}");
        let offset = command.read_with(cx, |state, _| state.scroll_offset());
        assert_eq!(offset.y, px(0.), "the field scrolled instead of the body");
    }

    /// Clicked into, the box has the wheel again: the body stays put and
    /// the box scrolls.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn the_wheel_over_the_focused_field_scrolls_it(cx: &mut gpui::TestAppContext) {
        let (command, cx) = wheel_form(cx, 30, 3, true);
        cx.update(|window, cx| command.read(cx).focus_handle(cx).focus(window, cx));
        cx.run_until_parked();
        let before = cx
            .debug_bounds("wheel-field")
            .expect("the field was never drawn")
            .origin
            .y;
        wheel_down_over_field(cx);
        let after = cx
            .debug_bounds("wheel-field")
            .expect("the field was never drawn")
            .origin
            .y;
        assert_eq!(after, before, "the body scrolled under the focused field");
        let offset = command.read_with(cx, |state, _| state.scroll_offset());
        assert!(offset.y < px(0.), "the focused field did not scroll");
    }

    /// A focused box with nothing more to show leaves the wheel to the
    /// body, as an unfocused one does.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn the_wheel_over_a_focused_field_that_fits_scrolls_the_body(cx: &mut gpui::TestAppContext) {
        let (command, cx) = wheel_form(cx, 2, 3, true);
        cx.update(|window, cx| command.read(cx).focus_handle(cx).focus(window, cx));
        cx.run_until_parked();
        let before = cx
            .debug_bounds("wheel-field")
            .expect("the field was never drawn")
            .origin
            .y;
        wheel_down_over_field(cx);
        let after = cx
            .debug_bounds("wheel-field")
            .expect("the field was never drawn")
            .origin
            .y;
        assert!(after < before, "the body did not scroll: field at {before}");
    }

    /// The same box scrolls itself where the body does not ask for the
    /// wheel: proof that the test above is about the body taking it.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn without_the_body_taking_the_wheel_an_overflowing_field_scrolls(
        cx: &mut gpui::TestAppContext,
    ) {
        let (command, cx) = wheel_form(cx, 30, 3, false);
        wheel_down_over_field(cx);
        let offset = command.read_with(cx, |state, _| state.scroll_offset());
        assert!(offset.y < px(0.), "the field did not scroll at all");
    }
}
