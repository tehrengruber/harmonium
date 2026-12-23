//! The app's keyboard chords, per system.
//!
//! A terminal passes ctrl chords to the program in it, so on Linux and
//! Windows the app takes ctrl-shift ones, which terminals leave free. On
//! macOS the command key is the app's and never reaches a terminal, so the
//! app's chords are cmd ones, as in every Mac terminal.

use gpui::{Keystroke, Modifiers};

/// The chord for one of the app's own commands on `key`: ctrl-shift-`key`,
/// or cmd-`key` on macOS.
macro_rules! app {
    ($key:literal) => {
        if cfg!(target_os = "macos") {
            concat!("cmd-", $key)
        } else {
            concat!("ctrl-shift-", $key)
        }
    };
}

/// The `secondary` modifier spelled out: ctrl, cmd on macOS.
/// `KeyBinding::new` does not know the system, so it cannot read
/// `secondary` itself.
macro_rules! secondary {
    ($key:literal) => {
        if cfg!(target_os = "macos") {
            concat!("cmd-", $key)
        } else {
            concat!("ctrl-", $key)
        }
    };
}

/// Quit.
pub const QUIT: &str = secondary!("q");
/// Submit a form — spawn the task, save the agent or the settings — from
/// anywhere in it.
pub const SUBMIT: &str = secondary!("enter");
/// Send a review comment now, from its editor, where `secondary-enter` adds
/// it to the review.
pub const SEND_NOW: &str = secondary!("shift-enter");

/// A new task in the project on screen.
pub const NEW_TASK: &str = app!("n");
/// A new shell tab for the selected agent.
pub const NEW_TERMINAL_TAB: &str = app!("t");
/// Search the visible terminal's scrollback, or a review tab's diff.
pub const SEARCH_TERMINAL: &str = app!("f");
/// Find in what is shown, where nothing else takes the key: a review's diff.
pub const FIND: &str = secondary!("f");
/// Save the file being edited.
pub const SAVE: &str = secondary!("s");
/// Copy what is marked, where nothing else takes the key: a review's diff.
/// The system's own copy chord, as the diff view binds it.
pub const COPY: &str = secondary!("c");
/// Into the sidebar's project filter.
pub const FOCUS_FILTER: &str = app!("p");

/// Whether a chord with these modifiers belongs to the app rather than to
/// the program in a terminal.
pub fn is_app_chord(modifiers: &Modifiers) -> bool {
    if cfg!(target_os = "macos") {
        modifiers.platform
    } else {
        modifiers.control && modifiers.shift
    }
}

/// Copy the terminal's selection.
pub fn is_copy(keystroke: &Keystroke) -> bool {
    is_app_chord(&keystroke.modifiers) && keystroke.key == "c"
}

/// Paste into the terminal.
pub fn is_paste(keystroke: &Keystroke) -> bool {
    is_app_chord(&keystroke.modifiers) && keystroke.key == "v"
}

/// Whether the system composes a character from option and a key (option-f
/// is `ƒ`). A terminal's meta then sends the key itself after the ESC.
pub const ALT_COMPOSES: bool = cfg!(target_os = "macos");

/// A chord as it is shown to the user: gpui's `secondary` (ctrl, cmd on
/// macOS) spelled out.
pub fn label(chord: &str) -> String {
    let secondary = if cfg!(target_os = "macos") {
        "cmd"
    } else {
        "ctrl"
    };
    chord.replace("secondary", secondary)
}
