//! Terminal backend: wraps `alacritty_terminal`'s PTY + parser and exposes a
//! GPUI entity that views can observe and render.

pub mod element;
pub mod view;

use crate::state;
use alacritty_terminal::event::{Event as AlacEvent, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Boundary, Column, Direction, Line, Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags as CellFlags;
use alacritty_terminal::term::search::RegexSearch;
use alacritty_terminal::term::{Config as TermConfig, Term, TermMode};
use alacritty_terminal::tty::{self, Options as PtyOptions, Shell};
use alacritty_terminal::vte::ansi::{Color as AnsiColor, NamedColor, Rgb as AnsiRgb};
use anyhow::{Context as _, Result};
use futures::channel::mpsc::UnboundedSender;
use futures::StreamExt as _;
use gpui::{
    px, App, AppContext as _, ClipboardItem, Context, Entity, EventEmitter, Keystroke, Pixels,
    Size, Task, TouchPhase,
};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerminalSize {
    pub cell_width: Pixels,
    pub line_height: Pixels,
    pub size: Size<Pixels>,
}

impl Default for TerminalSize {
    fn default() -> Self {
        Self {
            cell_width: px(8.),
            line_height: px(18.),
            size: Size {
                width: px(640.),
                height: px(432.),
            },
        }
    }
}

impl TerminalSize {
    pub fn rows(&self) -> usize {
        ((self.size.height / self.line_height).floor() as usize).max(2)
    }

    pub fn cols(&self) -> usize {
        ((self.size.width / self.cell_width).floor() as usize).max(2)
    }
}

impl Dimensions for TerminalSize {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }

    fn screen_lines(&self) -> usize {
        self.rows()
    }

    fn columns(&self) -> usize {
        self.cols()
    }
}

impl From<TerminalSize> for WindowSize {
    fn from(s: TerminalSize) -> Self {
        WindowSize {
            num_lines: s.rows() as u16,
            num_cols: s.cols() as u16,
            cell_width: f32::from(s.cell_width) as u16,
            cell_height: f32::from(s.line_height) as u16,
        }
    }
}

#[derive(Clone)]
pub struct EventProxy(UnboundedSender<AlacEvent>);

impl EventListener for EventProxy {
    fn send_event(&self, event: AlacEvent) {
        let _ = self.0.unbounded_send(event);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TerminalEvent {
    Exited,
    TitleChanged,
    /// The child wrote to the PTY. Emitted on every wakeup, which is what
    /// makes "the resumed process has painted something" observable.
    Output,
}

/// A selection drag held outside the viewport: how many lines to scroll per
/// tick (positive scrolls up into the scrollback) plus the pointer's column,
/// so the selection can keep growing along the edge that scrolls into view.
#[derive(Clone, Copy)]
struct DragAutoscroll {
    lines: i32,
    column: Column,
    side: Side,
}

/// Button code for "no button", used by motion reports and by the legacy
/// encoding's release event.
pub const NO_BUTTON: u8 = 3;
/// Button code of the left button, the one a drag marks text with.
const LEFT_BUTTON: u8 = 0;

/// A mouse event destined for a program that tracks the mouse. `button` uses
/// the X11 numbering (0 left, 1 middle, 2 right, [`NO_BUTTON`] none); `row`
/// and `column` are 0-based viewport cells.
#[derive(Clone, Copy)]
pub struct MouseReport {
    pub button: u8,
    pub pressed: bool,
    pub motion: bool,
    pub row: usize,
    pub column: usize,
    pub ctrl: bool,
    pub alt: bool,
}

/// The user's selection, in absolute grid coordinates.
///
/// We keep this instead of leaving the selection in `Term`, because the
/// parser throws `Term::selection` away whenever the program erases the
/// region it covers (`ClearMode::Below`/`All`) — which for a full-screen
/// inline TUI like the agent is *every redraw*, several times a second. A
/// selection belongs to the user, not to the program, so ours is the source
/// of truth and gets re-installed before every render and copy.
#[derive(Clone, Copy)]
struct SelectionState {
    ty: SelectionType,
    start: GridPoint,
    start_side: Side,
    end: GridPoint,
    end_side: Side,
}

impl SelectionState {
    fn build(&self) -> Selection {
        let mut selection = Selection::new(self.ty, self.start, self.start_side);
        selection.update(self.end, self.end_side);
        selection
    }

    /// Follow the content when `delta` lines scroll off into the scrollback:
    /// what sat on line `k` is on line `k - delta` afterwards.
    fn shift(&mut self, delta: i32) {
        self.start.line = Line(self.start.line.0 - delta);
        self.end.line = Line(self.end.line.0 - delta);
    }
}

/// What a search should do, as configured in the search dialog.
#[derive(Clone, Copy, Debug)]
pub struct SearchOptions {
    /// Search towards the end of the scrollback rather than the start.
    pub forward: bool,
    /// `Foo` and `foo` are different strings.
    pub match_case: bool,
    /// Continue from the other end when the last match is passed.
    pub wrap: bool,
}

/// The result of one search step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchOutcome {
    /// Selected a match; `wrapped` if it came from the other end.
    Found { wrapped: bool },
    /// The query appears nowhere in the scrollback.
    NoMatch,
    /// There are matches, but only behind us, and wrapping is off.
    EndOfBuffer,
}

/// Escape a literal so it can be used as a search regex.
fn escape_regex(query: &str) -> String {
    const SPECIAL: &str = r"\.+*?()|[]{}^$#&-~";
    let mut escaped = String::with_capacity(query.len());
    for c in query.chars() {
        if SPECIAL.contains(c) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

pub struct Terminal {
    /// Stable id (agent or tab id) naming the on-disk history file.
    id: String,
    pub term: Arc<FairMutex<Term<EventProxy>>>,
    sender: EventLoopSender,
    pub size: TerminalSize,
    pub title: String,
    pub exited: bool,
    /// A mouse selection drag is in progress.
    pub selecting: bool,
    /// Simple selections are created lazily on the first drag movement so a
    /// plain click doesn't highlight a single cell.
    pending_selection: Option<(GridPoint, Side)>,
    /// The user's selection; see [`SelectionState`].
    selection: Option<SelectionState>,
    /// Scrollback size the selection was last aligned against, so output
    /// arriving between two frames can be compensated for.
    selection_history: usize,
    /// Which screen buffer [`Self::selection`] and
    /// [`Self::selection_history`] belong to: the alternate screen the
    /// program draws on is a separate grid with no scrollback at all, so its
    /// history size says nothing about how far the primary screen's lines
    /// have moved, and its lines are not on screen while the program is away
    /// from it.
    selection_alt_screen: bool,
    /// Last cell reported to a mouse-tracking program, so motion is only
    /// reported when the pointer actually changes cell.
    last_mouse_cell: Option<(usize, usize)>,
    /// A button press was forwarded to the program and not yet released.
    /// Its release has to be forwarded too, wherever the pointer ends up —
    /// but a release whose press we never sent must not leak through.
    mouse_pressed: bool,
    /// The ends of a drag that was handed over to a program owning the mouse,
    /// as viewport cells: `(anchor, tip)`.
    program_drag: Option<((usize, usize), (usize, usize))>,
    /// What such a drag went over, read off the grid when the button came up.
    ///
    /// A program that asks for the mouse — `set mouse=a` in vim, its own
    /// default on a machine like this one — selects its own text, and a vim
    /// with no route to the system clipboard (`-xterm_clipboard`, and no `Ms`
    /// capability to send OSC 52 with) leaves the user holding a marked region
    /// that no copy chord can see. The terminal knows which cells the drag
    /// crossed, so it reads them itself: the program's mark becomes copyable as
    /// though the terminal had made it. It is never drawn, since the program
    /// highlights those cells its own way, and any keystroke drops it, so it
    /// cannot go stale behind a redraw.
    program_selection: Option<String>,
    /// Set while a selection drag is held past the top/bottom edge; the task
    /// repeats the scroll because a pointer held still emits no more events.
    autoscroll: Option<DragAutoscroll>,
    autoscroll_task: Option<Task<()>>,
    /// Part of a line scrolled but not yet applied. Trackpads send many
    /// deltas far smaller than a line, which only add up to whole lines
    /// together.
    scroll_remainder: f32,
    /// Whether this terminal's scrollback is written to disk on shutdown and
    /// replayed on the next start. Only shell tabs persist; agent terminals
    /// resume via their own session command and repaint themselves.
    persist_history: bool,
    /// Cleared when the tab is removed for good, so dropping the entity
    /// doesn't leave an orphaned history file behind.
    save_history_on_drop: bool,
    /// Output has arrived since the scrollback was last written out, so the
    /// file on disk is behind the grid. Drives [`Terminal::autosave_history`].
    unsaved_output: bool,
    /// The PTY child — the shell itself, since it is `exec`ed over the `sh`
    /// we spawn. Kept to read its working directory; see [`Terminal::cwd`].
    pid: u32,
}

impl EventEmitter<TerminalEvent> for Terminal {}

impl Terminal {
    /// Spawn `program args...` in a fresh PTY rooted at `workdir`. `id` names
    /// the history file written when this terminal is dropped; the file is
    /// only written when `persist_history` is set.
    pub fn create(
        id: String,
        program: String,
        args: Vec<String>,
        env_overrides: Vec<(String, String)>,
        workdir: PathBuf,
        persist_history: bool,
        cx: &mut App,
    ) -> Result<Entity<Terminal>> {
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let proxy = EventProxy(tx);

        let size = TerminalSize::default();
        let config = TermConfig {
            scrolling_history: 10_000,
            ..Default::default()
        };
        let term = Arc::new(FairMutex::new(Term::new(config, &size, proxy.clone())));

        // Overrides only: alacritty's `tty::new` never calls `env_clear`, so
        // the child already inherits our environment and these entries are
        // applied on top of it. Copying the whole environment in here would
        // also let an inherited WINDOWID clobber alacritty's per-PTY value.
        let mut env: HashMap<String, String> = HashMap::from([
            ("TERM".to_string(), "xterm-256color".to_string()),
            ("COLORTERM".to_string(), "truecolor".to_string()),
        ]);
        // Anything configured on the command wins over our defaults.
        env.extend(env_overrides);

        let options = PtyOptions {
            shell: Some(Shell::new(program.clone(), args)),
            working_directory: Some(workdir.clone()),
            drain_on_exit: false,
            env,
        };
        #[cfg(test)]
        tests::RealPtys::assert_held();
        let pty = tty::new(&options, size.into(), 0)
            .with_context(|| format!("spawning `{program}` in {}", workdir.display()))?;
        // Taken before the event loop swallows the PTY, which owns the child
        // from here on and hands out nothing.
        let pid = pty.child().id();

        let event_loop = EventLoop::new(term.clone(), proxy, pty, false, false)
            .context("starting terminal event loop")?;
        let sender = event_loop.channel();
        let reader = event_loop.spawn();
        // Nothing waits for the reader: a closed terminal's process exits in
        // its own time. A test can't leave it running, see `tests::RealPtys`.
        #[cfg(test)]
        tests::RealPtys::adopt(sender.clone(), reader);
        #[cfg(not(test))]
        drop(reader);

        Ok(cx.new(|cx: &mut Context<Terminal>| {
            cx.spawn(async move |this, cx| {
                while let Some(event) = rx.next().await {
                    let Ok(()) = this.update(cx, |terminal: &mut Terminal, cx| {
                        terminal.process_event(event, cx);
                    }) else {
                        break;
                    };
                }
            })
            .detach();

            Terminal {
                id,
                term,
                sender,
                size,
                title: program,
                exited: false,
                selecting: false,
                pending_selection: None,
                selection: None,
                selection_history: 0,
                selection_alt_screen: false,
                last_mouse_cell: None,
                mouse_pressed: false,
                program_drag: None,
                program_selection: None,
                autoscroll: None,
                autoscroll_task: None,
                scroll_remainder: 0.,
                persist_history,
                save_history_on_drop: true,
                unsaved_output: false,
                pid,
            }
        }))
    }

    fn process_event(&mut self, event: AlacEvent, cx: &mut Context<Self>) {
        match event {
            AlacEvent::Wakeup => {
                self.unsaved_output = true;
                cx.emit(TerminalEvent::Output);
                cx.notify();
            }
            AlacEvent::Title(title) => {
                self.title = title;
                cx.emit(TerminalEvent::TitleChanged);
                cx.notify();
            }
            AlacEvent::ResetTitle => {
                self.title.clear();
                cx.notify();
            }
            AlacEvent::PtyWrite(text) => self.write(text.into_bytes()),
            AlacEvent::ClipboardStore(_, text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            AlacEvent::ClipboardLoad(_, formatter) => {
                let text = cx
                    .read_from_clipboard()
                    .and_then(|item| item.text())
                    .unwrap_or_default();
                self.write(formatter(&text).into_bytes());
            }
            AlacEvent::ColorRequest(index, formatter) => {
                let rgb = palette_rgb(index);
                self.write(formatter(rgb).into_bytes());
            }
            AlacEvent::TextAreaSizeRequest(formatter) => {
                let window_size: WindowSize = self.size.into();
                self.write(formatter(window_size).into_bytes());
            }
            AlacEvent::Exit | AlacEvent::ChildExit(_) => {
                self.exited = true;
                cx.emit(TerminalEvent::Exited);
                cx.notify();
            }
            AlacEvent::MouseCursorDirty | AlacEvent::Bell | AlacEvent::CursorBlinkingChange => {}
        }
    }

    pub fn write(&self, bytes: Vec<u8>) {
        let _ = self.sender.send(Msg::Input(Cow::Owned(bytes)));
    }

    pub fn resize(&mut self, new_size: TerminalSize) {
        if self.size == new_size {
            return;
        }
        self.size = new_size;
        let _ = self.sender.send(Msg::Resize(new_size.into()));
        self.term.lock().resize(new_size);
    }

    /// Capture and write this terminal's scrollback history to disk.
    /// No-op for terminals that don't persist (agent sessions).
    pub fn save_history(&mut self) {
        if !self.persist_history {
            return;
        }
        // Cleared up front: a write that fails has still had its shot at this
        // output, and retrying it every interval would only repeat the error.
        self.unsaved_output = false;
        self.write_history_to(state::terminal_history_path(&self.id), "");
    }

    /// Write the scrollback out wherever asked, whatever this terminal's own
    /// persistence setting — an agent session being restarted hands its
    /// output to the one replacing it this way, and an agent terminal never
    /// saves on its own.
    ///
    /// `trailer` is written after it, for whatever the next session should
    /// find already on its screen: the restart rule, in the one case that
    /// passes anything. Its presence alone is enough to write the file —
    /// a restart is worth marking even if the screen it happened on was
    /// empty.
    pub fn write_history_to(&self, path: PathBuf, trailer: &str) {
        let history = self.capture_history();
        if history.is_empty() && trailer.is_empty() {
            let _ = std::fs::remove_file(path);
            return;
        }
        // Trailing newline so the replayed shell's prompt starts on its own
        // line: the shell redraws its prompt line on the first resize, which
        // would otherwise erase the last history line sharing it.
        let mut text = history.join("\n");
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(trailer);
        // Atomically, because this now runs while the session is live: a tab
        // interrupted mid-write would otherwise keep a torn file, and a torn
        // capture replays a half-finished escape sequence into the next shell.
        if let Err(error) = crate::fsutil::write_atomic(&path, text.as_bytes(), None) {
            crate::log::error(format!(
                "could not write scrollback {}: {error:#}",
                path.display()
            ));
        }
    }

    /// Write the scrollback out, but only if anything has been printed since
    /// the last write. Called on a timer, so a session that ends without ever
    /// getting to shut down — a power cut, an OOM kill, a crash — loses one
    /// interval of scrollback instead of everything since launch.
    pub fn autosave_history(&mut self) {
        if self.unsaved_output {
            self.save_history();
        }
    }

    /// Where the shell in this terminal currently is, as the kernel tracks it.
    ///
    /// The shell cannot be asked — a `pwd` would have to be typed into its
    /// input and read back out of its output — but the kernel tracks the same
    /// thing, and `cd` is the shell changing its own working directory, so the
    /// symlink is exactly what the prompt would print. A child in the
    /// foreground doesn't move it; the shell itself never chdirs for one.
    ///
    /// `None` once the process is gone, and for a directory that has been
    /// deleted underneath it — the kernel marks that path `(deleted)`.
    ///
    /// That marker is why there is no `is_dir()` here. This runs for every
    /// live terminal on every save, and a worktree on a network share would
    /// make each one a round trip to the server — a slow share would stall
    /// the window on every click, a hung one would stop it dead, and an
    /// `fsync` or a `stat` already in flight cannot be cancelled. The
    /// `readlink` costs nothing by comparison: the kernel answers it out of
    /// the dentry cache without touching the filesystem at all.
    pub fn cwd(&self) -> Option<PathBuf> {
        crate::platform::process_cwd(self.pid)
    }

    /// Skip the history write on drop, leaving any file on disk untouched.
    /// Used for a terminal that has been superseded: its replacement owns the
    /// history file from now on and must not have it overwritten later.
    pub fn forget_history(&mut self) {
        self.save_history_on_drop = false;
    }

    /// Skip the history write on drop and delete any saved file — used when
    /// the tab is removed for good rather than the app shutting down.
    pub fn discard_history(&mut self) {
        self.save_history_on_drop = false;
        let _ = std::fs::remove_file(state::terminal_history_path(&self.id));
    }

    /// The visible screen as plain text, one line per row.
    pub fn screen_text(&self) -> String {
        let term = self.term.lock();
        let grid = term.grid();
        let mut text = String::new();
        for line in 0..grid.screen_lines() {
            for cell in grid[Line(line as i32)].into_iter() {
                text.push(if cell.c == '\0' { ' ' } else { cell.c });
            }
            text.push('\n');
        }
        text
    }

    /// Capture all lines currently in the terminal grid (scrollback + visible)
    /// as ANSI-styled text: cell colors and attributes are re-encoded as SGR
    /// escape sequences so a replay through the PTY restores the styling.
    /// Trailing blank cells and trailing empty lines are trimmed.
    pub fn capture_history(&self) -> Vec<String> {
        use alacritty_terminal::grid::Dimensions;
        use alacritty_terminal::index::Line;

        let style_flags = CellFlags::BOLD
            | CellFlags::DIM
            | CellFlags::ITALIC
            | CellFlags::UNDERLINE
            | CellFlags::INVERSE
            | CellFlags::STRIKEOUT;
        let default_style = (
            AnsiColor::Named(NamedColor::Foreground),
            AnsiColor::Named(NamedColor::Background),
            CellFlags::empty(),
        );

        let term = self.term.lock();
        let grid = term.grid();
        let total = grid.total_lines();
        let screen = grid.screen_lines();
        let history = total.saturating_sub(screen);
        let mut lines = Vec::with_capacity(total);

        for i in 0..total {
            // History lines have negative indices; visible lines are 0..screen-1.
            let line_idx = Line(i as i32 - history as i32);
            let row = &grid[line_idx];
            let mut text = String::new();
            // Byte length of `text` up to the last cell worth keeping, so
            // trailing default-background blanks (and their escapes) drop off.
            let mut keep = 0;
            // Each line starts from the reset state; the previous line ends
            // with a reset whenever it emitted any styling.
            let mut current = default_style;
            for cell in row.into_iter() {
                if cell
                    .flags
                    .intersects(CellFlags::WIDE_CHAR_SPACER | CellFlags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                let style = (cell.fg, cell.bg, cell.flags & style_flags);
                if style != current {
                    text.push_str(&sgr_sequence(cell.fg, cell.bg, cell.flags & style_flags));
                    current = style;
                }
                let c = if cell.c == '\0' { ' ' } else { cell.c };
                text.push(c);
                // A space is only truly invisible on the default background
                // without inverse/underline/strikeout styling.
                let blank = c == ' '
                    && cell.bg == default_style.1
                    && !cell.flags.intersects(
                        CellFlags::INVERSE | CellFlags::UNDERLINE | CellFlags::STRIKEOUT,
                    );
                if !blank {
                    keep = text.len();
                }
            }
            text.truncate(keep);
            if text.contains('\x1b') {
                text.push_str("\x1b[0m");
            }
            lines.push(text);
        }

        // Drop trailing empty lines.
        while lines.last().map(|l| l.is_empty()).unwrap_or(false) {
            lines.pop();
        }

        lines
    }

    pub fn scroll_lines(&mut self, delta: i32, cx: &mut Context<Self>) {
        self.term.lock().scroll_display(Scroll::Delta(delta));
        cx.notify();
    }

    /// Add a scroll of `lines` (fractional; positive scrolls up/back) to what
    /// is left over from earlier events of the gesture, and take out the
    /// whole lines to scroll now.
    pub fn accumulate_scroll(&mut self, lines: f32, phase: TouchPhase) -> i32 {
        take_whole_lines(&mut self.scroll_remainder, lines, phase)
    }

    /// Handle a wheel scroll of `lines` (positive scrolls up/back) with the
    /// pointer over viewport cell `row`/`column`, the way a real terminal
    /// does — which is what makes the wheel work inside full-screen programs
    /// like the agent TUI, where our own scrollback is empty:
    ///
    /// - the program tracks the mouse: report the wheel and let it scroll;
    /// - alternate screen (no scrollback of its own) with alternate-scroll
    ///   enabled: translate the wheel into arrow keys, like xterm;
    /// - otherwise: move our viewport over the scrollback.
    pub fn scroll_wheel(&mut self, lines: i32, row: usize, column: usize, cx: &mut Context<Self>) {
        if lines == 0 {
            return;
        }
        let mode = *self.term.lock().mode();
        let count = lines.unsigned_abs() as usize;

        if mode.intersects(TermMode::MOUSE_MODE) {
            let button = if lines > 0 { 64 } else { 65 };
            let mut bytes = Vec::new();
            for _ in 0..count {
                if let Some(report) = mouse_report(button, row, column, mode, true) {
                    bytes.extend_from_slice(&report);
                }
            }
            if !bytes.is_empty() {
                self.write(bytes);
            }
            return;
        }

        if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            let seq: &[u8] = match (lines > 0, mode.contains(TermMode::APP_CURSOR)) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            let mut bytes = Vec::with_capacity(seq.len() * count);
            for _ in 0..count {
                bytes.extend_from_slice(seq);
            }
            self.write(bytes);
            return;
        }

        self.scroll_lines(lines, cx);
    }

    pub fn paste(&mut self, text: &str) {
        self.clear_selection();
        let mode = *self.term.lock().mode();
        let bytes = if mode.contains(TermMode::BRACKETED_PASTE) {
            let mut b = b"\x1b[200~".to_vec();
            b.extend_from_slice(text.replace('\x1b', "").as_bytes());
            b.extend_from_slice(b"\x1b[201~");
            b
        } else {
            text.replace('\n', "\r").into_bytes()
        };
        self.scroll_to_bottom();
        self.write(bytes);
    }

    fn scroll_to_bottom(&self) {
        self.term.lock().scroll_display(Scroll::Bottom);
    }

    /// Translate a keystroke to terminal input. Returns true if consumed.
    ///
    /// Shift with Page Up or Down pages through the scrollback instead, as
    /// in most terminals, the program's or not. On the alternate screen
    /// there is none, and the program gets the key.
    ///
    /// A bare Ctrl-C is the copy chord while something is marked, and the
    /// program's interrupt at every other moment — see the comment where it
    /// is decided.
    pub fn try_keystroke(&mut self, keystroke: &Keystroke, cx: &mut Context<Self>) -> bool {
        let mode = *self.term.lock().mode();
        let mods = &keystroke.modifiers;
        let shift_only = mods.shift && !(mods.control || mods.alt || mods.platform);
        if shift_only && !mode.contains(TermMode::ALT_SCREEN) {
            let page = match keystroke.key.as_str() {
                "pageup" => Some(Scroll::PageUp),
                "pagedown" => Some(Scroll::PageDown),
                _ => None,
            };
            if let Some(page) = page {
                self.term.lock().scroll_display(page);
                cx.notify();
                return true;
            }
        }
        // Ctrl-C names the program's interrupt and the user's copy at once, and
        // a terminal cannot serve both. What is marked decides, as it does in
        // Windows Terminal: with a selection on screen, Ctrl-C copies it; with
        // none, the program gets its SIGINT.
        //
        // The copy drops the mark, so a second Ctrl-C is the interrupt without
        // first having to click to clear the selection — the trap every
        // terminal that copies this way has to answer for. And the selection
        // has to be *on* the screen being shown to copy at all: a mark left on
        // the shell's grid while a full-screen program covers it reads as
        // nothing selected here, and the program keeps its interrupt. So does
        // a mark that output has carried up out of view: Ctrl-C pressed to
        // stop a stream is not a copy of a line the user can no longer see.
        // Ahead of the exited check below, because a mark in a tab whose
        // program has gone is only ever a copy.
        if keystroke.key == "c"
            && mods.control
            && !(mods.shift || mods.alt || mods.platform)
            && self.marked_in_view()
        {
            if let Some(text) = self.selection_text() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                self.clear_selection();
                cx.notify();
                return true;
            }
        }
        if self.exited {
            return false;
        }
        if let Some(bytes) = keystroke_to_bytes(keystroke, mode) {
            self.clear_selection();
            self.scroll_to_bottom();
            self.write(bytes);
            cx.notify();
            true
        } else {
            false
        }
    }

    // ---- Search ----

    /// Find `query` in the scrollback and select the match, scrolling it into
    /// view. Searching continues from the current selection — which is where
    /// the previous match left it — so repeated calls walk through the
    /// matches, and a click elsewhere resumes from there instead.
    pub fn search(
        &mut self,
        query: &str,
        options: SearchOptions,
        cx: &mut Context<Self>,
    ) -> Result<SearchOutcome> {
        if query.is_empty() {
            return Ok(SearchOutcome::NoMatch);
        }
        // alacritty applies smart case (insensitive unless the query has an
        // uppercase letter), which is not a setting the user chose. Inline
        // flags override it in both directions, and escaping keeps the query
        // literal — this is a search box, not a regex console.
        let pattern = format!(
            "{}{}",
            if options.match_case { "(?-i)" } else { "(?i)" },
            escape_regex(query)
        );
        let mut regex = RegexSearch::new(&pattern)
            .map_err(|error| anyhow::anyhow!("invalid search pattern: {error}"))?;

        // Align our selection with any output that arrived since the last
        // frame, so the origin below refers to the right cells.
        self.sync_selection();
        let term = self.term.clone();
        let mut term = term.lock();

        let direction = if options.forward {
            Direction::Right
        } else {
            Direction::Left
        };
        let display_offset = term.grid().display_offset() as i32;
        let last_line = Line(term.screen_lines() as i32 - display_offset - 1);
        let last_column = Column(term.columns().saturating_sub(1));
        let origin = match (&self.selection, options.forward) {
            // Just past the current match, so it isn't found again.
            (Some(state), true) => {
                GridPoint::new(state.end.line, state.end.column).add(&*term, Boundary::Grid, 1)
            }
            (Some(state), false) => {
                GridPoint::new(state.start.line, state.start.column).sub(&*term, Boundary::Grid, 1)
            }
            // Nothing selected: start from the edge of what's on screen.
            (None, true) => GridPoint::new(Line(-display_offset), Column(0)),
            (None, false) => GridPoint::new(last_line, last_column),
        };

        // `search_next` always wraps, so wrapping is detected rather than
        // requested: a match that landed behind us is one that came around.
        let Some(found) = term.search_next(&mut regex, origin, direction, Side::Left, None) else {
            return Ok(SearchOutcome::NoMatch);
        };
        let wrapped = if options.forward {
            *found.start() < origin
        } else {
            *found.start() > origin
        };
        if wrapped && !options.wrap {
            return Ok(SearchOutcome::EndOfBuffer);
        }

        self.selection = Some(SelectionState {
            ty: SelectionType::Simple,
            start: *found.start(),
            start_side: Side::Left,
            end: *found.end(),
            end_side: Side::Right,
        });
        self.selection_history = term.history_size();
        self.selection_alt_screen = term.mode().contains(TermMode::ALT_SCREEN);
        term.selection = self.selection.as_ref().map(|state| state.build());
        term.scroll_to_point(*found.start());
        drop(term);
        cx.notify();
        Ok(SearchOutcome::Found { wrapped })
    }

    // ---- Mouse selection ----

    pub fn begin_selection(
        &mut self,
        kind: SelectionType,
        point: GridPoint,
        side: Side,
        cx: &mut Context<Self>,
    ) {
        // The grid the point came from is the one the program is showing, and
        // its history is what later output is measured against.
        let (history, alt_screen) = {
            let term = self.term.lock();
            (
                term.history_size(),
                term.mode().contains(TermMode::ALT_SCREEN),
            )
        };
        if kind == SelectionType::Simple {
            self.selection = None;
            self.pending_selection = Some((point, side));
        } else {
            self.selection = Some(SelectionState {
                ty: kind,
                start: point,
                start_side: side,
                end: point,
                end_side: side,
            });
            self.pending_selection = None;
        }
        // Whatever the program had marked is superseded by a mark of ours.
        self.program_selection = None;
        self.program_drag = None;
        self.selection_history = history;
        self.selection_alt_screen = alt_screen;
        self.selecting = true;
        cx.notify();
    }

    pub fn drag_selection(&mut self, point: GridPoint, side: Side, cx: &mut Context<Self>) {
        if !self.selecting {
            return;
        }
        self.extend_selection(point, side);
        cx.notify();
    }

    /// Move the selection's loose end, turning a pending simple selection
    /// into a real one on the first drag.
    fn extend_selection(&mut self, point: GridPoint, side: Side) {
        if let Some((start, start_side)) = self.pending_selection.take() {
            self.selection = Some(SelectionState {
                ty: SelectionType::Simple,
                start,
                start_side,
                end: point,
                end_side: side,
            });
        } else if let Some(state) = self.selection.as_mut() {
            state.end = point;
            state.end_side = side;
        }
    }

    /// Re-install the selection into the parser's term ahead of a render or
    /// a copy, compensating for output that scrolled into the scrollback
    /// since the last sync — but only while the program is still showing the
    /// screen the selection was made on, since the other screen's scrollback
    /// tells us nothing about where these lines went. The parser may drop or
    /// rotate the copy it holds at any time — ours is authoritative and
    /// overwrites it here.
    pub fn sync_selection(&mut self) {
        let term = self.term.clone();
        let mut term = term.lock();
        let alt_screen = term.mode().contains(TermMode::ALT_SCREEN);
        let history = term.history_size();
        match self.selection.as_mut() {
            // The program has switched screens since the selection was made,
            // so these lines are not on the grid being read. Neither draw
            // them nor copy them, and above all do not "compensate" for the
            // scrollback: the other screen's history size is not a measure of
            // how far these lines moved, so the shift would push the
            // selection off it and into unrelated text.
            //
            // A selection of the shell's screen waits out the program's
            // excursion: the primary grid keeps its lines and its scrollback
            // across the swap, so it is still the right text when the program
            // leaves. A selection of the program's own screen dies with it,
            // because the alternate grid is wiped on entry — nothing there
            // can still be on screen next time.
            Some(_) if alt_screen != self.selection_alt_screen => {
                term.selection = None;
                if self.selection_alt_screen {
                    self.selection = None;
                    self.pending_selection = None;
                }
            }
            Some(state) => {
                let delta = history as i32 - self.selection_history as i32;
                if delta != 0 {
                    state.shift(delta);
                }
                term.selection = Some(state.build());
                self.selection_history = history;
            }
            None => term.selection = None,
        }
    }

    /// Drop the selection, e.g. because the user typed or pasted.
    fn clear_selection(&mut self) {
        self.selection = None;
        self.pending_selection = None;
        self.program_selection = None;
        self.term.lock().selection = None;
    }

    /// The text a drag handed to the program went over, between the cells it
    /// started and ended on. Read through the parser's own `Selection`, so what
    /// it copies is what the same drag over a terminal-owned screen would:
    /// trailing blanks off each row, the tip's own cell included.
    fn dragged_text(&self, anchor: (usize, usize), tip: (usize, usize)) -> Option<String> {
        let mut term = self.term.lock();
        let offset = term.grid().display_offset() as i32;
        let last_column = term.columns().saturating_sub(1);
        let point = |cell: (usize, usize)| {
            GridPoint::new(
                Line(cell.0 as i32 - offset),
                Column(cell.1.min(last_column)),
            )
        };
        // The earlier end takes its cell's left side and the later its right,
        // whichever way the drag went: the parser orders the two points but
        // keeps their sides, and a drag up or leftwards would lose both end
        // cells.
        let (first, last) = (point(anchor.min(tip)), point(anchor.max(tip)));
        let mut selection = Selection::new(SelectionType::Simple, first, Side::Left);
        selection.update(last, Side::Right);
        term.selection = Some(selection);
        let text = term
            .selection_to_string()
            .filter(|text| !text.trim().is_empty());
        // Hand the parser's copy straight back: `sync_selection` decides what
        // stands there, and a drag the program kept is not a selection of ours
        // to draw.
        term.selection = None;
        text
    }

    /// Whether the running program asked to receive mouse events. Callers
    /// still decide: holding shift takes the mouse back for a terminal-side
    /// selection, exactly as in xterm and VTE.
    pub fn wants_mouse(&self) -> bool {
        self.term.lock().mode().intersects(TermMode::MOUSE_MODE)
    }

    /// Whether a forwarded press is still outstanding; see [`Self::mouse_pressed`].
    pub fn mouse_pressed(&self) -> bool {
        self.mouse_pressed
    }

    /// Forward a press, release or motion to a program that tracks the mouse,
    /// so it can run its own selection and scrolling (which is how full-screen
    /// TUIs let you select their own scrollback).
    pub fn report_mouse(&mut self, report: MouseReport) {
        let mode = *self.term.lock().mode();
        if !mode.intersects(TermMode::MOUSE_MODE) {
            return;
        }
        if report.motion {
            // 1002 reports motion only while a button is held, 1003 always.
            let wanted = if report.button == NO_BUTTON {
                mode.contains(TermMode::MOUSE_MOTION)
            } else {
                mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION)
            };
            if !wanted || self.last_mouse_cell == Some((report.row, report.column)) {
                return;
            }
        }
        self.last_mouse_cell = Some((report.row, report.column));
        if !report.motion {
            self.mouse_pressed = report.pressed;
        }

        // Keep the ends of a drag the program is making its own selection with,
        // and read the cells under them when the button comes up: see
        // [`Terminal::program_selection`].
        // Only the left button marks text; the others extend, paste or open
        // menus in the program, and their drags are not a mark to copy.
        let cell = (report.row, report.column);
        if report.button == LEFT_BUTTON {
            match (report.motion, report.pressed) {
                (false, true) => self.program_drag = Some((cell, cell)),
                (true, _) => {
                    if let Some((_, tip)) = self.program_drag.as_mut() {
                        *tip = cell;
                    }
                }
                (false, false) => {
                    // The release's own cell is the tip: a program that asked
                    // for presses and releases only (1000) sees no motion.
                    let drag = self.program_drag.take().map(|(anchor, _)| (anchor, cell));
                    // A press and a release in the same cell is a click, which
                    // the program took as movement, not a mark: it clears
                    // whatever the last drag left.
                    self.program_selection = drag
                        .filter(|(anchor, tip)| anchor != tip)
                        .and_then(|(anchor, tip)| self.dragged_text(anchor, tip));
                }
            }
        }

        let mut code = report.button;
        if report.motion {
            code += 32;
        }
        if report.alt {
            code += 8;
        }
        if report.ctrl {
            code += 16;
        }
        if let Some(bytes) = mouse_report(code, report.row, report.column, mode, report.pressed) {
            self.write(bytes);
        }
    }

    pub fn end_selection(&mut self) {
        self.selecting = false;
        self.pending_selection = None;
        // Dropping the task cancels the timer.
        self.autoscroll = None;
        self.autoscroll_task = None;
    }

    /// Drive scrolling for a drag held past the top or bottom edge: `spec` is
    /// `(lines per tick, pointer column, side)`, or `None` once the pointer is
    /// back inside the viewport. A pointer resting outside emits no further
    /// mouse events, so the scroll has to repeat on its own.
    pub fn set_drag_autoscroll(
        &mut self,
        spec: Option<(i32, Column, Side)>,
        cx: &mut Context<Self>,
    ) {
        let Some((lines, column, side)) = spec else {
            self.autoscroll = None;
            self.autoscroll_task = None;
            return;
        };
        let already_running = self.autoscroll.is_some();
        self.autoscroll = Some(DragAutoscroll {
            lines,
            column,
            side,
        });
        if already_running {
            return;
        }
        self.autoscroll_task = Some(cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(40))
                .await;
            let keep_scrolling = this
                .update(cx, |terminal, cx| terminal.autoscroll_tick(cx))
                .unwrap_or(false);
            if !keep_scrolling {
                break;
            }
        }));
    }

    /// One auto-scroll step: move the viewport, then drag the selection's end
    /// onto the line that just scrolled into view at that edge.
    fn autoscroll_tick(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(autoscroll) = self.autoscroll else {
            return false;
        };
        if !self.selecting {
            self.autoscroll = None;
            return false;
        }
        let point = {
            let mut term = self.term.lock();
            term.scroll_display(Scroll::Delta(autoscroll.lines));
            let display_offset = term.grid().display_offset() as i32;
            // Scrollback lines are negative: the top visible line is
            // `-display_offset`, the bottom one `screen_lines - 1` below it.
            let line = if autoscroll.lines > 0 {
                Line(-display_offset)
            } else {
                Line(term.screen_lines() as i32 - 1 - display_offset)
            };
            GridPoint::new(line, autoscroll.column)
        };
        self.extend_selection(point, autoscroll.side);
        cx.notify();
        true
    }

    /// Whether a mark is in view for a bare Ctrl-C to copy: a selection of ours
    /// with a row on the screen as it is scrolled now, or, with none, a drag
    /// the program was given, which was made on the screen in view.
    fn marked_in_view(&mut self) -> bool {
        self.sync_selection();
        let term = self.term.lock();
        match term.selection.as_ref().and_then(|s| s.to_range(&*term)) {
            Some(range) => {
                let top = -(term.grid().display_offset() as i32);
                let bottom = top + term.screen_lines() as i32 - 1;
                range.start.line.0 <= bottom && range.end.line.0 >= top
            }
            None => self.program_selection.is_some(),
        }
    }

    pub fn selection_text(&mut self) -> Option<String> {
        self.sync_selection();
        let ours = self
            .term
            .lock()
            .selection_to_string()
            .filter(|text| !text.is_empty());
        if ours.is_some() {
            return ours;
        }
        // Nothing of ours is marked, so the only mark there can be is a drag the
        // program was given — which is what a copy has to fall back on while it
        // owns the mouse.
        self.program_selection.clone()
    }

    pub fn shutdown(&self) {
        let _ = self.sender.send(Msg::Shutdown);
    }
}

/// Encode a mouse event for a program that requested mouse reporting.
/// `button` follows the X11 numbering (64/65 are wheel up/down); `row` and
/// `column` are 0-based viewport cells. The legacy encoding can't express
/// coordinates past 222, in which case no report is sent.
fn mouse_report(
    button: u8,
    row: usize,
    column: usize,
    mode: TermMode,
    pressed: bool,
) -> Option<Vec<u8>> {
    if mode.contains(TermMode::SGR_MOUSE) {
        // SGR distinguishes press from release by the final byte, so the
        // button survives into the release event.
        let final_byte = if pressed { 'M' } else { 'm' };
        Some(format!("\x1b[<{button};{};{}{final_byte}", column + 1, row + 1).into_bytes())
    } else if row < 223 && column < 223 {
        // The legacy encoding has no release button: 3 means "let go", and
        // which button it was is lost.
        let button = if pressed {
            button
        } else {
            3 | (button & !0b11)
        };
        Some(vec![
            0x1b,
            b'[',
            b'M',
            32 + button,
            (32 + 1 + column) as u8,
            (32 + 1 + row) as u8,
        ])
    } else {
        None
    }
}

/// Encode a cell style as one SGR sequence, starting from the reset state.
/// Default foreground/background are covered by the leading `0`.
fn sgr_sequence(fg: AnsiColor, bg: AnsiColor, flags: CellFlags) -> String {
    use std::fmt::Write as _;

    let mut params = String::from("0");
    for (flag, code) in [
        (CellFlags::BOLD, 1),
        (CellFlags::DIM, 2),
        (CellFlags::ITALIC, 3),
        (CellFlags::UNDERLINE, 4),
        (CellFlags::INVERSE, 7),
        (CellFlags::STRIKEOUT, 9),
    ] {
        if flags.contains(flag) {
            let _ = write!(params, ";{code}");
        }
    }
    for (color, foreground) in [(fg, true), (bg, false)] {
        match color {
            AnsiColor::Named(named) => {
                if let Some(code) = named_sgr(named, foreground) {
                    let _ = write!(params, ";{code}");
                }
            }
            AnsiColor::Indexed(i) => {
                let _ = write!(params, ";{};5;{i}", if foreground { 38 } else { 48 });
            }
            AnsiColor::Spec(rgb) => {
                let _ = write!(
                    params,
                    ";{};2;{};{};{}",
                    if foreground { 38 } else { 48 },
                    rgb.r,
                    rgb.g,
                    rgb.b
                );
            }
        }
    }
    format!("\x1b[{params}m")
}

/// SGR color code for a named color, or `None` for the terminal defaults
/// (which the reset in [`sgr_sequence`] already restores). Dim variants map
/// to their base color; the DIM attribute flag carries the dimming.
fn named_sgr(named: NamedColor, foreground: bool) -> Option<u16> {
    use NamedColor::*;
    let (index, bright) = match named {
        Black | DimBlack => (0, false),
        Red | DimRed => (1, false),
        Green | DimGreen => (2, false),
        Yellow | DimYellow => (3, false),
        Blue | DimBlue => (4, false),
        Magenta | DimMagenta => (5, false),
        Cyan | DimCyan => (6, false),
        White | DimWhite => (7, false),
        BrightBlack => (0, true),
        BrightRed => (1, true),
        BrightGreen => (2, true),
        BrightYellow => (3, true),
        BrightBlue => (4, true),
        BrightMagenta => (5, true),
        BrightCyan => (6, true),
        BrightWhite => (7, true),
        Foreground | Background | Cursor | BrightForeground | DimForeground => return None,
    };
    Some(match (foreground, bright) {
        (true, false) => 30 + index,
        (true, true) => 90 + index,
        (false, false) => 40 + index,
        (false, true) => 100 + index,
    })
}

/// History is written when the entity is dropped: this covers graceful quit,
/// tab/agent teardown, and the window being closed by the window manager
/// (WM_DELETE_WINDOW), where gpui removes the window — and drops its entities —
/// before `on_app_quit` observers run.
fn take_whole_lines(remainder: &mut f32, lines: f32, phase: TouchPhase) -> i32 {
    // A new gesture starts afresh, not with a leftover from the last one.
    if phase == TouchPhase::Started {
        *remainder = 0.;
    }
    *remainder += lines;
    let whole = remainder.trunc();
    *remainder -= whole;
    whole as i32
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if self.save_history_on_drop {
            self.save_history();
        }
        self.shutdown();
    }
}

fn keystroke_to_bytes(keystroke: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
    let mods = keystroke.modifiers;
    let app_cursor = mode.contains(TermMode::APP_CURSOR);

    // Leave the app's chords (paste among them, handled by the view) to it.
    if crate::platform::keys::is_app_chord(&mods) {
        return None;
    }

    let mod_code: Option<u8> = {
        // xterm modifier encoding: 1 + shift(1) + alt(2) + ctrl(4)
        let mut code = 1u8;
        if mods.shift {
            code += 1;
        }
        if mods.alt {
            code += 2;
        }
        if mods.control {
            code += 4;
        }
        (code > 1).then_some(code)
    };

    let cursor_seq = |c: char| -> Vec<u8> {
        match mod_code {
            Some(m) => format!("\x1b[1;{m}{c}").into_bytes(),
            None if app_cursor => format!("\x1bO{c}").into_bytes(),
            None => format!("\x1b[{c}").into_bytes(),
        }
    };
    let tilde_seq = |n: u8| -> Vec<u8> {
        match mod_code {
            Some(m) => format!("\x1b[{n};{m}~").into_bytes(),
            None => format!("\x1b[{n}~").into_bytes(),
        }
    };

    let bytes = match keystroke.key.as_str() {
        // Shift-enter and alt-enter mean "newline, don't submit" to a TUI that
        // reads a multi-line prompt (Claude Code among them), but a bare CR is
        // indistinguishable from plain enter and submits instead. Send the
        // escape-prefixed CR terminals emit for alt-enter — the same sequence
        // Claude Code's own `/terminal-setup` binds shift-enter to elsewhere.
        "enter" if mods.shift || mods.alt => b"\x1b\r".to_vec(),
        "enter" => vec![b'\r'],
        "tab" if mods.shift => b"\x1b[Z".to_vec(),
        "tab" => vec![b'\t'],
        "backspace" => {
            if mods.alt {
                b"\x1b\x7f".to_vec()
            } else if mods.control {
                vec![0x17] // ctrl-backspace commonly maps to ctrl-w
            } else {
                vec![0x7f]
            }
        }
        "escape" => vec![0x1b],
        "up" => cursor_seq('A'),
        "down" => cursor_seq('B'),
        "right" => cursor_seq('C'),
        "left" => cursor_seq('D'),
        "home" => cursor_seq('H'),
        "end" => cursor_seq('F'),
        "insert" => tilde_seq(2),
        "delete" => tilde_seq(3),
        "pageup" => tilde_seq(5),
        "pagedown" => tilde_seq(6),
        "f1" => b"\x1bOP".to_vec(),
        "f2" => b"\x1bOQ".to_vec(),
        "f3" => b"\x1bOR".to_vec(),
        "f4" => b"\x1bOS".to_vec(),
        "f5" => tilde_seq(15),
        "f6" => tilde_seq(17),
        "f7" => tilde_seq(18),
        "f8" => tilde_seq(19),
        "f9" => tilde_seq(20),
        "f10" => tilde_seq(21),
        "f11" => tilde_seq(23),
        "f12" => tilde_seq(24),
        "space" if mods.control => vec![0x00],
        key => {
            // Control characters: ctrl-a .. ctrl-z and friends.
            if mods.control {
                let c = key.chars().next()?;
                let byte = match c {
                    'a'..='z' => c as u8 - b'a' + 1,
                    '[' => 0x1b,
                    '\\' => 0x1c,
                    ']' => 0x1d,
                    '-' | '_' | '/' => 0x1f,
                    _ => return None,
                };
                if key.chars().count() == 1 {
                    vec![byte]
                } else {
                    return None;
                }
            } else {
                let meta_key =
                    (mods.alt && crate::platform::keys::ALT_COMPOSES && key.chars().count() == 1)
                        .then(|| {
                            if mods.shift {
                                key.to_uppercase()
                            } else {
                                key.to_string()
                            }
                        });
                let text = meta_key
                    .or_else(|| keystroke.key_char.clone())
                    .or_else(|| {
                        // Fall back to the raw key for simple printable keys when
                        // key_char is absent (e.g. alt-<letter> on some platforms).
                        (key.chars().count() == 1 && mods.alt).then(|| key.to_string())
                    })?;
                let mut bytes = Vec::new();
                if mods.alt {
                    bytes.push(0x1b);
                }
                bytes.extend_from_slice(text.as_bytes());
                bytes
            }
        }
    };
    Some(bytes)
}

// GNOME Terminal's palette, which is the GNOME 3.32 icon palette — the same
// colours a shell here prints into gnome-terminal, so output that was tuned
// against one does not change meaning in the other.
const DARK_PALETTE: [u32; 16] = [
    0x171421, // black — blend of Dark 4 and Black
    0xc01c28, // red — Red 4
    0x26a269, // green — Green 5
    0xa2734c, // yellow — blend of Brown 2 and Brown 3
    0x12488b, // blue — blend of Blue 5 and Dark 4
    0xa347ba, // magenta — Purple 3
    0x2aa1b3, // cyan — Blue 5 + Green 5, darkened
    0xd0cfcc, // white — blend of Light 3 and Light 4
    0x5e5c64, // bright black — Dark 2
    0xf66151, // bright red — Red 1
    0x33d17a, // bright green — Green 3
    0xe9ad0c, // bright yellow — blend of Yellow 4 and Yellow 5
    0x2a7bde, // bright blue — blend of Blue 3 and Blue 4
    0xc061cb, // bright magenta — Purple 2
    0x33c7de, // bright cyan — Blue 4 + Green 4, darkened
    0xffffff, // bright white — Light 1
];

// One Light-ish 16-color palette.
const LIGHT_PALETTE: [u32; 16] = [
    0x383a42, // black
    0xe45649, // red
    0x50a14f, // green
    0xc18401, // yellow
    0x4078f2, // blue
    0xa626a4, // magenta
    0x0184bc, // cyan
    0xa0a1a7, // white
    0x696c77, // bright black
    0xca1243, // bright red
    0x23974a, // bright green
    0xdf6c1c, // bright yellow
    0x275fe4, // bright blue
    0x823ff1, // bright magenta
    0x27618d, // bright cyan
    0x0f1013, // bright white
];

fn palette() -> &'static [u32; 16] {
    match crate::theme::mode() {
        crate::theme::ThemeMode::Dark => &DARK_PALETTE,
        crate::theme::ThemeMode::Light => &LIGHT_PALETTE,
    }
}

fn pick(dark: u32, light: u32) -> u32 {
    match crate::theme::mode() {
        crate::theme::ThemeMode::Dark => dark,
        crate::theme::ThemeMode::Light => light,
    }
}

pub fn default_fg_hex() -> u32 {
    pick(0x00ff00, 0x383a42)
}

pub fn default_bg_hex() -> u32 {
    pick(0x000000, 0xfafafa)
}

/// The colour behind the grid.
///
/// One source of truth on purpose: the element leaves a cell unpainted when
/// its background is already the default (there is no point drawing black on
/// black for every cell of an empty screen), so whatever fills the pane has
/// to be exactly this. While the fill came from the UI theme and this came
/// from the palette, the two could disagree — and did, which is why a black
/// background showed up as the theme's dark grey.
pub fn default_bg() -> gpui::Hsla {
    rgb_to_hsla(hex_to_rgb(default_bg_hex()))
}

pub fn hex_to_rgb(hex: u32) -> AnsiRgb {
    AnsiRgb {
        r: ((hex >> 16) & 0xff) as u8,
        g: ((hex >> 8) & 0xff) as u8,
        b: (hex & 0xff) as u8,
    }
}

/// Resolve an indexed color (0-255 plus alacritty's special indices) to RGB.
pub fn palette_rgb(index: usize) -> AnsiRgb {
    match index {
        0..=15 => hex_to_rgb(palette()[index]),
        16..=231 => {
            let i = index - 16;
            let to_channel = |v: usize| -> u8 {
                if v == 0 {
                    0
                } else {
                    (55 + v * 40) as u8
                }
            };
            AnsiRgb {
                r: to_channel(i / 36),
                g: to_channel((i / 6) % 6),
                b: to_channel(i % 6),
            }
        }
        232..=255 => {
            let v = (8 + (index - 232) * 10) as u8;
            AnsiRgb { r: v, g: v, b: v }
        }
        _ => hex_to_rgb(default_fg_hex()),
    }
}

pub fn named_color_rgb(color: NamedColor) -> AnsiRgb {
    use NamedColor::*;
    let palette = palette();
    match color {
        Foreground | Cursor => hex_to_rgb(default_fg_hex()),
        Background => hex_to_rgb(default_bg_hex()),
        Black => hex_to_rgb(palette[0]),
        Red => hex_to_rgb(palette[1]),
        Green => hex_to_rgb(palette[2]),
        Yellow => hex_to_rgb(palette[3]),
        Blue => hex_to_rgb(palette[4]),
        Magenta => hex_to_rgb(palette[5]),
        Cyan => hex_to_rgb(palette[6]),
        White => hex_to_rgb(palette[7]),
        BrightBlack => hex_to_rgb(palette[8]),
        BrightRed => hex_to_rgb(palette[9]),
        BrightGreen => hex_to_rgb(palette[10]),
        BrightYellow => hex_to_rgb(palette[11]),
        BrightBlue => hex_to_rgb(palette[12]),
        BrightMagenta => hex_to_rgb(palette[13]),
        BrightCyan => hex_to_rgb(palette[14]),
        BrightWhite | BrightForeground => hex_to_rgb(palette[15]),
        // The dark ones are two thirds of the normal colour above: the same
        // hue with the light turned down, which is what dim means and what
        // keeps them in step with the palette rather than with the one they
        // were hand-picked for. The light ones go the other way, towards the
        // page, so they stay as they were.
        DimBlack => hex_to_rgb(pick(0x0f0d16, 0x8b8f98)),
        DimRed => hex_to_rgb(pick(0x80131b, 0xdf9a92)),
        DimGreen => hex_to_rgb(pick(0x196c46, 0x9cc59b)),
        DimYellow => hex_to_rgb(pick(0x6c4d33, 0xd9bd7f)),
        DimBlue => hex_to_rgb(pick(0x0c305d, 0x9cb6ef)),
        DimMagenta => hex_to_rgb(pick(0x6d2f7c, 0xcf9ace)),
        DimCyan => hex_to_rgb(pick(0x1c6b77, 0x86b9d0)),
        DimWhite => hex_to_rgb(pick(0x8b8a88, 0xc9cbd0)),
        // The dim form of the default foreground. Ordinary `ESC[2m` text
        // does not arrive here — the element dims that by alpha instead
        // (`Flags::DIM`) — so this is what asking for the colour by name
        // resolves to, and sharing the magenta arm made that purple.
        DimForeground => hex_to_rgb(pick(0x00aa00, 0x7e8086)),
    }
}

/// Resolve any alacritty color to RGB, honoring colors set at runtime via OSC.
pub fn resolve_color(
    color: AnsiColor,
    runtime_colors: &alacritty_terminal::term::color::Colors,
) -> AnsiRgb {
    match color {
        AnsiColor::Spec(rgb) => rgb,
        AnsiColor::Indexed(index) => {
            runtime_colors[index as usize].unwrap_or_else(|| palette_rgb(index as usize))
        }
        AnsiColor::Named(named) => {
            runtime_colors[named as usize].unwrap_or_else(|| named_color_rgb(named))
        }
    }
}

pub fn rgb_to_hsla(rgb: AnsiRgb) -> gpui::Hsla {
    gpui::Rgba {
        r: rgb.r as f32 / 255.,
        g: rgb.g as f32 / 255.,
        b: rgb.b as f32 / 255.,
        a: 1.,
    }
    .into()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn small_scroll_deltas_add_up_to_lines() {
        let mut rest = 0.;
        // A trackpad's stream of a fifth of a line each: no event alone
        // reaches half a line, but together they scroll.
        let lines: i32 = (0..10)
            .map(|_| take_whole_lines(&mut rest, 0.2, TouchPhase::Moved))
            .sum();
        assert_eq!(lines, 2);
        assert_eq!(take_whole_lines(&mut rest, -0.7, TouchPhase::Moved), 0);
        assert_eq!(take_whole_lines(&mut rest, -0.7, TouchPhase::Moved), -1);
        // A new gesture drops what the last one left over.
        assert_eq!(take_whole_lines(&mut rest, 0.9, TouchPhase::Started), 0);
        assert!((rest - 0.9).abs() < 1e-6);
    }

    type Reader = std::thread::JoinHandle<(
        EventLoop<tty::Pty, EventProxy>,
        alacritty_terminal::event_loop::State,
    )>;

    thread_local! {
        static READERS: RefCell<Option<Vec<(EventLoopSender, Reader)>>> = const { RefCell::new(None) };
    }

    /// Held by any test that runs a real process in a terminal; spawning one
    /// without it panics. Its PTY reader is a thread of its own, which gpui's
    /// test scheduler takes for nondeterminism — and, once the test is over,
    /// aborts the whole test binary for. So this allows parking for the
    /// test, and when dropped, at the end of the test body, stops every
    /// reader spawned meanwhile and waits for it: asking the terminal to
    /// shut down only asks.
    pub(crate) struct RealPtys(());

    impl RealPtys {
        pub(crate) fn allow(executor: &gpui::BackgroundExecutor) -> Self {
            executor.allow_parking();
            READERS.with_borrow_mut(|readers| {
                assert!(readers.is_none(), "RealPtys is already held on this thread");
                *readers = Some(Vec::new());
            });
            Self(())
        }

        /// Before spawning, so a test that fails this leaves no reader behind.
        pub(super) fn assert_held() {
            assert!(
                READERS.with_borrow(Option::is_some),
                "a test started a real process in a terminal without holding \
                 RealPtys, so nothing would stop its reader before the test ends"
            );
        }

        pub(super) fn adopt(sender: EventLoopSender, reader: Reader) {
            READERS.with_borrow_mut(|readers| {
                readers
                    .as_mut()
                    .expect("checked before spawning")
                    .push((sender, reader));
            });
        }
    }

    impl Drop for RealPtys {
        fn drop(&mut self) {
            let readers = READERS.with_borrow_mut(Option::take).unwrap_or_default();
            for (sender, _) in &readers {
                // Fails for a reader that has already stopped, which is fine.
                let _ = sender.send(Msg::Shutdown);
            }
            for (_, reader) in readers {
                // Returns the event loop, whose PTY hangs the process up and
                // reaps it when dropped here.
                let _ = reader.join();
            }
        }
    }

    /// The tab-restore bug: a restored shell replays a prompt printed in one
    /// directory while standing in another. Fixing it needs the shell's own
    /// working directory, followed live — the one the spawn started in is the
    /// one thing that is already known and never the answer.
    #[gpui::test]
    fn cwd_follows_the_shell(cx: &mut gpui::TestAppContext) {
        let _ptys = RealPtys::allow(&cx.executor());
        let root = std::env::temp_dir().join(format!("harmonium-cwd-{}", std::process::id()));
        let start = root.join("start");
        let moved = root.join("moved");
        std::fs::create_dir_all(&start).expect("temp dirs");
        std::fs::create_dir_all(&moved).expect("temp dirs");
        // As the kernel names it: macOS's temporary directory is a symlink.
        let moved = moved.canonicalize().expect("temp dirs");

        // `exec`, as the shell tabs themselves do, so this also pins down that
        // the pid survives one shell replacing another.
        let script = format!("cd {} && exec sleep 30", moved.display());
        let terminal = cx
            .update(|cx| {
                Terminal::create(
                    "cwd-test".into(),
                    "/bin/sh".into(),
                    vec!["-c".into(), script],
                    Vec::new(),
                    start.clone(),
                    false,
                    cx,
                )
            })
            .expect("spawning a shell");

        // A real process on a real clock, so this waits on the wall rather
        // than on the test executor.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let seen = loop {
            let seen = cx.update(|cx| terminal.read(cx).cwd());
            if seen.as_deref() == Some(moved.as_path()) || std::time::Instant::now() > deadline {
                break seen;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert_eq!(
            seen.as_deref(),
            Some(moved.as_path()),
            "cwd reported {seen:?}, not where the shell went"
        );

        // A directory pulled out from under the shell reads as gone — from
        // the `(deleted)` the kernel puts on the link, not from a `stat`,
        // which on a network share would be a round trip for every terminal
        // on every save.
        std::fs::remove_dir_all(&moved).expect("removing the shell's cwd");
        assert_eq!(
            cx.update(|cx| terminal.read(cx).cwd()),
            None,
            "a deleted working directory is not somewhere to restart"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A name can be assigned more than once on the way to a spawn — each
    /// link of a preset chain having its say, a preset overriding a task
    /// variable — and the pairs arrive here in the order they were decided.
    /// The last one is what the process gets, which is what lets a child
    /// overwrite what its parent already overwrote.
    ///
    /// Asserted against a real process rather than the map: everything
    /// upstream is written assuming this, including how a `$VAR` reading one
    /// of these resolves, so it is worth knowing from the outside.
    #[gpui::test]
    fn the_last_assignment_of_a_name_is_the_one_that_reaches_the_process(
        cx: &mut gpui::TestAppContext,
    ) {
        let _ptys = RealPtys::allow(&cx.executor());
        let terminal = cx
            .update(|cx| {
                Terminal::create(
                    "env-test".to_string(),
                    "/bin/sh".to_string(),
                    vec![
                        "-c".to_string(),
                        "printf 'MODE=[%s]\n' \"$MODE\"; sleep 30".to_string(),
                    ],
                    vec![
                        ("MODE".to_string(), "grandparent".to_string()),
                        ("MODE".to_string(), "parent".to_string()),
                        ("MODE".to_string(), "child".to_string()),
                    ],
                    std::env::temp_dir(),
                    false,
                    cx,
                )
            })
            .expect("spawning a shell");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let screen = loop {
            let screen = cx.update(|cx| terminal.read(cx).capture_history().join("\n"));
            if screen.contains("MODE=[") || std::time::Instant::now() > deadline {
                break screen;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };

        assert!(
            screen.contains("MODE=[child]"),
            "the process was given an earlier assignment than the last: {screen:?}"
        );
    }

    /// Shift with Page Up and Down pages through the scrollback, a screen
    /// at a time, and no further than its ends.
    #[gpui::test]
    fn shift_page_keys_page_the_scrollback(cx: &mut gpui::TestAppContext) {
        let _ptys = RealPtys::allow(&cx.executor());
        let terminal = cx
            .update(|cx| {
                Terminal::create(
                    "page-test".to_string(),
                    "/bin/sh".to_string(),
                    vec![
                        "-c".to_string(),
                        "i=0; while [ $i -lt 300 ]; do i=$((i+1)); echo line $i; done; sleep 30"
                            .to_string(),
                    ],
                    Vec::new(),
                    std::env::temp_dir(),
                    false,
                    cx,
                )
            })
            .expect("spawning a shell");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let history = cx.update(|cx| terminal.read(cx).capture_history().join("\n"));
            if history.contains("line 300") || std::time::Instant::now() > deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let at = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| terminal.read(cx).term.lock().grid().display_offset())
        };
        let screen = cx.update(|cx| terminal.read(cx).term.lock().screen_lines());
        assert_eq!(at(cx), 0, "not at the bottom to start with");
        let press = |key: &'static str, cx: &mut gpui::TestAppContext| {
            let key = Keystroke::parse(key).expect("a key");
            cx.update(|cx| terminal.update(cx, |terminal, cx| terminal.try_keystroke(&key, cx)))
        };

        assert!(press("shift-pageup", cx));
        assert_eq!(at(cx), screen, "a screen back");
        for _ in 0..100 {
            press("shift-pageup", cx);
        }
        let top = at(cx);
        assert!(top >= 300 - screen, "back to the first line: {top}");
        assert!(press("shift-pagedown", cx));
        assert_eq!(at(cx), top - screen, "a screen forward");
        for _ in 0..100 {
            press("shift-pagedown", cx);
        }
        assert_eq!(at(cx), 0, "at the bottom again");
    }

    /// A terminal whose output the test scripts itself: `cat` hands back
    /// whatever is written to it, so escape sequences reach the parser the
    /// same way a full-screen program's would. The kernel's echo is switched
    /// off first, or every byte would be printed twice, and its output is
    /// line-buffered, so a write that does not end in a newline would never
    /// arrive.
    fn scripted(cx: &mut gpui::TestAppContext, id: &str) -> Entity<Terminal> {
        cx.update(|cx| {
            Terminal::create(
                id.to_string(),
                "/bin/sh".to_string(),
                vec!["-c".to_string(), "stty -echo; exec cat".to_string()],
                Vec::new(),
                std::env::temp_dir(),
                false,
                cx,
            )
        })
        .expect("spawning the scripted program")
    }

    /// Write to the PTY and wait for the parser to have drawn it, then for the
    /// screen to go quiet: the round trip is asynchronous, so without this the
    /// next read still sees the old screen, or a screen that is on its way to
    /// being neither.
    fn feed_until(
        terminal: &Entity<Terminal>,
        cx: &mut gpui::TestAppContext,
        text: &str,
        needle: &str,
    ) {
        cx.update(|cx| terminal.read(cx).write(text.as_bytes().to_vec()));
        wait_for_on_screen(terminal, cx, needle);
    }

    /// Wait for `needle` to be drawn, for anything that put it there was not
    /// written by this helper.
    fn wait_for_on_screen(
        terminal: &Entity<Terminal>,
        cx: &mut gpui::TestAppContext,
        needle: &str,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let drawn = cx.update(|cx| terminal.read(cx).screen_text());
            if drawn.contains(needle) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{needle} never appeared on screen:\n{drawn}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        wait_until_quiet(terminal, cx);
    }

    /// Wait for three identical reads of the screen in a row, so an assertion
    /// about how far the scrollback has grown measures a finished batch of
    /// output rather than one still arriving.
    fn wait_until_quiet(terminal: &Entity<Terminal>, cx: &mut gpui::TestAppContext) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut previous = String::new();
        let mut steady = 0;
        while steady < 3 {
            let screen = cx.update(|cx| terminal.read(cx).screen_text());
            steady = if screen == previous { steady + 1 } else { 0 };
            previous = screen;
            assert!(
                std::time::Instant::now() < deadline,
                "the screen kept changing:\n{previous}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Absolute grid line of the row whose text contains `needle` — the
    /// coordinate a pointer position is turned into before the element calls
    /// [`Terminal::begin_selection`].
    fn line_of(terminal: &Entity<Terminal>, cx: &mut gpui::TestAppContext, needle: &str) -> Line {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let found = cx.update(|cx| {
                let t = terminal.read(cx);
                let term = t.term.lock();
                let grid = term.grid();
                let history = term.history_size() as i32;
                (0..grid.total_lines()).find_map(|i| {
                    let line = Line(i as i32 - history);
                    let text: String = grid[line]
                        .into_iter()
                        .map(|cell| if cell.c == '\0' { ' ' } else { cell.c })
                        .collect();
                    text.contains(needle).then_some(line)
                })
            });
            if let Some(line) = found {
                return line;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{needle} never appeared in the grid"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Drag a selection across the line holding `needle`, as a shift-drag
    /// over it does.
    fn select_line(terminal: &Entity<Terminal>, cx: &mut gpui::TestAppContext, needle: &str) {
        let line = line_of(terminal, cx, needle);
        let last = Column(needle.chars().count().saturating_sub(1));
        cx.update(|cx| {
            terminal.update(cx, |t, cx| {
                t.begin_selection(
                    SelectionType::Simple,
                    GridPoint::new(line, Column(0)),
                    Side::Left,
                    cx,
                )
            })
        });
        cx.update(|cx| {
            terminal.update(cx, |t, cx| {
                t.drag_selection(GridPoint::new(line, last), Side::Right, cx)
            })
        });
        cx.update(|cx| terminal.update(cx, |t, _| t.end_selection()));
    }

    fn copy(terminal: &Entity<Terminal>, cx: &mut gpui::TestAppContext) -> Option<String> {
        cx.update(|cx| terminal.update(cx, |t, _| t.selection_text()))
    }

    /// The lines the selection is remembered on, to see a screen switch move
    /// them or leave them alone.
    fn selected_lines(
        terminal: &Entity<Terminal>,
        cx: &mut gpui::TestAppContext,
    ) -> Option<(i32, i32)> {
        cx.update(|cx| {
            terminal
                .read(cx)
                .selection
                .map(|state| (state.start.line.0, state.end.line.0))
        })
    }

    /// Fill the scrollback with numbered lines, ending with `count` of them.
    fn print_shell_lines(terminal: &Entity<Terminal>, cx: &mut gpui::TestAppContext, count: usize) {
        let mut script = String::new();
        for i in 1..=count {
            script.push_str(&format!("shell line {i}\n"));
        }
        feed_until(terminal, cx, &script, &format!("shell line {count}"));
    }

    /// The reported bug: select something the shell printed, run a
    /// full-screen program (`vim`, `less`, the agent TUI — all of them draw on
    /// the alternate screen), and the copy stops working.
    ///
    /// `history_size()`, which the selection is realigned by, is a property of
    /// the grid the program is showing, and the alternate grid is built with
    /// no scrollback at all. So switching screens read as the whole history
    /// scrolling away at once, and the selection was shifted by it — off the
    /// text it was made on, and painted over the program's own rows instead.
    #[gpui::test]
    fn a_shell_selection_survives_a_full_screen_program(cx: &mut gpui::TestAppContext) {
        let _ptys = RealPtys::allow(&cx.executor());
        let terminal = scripted(cx, "alt-screen-selection");
        print_shell_lines(&terminal, cx, 60);

        select_line(&terminal, cx, "shell line 60");
        let before = selected_lines(&terminal, cx);
        assert_eq!(
            copy(&terminal, cx).as_deref(),
            Some("shell line 60"),
            "a plain selection in the shell does not copy"
        );

        // The program takes over the screen. Nothing of ours is on it, so
        // nothing is drawn on it and nothing is copied from it — and the
        // selection is not moved, which is the regression: an earlier version
        // shifted it by the shell's whole scrollback here.
        feed_until(
            &terminal,
            cx,
            "\x1b[?1049h\x1b[H\x1b[2Jvim on screen\n",
            "vim on screen",
        );
        assert_eq!(
            copy(&terminal, cx),
            None,
            "copying a selection that is not on screen returned the program's text"
        );
        assert_eq!(
            selected_lines(&terminal, cx),
            before,
            "switching to the alternate screen moved the shell's selection"
        );

        // The program leaves: the shell's screen, and the selection on it,
        // come back exactly where they were.
        feed_until(&terminal, cx, "\x1b[?1049l\n", "shell line 60");
        assert_eq!(
            copy(&terminal, cx).as_deref(),
            Some("shell line 60"),
            "copying after the program exited gave the wrong text"
        );
    }

    /// The other half of the same mix-up: a selection made on the program's
    /// screen. It copies while the program is up, and goes away with it,
    /// rather than reappearing far up the shell's scrollback.
    #[gpui::test]
    fn a_selection_on_the_alternate_screen_leaves_with_it(cx: &mut gpui::TestAppContext) {
        let _ptys = RealPtys::allow(&cx.executor());
        let terminal = scripted(cx, "alt-screen-only");
        print_shell_lines(&terminal, cx, 60);
        feed_until(
            &terminal,
            cx,
            "\x1b[?1049h\x1b[H\x1b[2Jvim on screen\n",
            "vim on screen",
        );

        select_line(&terminal, cx, "vim on screen");
        assert_eq!(
            copy(&terminal, cx).as_deref(),
            Some("vim on screen"),
            "a selection on the alternate screen does not copy"
        );

        feed_until(&terminal, cx, "\x1b[?1049l\n", "shell line 60");
        // The copy is what re-reads the grid, so it is what notices the
        // program's screen is gone; check the text first, then what is left.
        assert_eq!(
            copy(&terminal, cx),
            None,
            "a selection of the program's screen was left behind on the shell's"
        );
        assert_eq!(
            selected_lines(&terminal, cx),
            None,
            "nothing was selected, but a copy was still possible"
        );
    }

    /// How far the scrollback reaches above the screen right now — what the
    /// selection is realigned against.
    fn history_size(terminal: &Entity<Terminal>, cx: &mut gpui::TestAppContext) -> usize {
        cx.update(|cx| terminal.read(cx).term.lock().history_size())
    }

    /// What the screen check must not break: while the program stays on the
    /// shell's screen, output that scrolls the selected line up into the
    /// scrollback keeps the selection on its text.
    #[gpui::test]
    fn a_selection_follows_its_text_into_the_scrollback(cx: &mut gpui::TestAppContext) {
        let _ptys = RealPtys::allow(&cx.executor());
        let terminal = scripted(cx, "scrolling-selection");
        print_shell_lines(&terminal, cx, 60);

        select_line(&terminal, cx, "shell line 60");
        assert_eq!(
            copy(&terminal, cx).as_deref(),
            Some("shell line 60"),
            "the selection did not start on the line it was dragged across"
        );
        let selected = selected_lines(&terminal, cx).expect("a selection");
        let before = history_size(&terminal, cx);

        // More output: the selected text moves up into the scrollback by
        // exactly as far as the scrollback grows, and the selection has to
        // move with it. Measured rather than assumed, because what one line of
        // output costs the grid depends on the PTY's own settings.
        let mut script = String::new();
        for i in 1..=10 {
            script.push_str(&format!("later line {i}\n"));
        }
        feed_until(&terminal, cx, &script, "later line 10");
        let scrolled = history_size(&terminal, cx) - before;
        assert!(
            scrolled > 0,
            "the output did not scroll anything into the scrollback"
        );
        assert_eq!(
            copy(&terminal, cx).as_deref(),
            Some("shell line 60"),
            "the selection lost its text as output scrolled"
        );
        // The copy is what realigns it, so the lines only moved just now.
        assert_eq!(
            selected_lines(&terminal, cx),
            Some((selected.0 - scrolled as i32, selected.1 - scrolled as i32)),
            "the selection did not follow its text into the scrollback"
        );
    }

    /// The keystroke handling's own entry point: what `TerminalView` calls for
    /// every key the terminal has the keyboard for.
    fn press(
        terminal: &Entity<Terminal>,
        cx: &mut gpui::TestAppContext,
        key: &'static str,
    ) -> bool {
        let key = Keystroke::parse(key).expect("a keystroke");
        cx.update(|cx| terminal.update(cx, |t, cx| t.try_keystroke(&key, cx)))
    }

    fn clipboard(cx: &mut gpui::TestAppContext) -> Option<String> {
        cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
    }

    /// A shell that runs the commands a test feeds it and reports every Ctrl-C
    /// it is actually sent. The line discipline turns a written 0x03 into a
    /// SIGINT, so a marker on screen is the only honest way to tell a keystroke
    /// the terminal kept for a copy from one it handed to the program — the
    /// byte itself comes back as nothing, and the program carries on.
    fn interrupt_reporter(cx: &mut gpui::TestAppContext, id: &str) -> Entity<Terminal> {
        cx.update(|cx| {
            Terminal::create(
                id.to_string(),
                "/bin/sh".to_string(),
                vec![
                    "-c".to_string(),
                    "stty -echo; i=0; trap 'i=$((i+1)); echo INTERRUPTED-$i' INT; \
                     while read -r line; do eval \"$line\"; done"
                        .to_string(),
                ],
                Vec::new(),
                std::env::temp_dir(),
                false,
                cx,
            )
        })
        .expect("spawning the reporter shell")
    }

    /// Run a shell command in the tab and wait for the output it is expected to
    /// produce.
    fn run(
        terminal: &Entity<Terminal>,
        cx: &mut gpui::TestAppContext,
        command: &str,
        needle: &str,
    ) {
        feed_until(terminal, cx, &format!("{command}\n"), needle);
    }

    /// The Ctrl-Cs the program has taken so far, counted by their own markers
    /// rather than by lines that may scroll away.
    fn interrupts(terminal: &Entity<Terminal>, cx: &mut gpui::TestAppContext) -> usize {
        cx.update(|cx| {
            let screen = terminal.read(cx).screen_text();
            (1..=9)
                .filter(|n| screen.contains(&format!("INTERRUPTED-{n}")))
                .count()
        })
    }

    fn wait_for_interrupts(
        terminal: &Entity<Terminal>,
        cx: &mut gpui::TestAppContext,
        want: usize,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while interrupts(terminal, cx) < want {
            assert!(
                std::time::Instant::now() < deadline,
                "the program never took Ctrl-C number {want}; it has taken {}",
                interrupts(terminal, cx)
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Ctrl-C names the program's interrupt and the user's copy at once, and a
    /// terminal settles it by what is marked, as Windows Terminal does. Always handing it to the program instead is what
    /// made a copy silently fail: the clipboard kept holding whatever was
    /// already in it, so the paste in another tab came back with text from some
    /// earlier copy and nothing said so — and the mark went with the keystroke,
    /// so the copy could not even be retried.
    #[gpui::test]
    fn a_marked_ctrl_c_copies_and_the_next_one_interrupts(cx: &mut gpui::TestAppContext) {
        let _ptys = RealPtys::allow(&cx.executor());
        let terminal = interrupt_reporter(cx, "ctrl-c-copy");
        run(
            &terminal,
            cx,
            "seq 1 30 | while read i; do echo \"shell line $i\"; done",
            "shell line 30",
        );

        // Nothing marked: the program gets its interrupt, and the clipboard is
        // left as it was.
        assert!(press(&terminal, cx, "ctrl-c"), "ctrl-c was swallowed");
        wait_for_interrupts(&terminal, cx, 1);
        assert_eq!(clipboard(cx), None, "ctrl-c copied with nothing marked");

        select_line(&terminal, cx, "shell line 20");
        assert!(
            press(&terminal, cx, "ctrl-c"),
            "ctrl-c with a mark was not taken as a copy"
        );
        assert_eq!(
            clipboard(cx).as_deref(),
            Some("shell line 20"),
            "a marked ctrl-c did not reach the clipboard"
        );
        // The copy drops the mark, so the next ctrl-c is the interrupt — and
        // this one never reached the program, which is the whole point: it is
        // still running to say so.
        assert_eq!(selected_lines(&terminal, cx), None);
        wait_until_quiet(&terminal, cx);
        assert_eq!(
            interrupts(&terminal, cx),
            1,
            "the copy interrupted the program it was meant to leave alone"
        );

        assert!(
            press(&terminal, cx, "ctrl-c"),
            "ctrl-c with nothing marked was swallowed"
        );
        wait_for_interrupts(&terminal, cx, 2);
        assert_eq!(
            clipboard(cx).as_deref(),
            Some("shell line 20"),
            "the interrupt copied something as well"
        );
    }

    /// A mark the user cannot see is not something Ctrl-C may take for a copy:
    /// with a full-screen program over the shell's screen, those lines are
    /// other text, so the key stays the program's interrupt.
    #[gpui::test]
    fn ctrl_c_interrupts_while_a_program_covers_the_mark(cx: &mut gpui::TestAppContext) {
        let _ptys = RealPtys::allow(&cx.executor());
        let terminal = interrupt_reporter(cx, "ctrl-c-covered");
        run(
            &terminal,
            cx,
            "seq 1 60 | while read i; do echo \"shell line $i\"; done",
            "shell line 60",
        );
        select_line(&terminal, cx, "shell line 60");
        run(
            &terminal,
            cx,
            "printf '\\033[?1049h\\033[H\\033[2Jvim on screen\\n'",
            "vim on screen",
        );

        assert!(
            press(&terminal, cx, "ctrl-c"),
            "ctrl-c was swallowed by a mark that is covered"
        );
        assert_eq!(
            clipboard(cx),
            None,
            "ctrl-c copied a mark that is not on the screen being shown"
        );
        wait_for_interrupts(&terminal, cx, 1);
    }

    /// Nor is a mark output has carried up out of view: Ctrl-C pressed to stop
    /// a stream of output is an interrupt, whatever was marked further up.
    #[gpui::test]
    fn ctrl_c_interrupts_once_the_mark_scrolls_out_of_view(cx: &mut gpui::TestAppContext) {
        let _ptys = RealPtys::allow(&cx.executor());
        let terminal = interrupt_reporter(cx, "ctrl-c-scrolled");
        run(
            &terminal,
            cx,
            "seq 1 5 | while read i; do echo \"shell line $i\"; done",
            "shell line 5",
        );
        select_line(&terminal, cx, "shell line 5");
        run(
            &terminal,
            cx,
            "seq 1 80 | while read i; do echo \"more line $i\"; done",
            "more line 80",
        );
        assert!(
            selected_lines(&terminal, cx).is_some(),
            "the mark did not follow its line"
        );

        assert!(
            press(&terminal, cx, "ctrl-c"),
            "ctrl-c was swallowed by a mark out of view"
        );
        assert_eq!(clipboard(cx), None, "ctrl-c copied a mark out of view");
        wait_for_interrupts(&terminal, cx, 1);
    }

    /// The mark a user actually makes inside a program that has taken the mouse
    /// — `set mouse=a` in vim, which is its default here — belongs to the
    /// program, and a vim with no route to the system clipboard cannot put it
    /// there either (`-xterm_clipboard`, no `Ms` to send OSC 52 with). So the
    /// drag is forwarded and the terminal reads the cells it crossed: the mark
    /// copies, which is what makes it look like it "just works" elsewhere.
    #[gpui::test]
    fn a_drag_the_program_takes_is_still_copyable(cx: &mut gpui::TestAppContext) {
        let _ptys = RealPtys::allow(&cx.executor());
        let terminal = scripted(cx, "program-drag");
        print_shell_lines(&terminal, cx, 60);
        // The program's own screen, with the mouse it asks for: click, drag and
        // SGR coordinates, as `set mouse=a` sets up.
        feed_until(
            &terminal,
            cx,
            "\x1b[?1049h\x1b[?1000;1002;1006h\x1b[H\x1b[2Jvim says hello\n",
            "vim says hello",
        );

        // The report trio the element sends when the program owns the mouse.
        let drag =
            |button: u8, pressed: bool, motion: bool, row: usize, column: usize| MouseReport {
                button,
                pressed,
                motion,
                row,
                column,
                ctrl: false,
                alt: false,
            };
        cx.update(|cx| {
            terminal.update(cx, |t, _| {
                t.report_mouse(drag(0, true, false, 0, 0));
                t.report_mouse(drag(0, true, true, 0, 5));
                t.report_mouse(drag(0, true, true, 0, 13));
                t.report_mouse(drag(0, false, false, 0, 13));
            })
        });
        assert_eq!(
            copy(&terminal, cx).as_deref(),
            Some("vim says hello"),
            "a drag handed to the program left nothing to copy"
        );
        // And nothing was drawn as if the terminal had made the selection: the
        // program highlights those cells its own way.
        cx.update(|cx| terminal.update(cx, |t, _| t.sync_selection()));
        assert!(
            !cx.update(|cx| terminal.read(cx).term.lock().selection.is_some()),
            "the mirrored drag was also drawn as a terminal selection"
        );

        // A click is movement to the program, not a mark: it clears what the
        // last drag left, so a copy afterwards gives nothing rather than
        // yesterday's region.
        cx.update(|cx| {
            terminal.update(cx, |t, _| {
                t.report_mouse(drag(0, true, false, 1, 2));
                t.report_mouse(drag(0, false, false, 1, 2));
            })
        });
        assert_eq!(
            copy(&terminal, cx),
            None,
            "a click copied the region an earlier drag had marked"
        );

        // A drag leftwards marks the same cells, both ends included.
        cx.update(|cx| {
            terminal.update(cx, |t, _| {
                t.report_mouse(drag(0, true, false, 0, 13));
                t.report_mouse(drag(0, true, true, 0, 0));
                t.report_mouse(drag(0, false, false, 0, 0));
            })
        });
        assert_eq!(
            copy(&terminal, cx).as_deref(),
            Some("vim says hello"),
            "a backwards drag lost its end cells"
        );

        // A program that takes presses and releases but no motion still
        // marks from the press to the release.
        cx.update(|cx| {
            terminal.update(cx, |t, _| {
                t.report_mouse(drag(0, true, false, 0, 4));
                t.report_mouse(drag(0, false, false, 0, 7));
            })
        });
        assert_eq!(copy(&terminal, cx).as_deref(), Some("says"));

        // Other buttons extend, paste or open menus in the program: their
        // drags are no mark of the user's, and leave the last one standing.
        cx.update(|cx| {
            terminal.update(cx, |t, _| {
                t.report_mouse(drag(2, true, false, 0, 0));
                t.report_mouse(drag(2, true, true, 0, 2));
                t.report_mouse(drag(2, false, false, 0, 2));
            })
        });
        assert_eq!(copy(&terminal, cx).as_deref(), Some("says"));

        // Typing drops it too: it cannot survive behind a redraw.
        cx.update(|cx| {
            terminal.update(cx, |t, _| {
                t.report_mouse(drag(0, true, false, 0, 0));
                t.report_mouse(drag(0, true, true, 0, 13));
                t.report_mouse(drag(0, false, false, 0, 13));
            })
        });
        assert_eq!(copy(&terminal, cx).as_deref(), Some("vim says hello"));
        // A key the terminal encodes from its name alone: a parsed Keystroke
        // carries no `key_char`, which only the real platform fills in.
        assert!(
            press(&terminal, cx, "enter"),
            "the key did not reach the program"
        );
        assert_eq!(
            copy(&terminal, cx),
            None,
            "the mirrored mark survived a keystroke"
        );
    }

    #[test]
    fn search_queries_are_literal() {
        // A search box is not a regex console: metacharacters match themselves.
        assert_eq!(escape_regex("a.b"), r"a\.b");
        assert_eq!(
            escape_regex("cargo build --release"),
            r"cargo build \-\-release"
        );
        assert_eq!(escape_regex("fn main()"), r"fn main\(\)");
        assert_eq!(escape_regex(r"C:\tmp"), r"C:\\tmp");
        assert_eq!(escape_regex("plain"), "plain");
    }

    /// A bare CR is what plain enter sends, so a TUI reading a multi-line
    /// prompt — Claude Code's among them — submits on shift-enter instead of
    /// wrapping. The modified chords have to arrive as something else.
    #[test]
    fn modified_enter_asks_for_a_newline() {
        let bytes = |keys: &'static str| {
            keystroke_to_bytes(&Keystroke::parse(keys).unwrap(), TermMode::default())
        };
        assert_eq!(bytes("enter"), Some(b"\r".to_vec()));
        assert_eq!(bytes("shift-enter"), Some(b"\x1b\r".to_vec()));
        assert_eq!(bytes("alt-enter"), Some(b"\x1b\r".to_vec()));
        // ctrl-enter keeps sending a plain CR: shells and TUIs read it as enter.
        assert_eq!(bytes("ctrl-enter"), Some(b"\r".to_vec()));
    }

    #[test]
    fn escaped_queries_build_a_usable_regex() {
        // Both case modes, on input that would otherwise be a broken pattern.
        for prefix in ["(?i)", "(?-i)"] {
            let pattern = format!("{prefix}{}", escape_regex("error[E0027]: *"));
            assert!(
                RegexSearch::new(&pattern).is_ok(),
                "pattern `{pattern}` should compile"
            );
        }
    }
}
