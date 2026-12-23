//! The tab a text file is shown and edited in. Markdown is rendered the way
//! messages are, scrolled, and selectable, a selection copied as its
//! source, with the blocks [`crate::fold`] knows folded to a bar the user
//! opens; the user can edit it beside a live preview. Any other text is
//! edited at once, highlighted as its language. Either is saved through the
//! agent's sandbox (see the module docs of [`super`]).

use base64::Engine as _;
use gpui::prelude::FluentBuilder as _;
use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    actions, canvas, div, AnyElement, App, AppContext as _, Context, Entity, FocusHandle,
    Focusable, InteractiveElement as _, IntoElement, KeyBinding, KeyDownEvent, ListOffset,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window,
};
use gpui_component::input::{Editor, EditorState, InputEvent, InputState};
use gpui_component::text::{MarkdownExtensions, RangeHighlight, TextView, TextViewState};

use super::{text_file, Files, TextFile, MAX_TEXT_BYTES};
use crate::extension::{SaveDone, Searchable, Unsaved};
use crate::fold::Folds;
use crate::mcp::protocol::{FileArg, FileOp, FileOutcome};
use crate::{paging, theme, thread, ui};

actions!(text_file, [Save, Find]);

/// The view's key context, where [`Save`] is bound.
const CONTEXT: &str = "TextFileView";

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(crate::platform::keys::SAVE, Save, Some(CONTEXT)),
        // The editor, inside, searches itself on the same key.
        KeyBinding::new(crate::platform::keys::FIND, Find, Some(CONTEXT)),
    ]);
}

/// Tells an agent's hook whether its edit may go ahead, and if not why,
/// for the model.
pub(super) type EditAnswer = Box<dyn FnOnce(bool, Option<String>, &mut App)>;

/// At most this many matches are found: past it, a search is only slow.
const MOST_FOUND: usize = 10_000;

pub struct TextFileView {
    path: String,
    /// The file as last read or written, base64: what a save expects to
    /// find there. `None`: there was no file.
    base: Option<String>,
    /// The file began with a byte order mark, which a save puts back.
    bom: bool,
    /// The text `base` holds.
    saved: SharedString,
    /// What is shown: `saved`, or the editor's text once it differs.
    text: SharedString,
    /// The parse, kept with the tab: a view that parses as it draws parses
    /// again whenever the tab comes back into view.
    state: Entity<TextViewState>,
    /// Which blocks of the shown text fold, and which of them the user has
    /// opened or closed. Read while the text is parsed, so it is told of a new
    /// text before that parse is asked for. Kept with the tab: a fold stays as
    /// it was left across a hidden tab and a reload of unchanged text.
    folds: Folds,
    /// Made the first time the user edits.
    editor: Option<Entity<EditorState>>,
    editing: bool,
    /// Markdown, shown rendered: edited beside a preview, on request.
    markdown: bool,
    status: Status,
    files: Files,
    /// Held while the tab is shown, for Page Up and Page Down.
    focus: FocusHandle,
    _edits: Option<Subscription>,
    /// The search over this tab, while its bar is open.
    find: Option<FindBar>,
    /// Where the preview was scrolled to before its text last changed, and
    /// how many blocks it had: the preview starts over at the top whenever
    /// the number changes, and is put back here before it is drawn.
    keep_scroll: Rc<Cell<Option<(ListOffset, usize)>>>,
    /// An agent waiting to edit the file while the user has edits of it:
    /// its name, and the answers its hooks wait for.
    asking: Option<(String, Vec<EditAnswer>)>,
    /// Answers whoever waits, as the tab closes.
    _release: Subscription,
}

/// Which pane a search is aimed at, while Edit shows both. They are different
/// texts — the buffer has the markup the preview draws as shape, and the
/// preview has what a table or a heading became — so what matches, and where,
/// differ. One search is in one of them, and says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane {
    /// The text as it is written, in the editor.
    Source,
    /// The text as the preview renders it.
    Preview,
}

struct FindBar {
    input: Entity<InputState>,
    /// The pane this search is in.
    pane: Pane,
    /// Where the query is in that pane's text, in order.
    found: Vec<Range<usize>>,
    /// The match the tab is on, into `found`.
    current: usize,
    _input: Subscription,
}

/// What the header says beside the path.
#[derive(Clone, Debug, PartialEq)]
enum Status {
    Idle,
    /// Waiting on the agent's sandbox: "Saving…", "Reading…".
    Busy(&'static str),
    Saved,
    Failed(String),
    /// A save found the file changed since it was read, or the file came
    /// back changed while the user had edits: theirs or the user's.
    Conflict(Theirs),
}

/// The file as it is, when it is not what the user started from.
#[derive(Clone, Debug, PartialEq)]
enum Theirs {
    Gone,
    Text(TextFile),
    /// Not text that is shown: only the user's text can be kept.
    Unreadable {
        raw: String,
        why: String,
    },
}

impl Theirs {
    fn of(file: Option<FileArg>) -> Self {
        match file {
            None => Self::Gone,
            Some(file) => match text_file(&file) {
                Ok(text) => Self::Text(text),
                Err(why) => Self::Unreadable {
                    raw: file.content,
                    why,
                },
            },
        }
    }

    /// What a save over it must expect.
    fn raw(&self) -> Option<String> {
        match self {
            Self::Gone => None,
            Self::Text(markdown) => Some(markdown.raw.clone()),
            Self::Unreadable { raw, .. } => Some(raw.clone()),
        }
    }
}

impl TextFileView {
    /// A view of `file`, rendered when it is `markdown`, and otherwise in
    /// the editor from the start.
    pub(super) fn new(
        path: String,
        file: TextFile,
        markdown: bool,
        files: Files,
        cx: &mut Context<Self>,
    ) -> Self {
        let rendered = if markdown { file.text.as_str() } else { "" };
        let folds = Folds::default();
        folds.set_text(rendered);
        let state = cx.new(|cx| TextViewState::markdown(rendered, cx));
        let text = SharedString::from(file.text);
        Self {
            path,
            base: Some(file.raw),
            bom: file.bom,
            saved: text.clone(),
            text,
            state,
            editor: None,
            editing: !markdown,
            markdown,
            status: Status::Idle,
            files,
            focus: cx.focus_handle(),
            _edits: None,
            find: None,
            keep_scroll: Rc::default(),
            folds,
            asking: None,
            // Closed with the agent waiting: it goes ahead, as it would
            // with nobody there to ask.
            _release: cx.on_release(|this, cx| this.answer_asks(true, None, cx)),
        }
    }

    /// What its tab is called: the file's name.
    pub(super) fn title(&self) -> String {
        let name = self.path.rsplit('/').find(|part| !part.is_empty());
        name.unwrap_or(&self.path).to_string()
    }

    /// The file changed on disk: read again, and shown at once unless the
    /// user has edits, who then picks. Not while saving or reading, which
    /// see the change themselves.
    pub(super) fn changed_on_disk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reload(window, cx);
    }

    /// `agent` waits to edit the file, which the user has edits of: asked
    /// in a note, and `answer` called with the user's choice.
    pub(super) fn ask_edit(&mut self, agent: String, answer: EditAnswer, cx: &mut Context<Self>) {
        match &mut self.asking {
            Some((_, answers)) => answers.push(answer),
            None => self.asking = Some((agent, vec![answer])),
        }
        cx.notify();
    }

    /// Answer every agent waiting to edit the file.
    fn answer_asks(&mut self, allow: bool, reason: Option<String>, cx: &mut App) {
        let Some((_, answers)) = self.asking.take() else {
            return;
        };
        for answer in answers {
            answer(allow, reason.clone(), cx);
        }
    }

    /// The user's edits saved, then the agent's.
    fn save_first(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        let path = self.path.clone();
        let done: SaveDone = Box::new(move |saved, cx| {
            // Deferred: a save may answer from inside this update.
            cx.defer(move |cx| {
                view.update(cx, |this, cx| {
                    let reason = (!saved).then(|| {
                        format!(
                            "The user has edits of {path} in harmonium that could not be saved \
                             yet: do not change the file now. Ask the user, or try again later."
                        )
                    });
                    this.answer_asks(saved, reason, cx);
                    cx.notify();
                })
                .ok();
            });
        });
        self.save(Some(done), window, cx);
    }

    fn stop_edit(&mut self, cx: &mut Context<Self>) {
        let reason = format!(
            "The user has unsaved edits of {} in harmonium and asked you not to change the \
             file now. Ask the user before you edit it.",
            self.path
        );
        self.answer_asks(false, Some(reason), cx);
        cx.notify();
    }

    pub(super) fn path(&self) -> &str {
        &self.path
    }

    /// The user has edits that are not saved.
    pub(super) fn unsaved(&self) -> bool {
        self.text != self.saved
    }

    /// The agent showed the file again: shown at once, unless the user has
    /// edits, who then picks.
    pub(super) fn shown_again(
        &mut self,
        file: TextFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.arrived(Theirs::Text(file), window, cx);
    }

    fn arrived(&mut self, theirs: Theirs, window: &mut Window, cx: &mut Context<Self>) {
        if self.base.is_some() && theirs.raw() == self.base {
            // What the user started from, or just saved.
            if !matches!(self.status, Status::Saved) {
                self.status = Status::Idle;
            }
        } else if self.unsaved() {
            self.status = Status::Conflict(theirs);
        } else {
            match theirs {
                Theirs::Text(file) => self.adopt(file, window, cx),
                Theirs::Gone => self.status = Status::Failed(format!("{} is gone", self.path)),
                Theirs::Unreadable { why, .. } => self.status = Status::Failed(why),
            }
        }
        cx.notify();
    }

    /// Show `file`, and edit it from now on, the user's edits dropped.
    fn adopt(&mut self, file: TextFile, window: &mut Window, cx: &mut Context<Self>) {
        let text = SharedString::from(file.text);
        self.base = Some(file.raw);
        self.bom = file.bom;
        self.saved = text.clone();
        self.set_text(text.clone(), cx);
        if let Some(editor) = &self.editor {
            editor.update(cx, |editor, cx| editor.set_value(text, window, cx));
        }
        self.status = Status::Idle;
        // Nothing of the user's left to lose.
        self.answer_asks(true, None, cx);
    }

    fn set_text(&mut self, text: SharedString, cx: &mut Context<Self>) {
        if self.markdown {
            // Before the view is told: its parse asks which folds are open.
            self.folds.set_text(&text);
            let list = self.state.read(cx).list_state().clone();
            self.keep_scroll
                .set(Some((list.logical_scroll_top(), list.item_count())));
            self.state.update(cx, |state, cx| state.set_text(&text, cx));
        }
        self.text = text;
        if self.find.is_some() {
            self.search(false, cx);
        }
    }

    fn open_find(&mut self, _: &Find, window: &mut Window, cx: &mut Context<Self>) {
        self.find_in_tab(window, cx);
    }

    /// Put a find bar over a Markdown tab, searching the pane the user is in:
    /// the editor's buffer, or the preview's rendered text. Only one at a time,
    /// because the two are different texts with different matches — the button
    /// in the bar says which it is and switches to the other.
    fn find_in_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.markdown {
            // A code tab has one text and one bar already: the editor's, which
            // knows its buffer, its folds and its selections.
            let editor = self.editor(window, cx);
            let focus = editor.focus_handle(cx);
            window.focus(&focus, cx);
            window.dispatch_action(Box::new(gpui_component::input::Search), cx);
            return;
        }
        if let Some(find) = &self.find {
            // Asking again is how the search follows the user: it moves to the
            // pane the keyboard is in, and the keyboard comes back to the bar.
            // The bar itself holding the keyboard is the exception: the user is
            // typing the query, and the chord that called the bar back must not
            // move the search out from under them.
            if !find.input.focus_handle(cx).is_focused(window) {
                let pane = self.pane_under_keyboard(window, cx);
                self.aim(pane, true, cx);
            }
            let focus = self.find.as_ref().expect("the bar").input.focus_handle(cx);
            window.focus(&focus, cx);
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find"));
        let subscription =
            cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, _, cx| match event {
                    InputEvent::Change => this.search(true, cx),
                    InputEvent::PressEnter { shift, .. } => this.step(!shift, cx),
                    _ => {}
                },
            );
        let pane = self.pane_under_keyboard(window, cx);
        window.focus(&input.focus_handle(cx), cx);
        self.find = Some(FindBar {
            input,
            pane,
            found: Vec::new(),
            current: 0,
            _input: subscription,
        });
        cx.notify();
        self.search(true, cx);
    }

    /// The pane the keyboard is in, which is where a search asked for now is
    /// aimed. A click only moves the keyboard; the chord moves the search.
    fn pane_under_keyboard(&self, window: &mut Window, cx: &App) -> Pane {
        match &self.editor {
            Some(editor) if editor.focus_handle(cx).is_focused(window) => Pane::Source,
            // Nothing else in the tab holds the keyboard, so wherever it is
            // but the text means the preview, whose clicks land on the tab.
            _ => Pane::Preview,
        }
    }

    /// Aim the open search at the other pane, which is what its button is for:
    /// a deliberate "search over there", so it goes on to the nearest match.
    fn switch_pane(&mut self, cx: &mut Context<Self>) {
        let Some(find) = self.find.as_ref() else {
            return;
        };
        let other = match find.pane {
            Pane::Source => Pane::Preview,
            Pane::Preview => Pane::Source,
        };
        self.aim(other, true, cx);
    }

    /// Aim the search, if one is open, at `pane`. The query stays, and what it
    /// matches is whatever that pane's text has, at its own offsets. The bar
    /// follows, so it keeps saying which pane is being searched.
    fn aim(&mut self, pane: Pane, go: bool, cx: &mut Context<Self>) {
        let open = match self.find.as_mut() {
            None => false,
            Some(find) => {
                if find.pane == pane {
                    false
                } else {
                    find.pane = pane;
                    find.found = Vec::new();
                    find.current = 0;
                    true
                }
            }
        };
        if open {
            cx.notify();
            self.search(go, cx);
        }
    }

    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find = None;
        self.state
            .update(cx, |state, cx| state.clear_range_highlights(cx));
        // The editor's highlights are ours to clear when we put them there: it
        // has no bar of its own showing to close.
        if let Some(editor) = &self.editor {
            editor.update(cx, |editor, cx| editor.close_search(cx));
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Find the query again, in the pane this search is aimed at, and go to the
    /// match nearest the one gone to before when `go`.
    fn search(&mut self, go: bool, cx: &mut Context<Self>) {
        let Some((query, source)) = self.find.as_ref().map(|find| {
            (
                find.input.read(cx).value().to_string(),
                find.pane == Pane::Source,
            )
        }) else {
            return;
        };
        if source {
            // The editor holds the buffer, highlights its own matches and
            // scrolls to the one it is on, so it is asked rather than told.
            let Some(editor) = self.editor.clone() else {
                return;
            };
            editor.update(cx, |editor, cx| editor.set_search_query(query, true, cx));
            let (found, current) = {
                let read = editor.read(cx);
                let matcher = &read.search_session().matcher;
                (matcher.matched_ranges().to_vec(), matcher.current())
            };
            self.set_found(found, current, go, cx);
            return;
        }
        let rendered = self.state.read(cx).rendered_text();
        let found: Vec<_> = crate::text::occurrences(rendered.as_str(), &query, false)
            .into_iter()
            .take(MOST_FOUND)
            .collect();
        self.set_found(found, None, go, cx);
    }

    /// What the open search found, and which match it is on. `None` keeps the
    /// cursor where the bar had it, shortening it to the new list: the query
    /// narrowed, so the match before this one is still the nearest.
    fn set_found(
        &mut self,
        found: Vec<Range<usize>>,
        current: Option<usize>,
        go: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(find) = self.find.as_mut() {
            find.found = found;
            find.current = current
                .unwrap_or(find.current)
                .min(find.found.len().saturating_sub(1));
        }
        // Whichever pane is searched, the other shows nothing of it: two
        // highlights of one query, at offsets that do not agree, is worse than
        // one. The editor is quietened here; it highlights itself when it is
        // the target, from `set_search_query`.
        if matches!(self.find.as_ref(), Some(find) if find.pane == Pane::Preview) {
            if let Some(editor) = &self.editor {
                editor.update(cx, |editor, cx| editor.close_search(cx));
            }
        }
        self.mark(go, cx);
    }

    /// On to the next match, or back to the previous one.
    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let source = matches!(self.find.as_ref(), Some(find) if find.pane == Pane::Source);
        if source {
            let Some(editor) = self.editor.clone() else {
                return;
            };
            // The editor moves and scrolls its own pane to the match.
            editor.update(cx, |editor, cx| {
                if forward {
                    editor.next_search_match(cx)
                } else {
                    editor.previous_search_match(cx)
                }
            });
            let (found, current) = {
                let read = editor.read(cx);
                let matcher = &read.search_session().matcher;
                (
                    matcher.matched_ranges().to_vec(),
                    matcher.current().unwrap_or_default(),
                )
            };
            if let Some(find) = self.find.as_mut() {
                find.found = found;
                find.current = current;
            }
            cx.notify();
            return;
        }
        let count = match &self.find {
            Some(find) => find.found.len(),
            None => return,
        };
        if count == 0 {
            return;
        }
        if let Some(find) = self.find.as_mut() {
            find.current = if forward {
                (find.current + 1) % count
            } else {
                (find.current + count - 1) % count
            };
        }
        self.mark(true, cx);
    }

    /// Highlight what the preview was asked to find, the current match more
    /// strongly, and scroll to that one when `go`.
    fn mark(&mut self, go: bool, cx: &mut Context<Self>) {
        let Some(find) = &self.find else {
            return;
        };
        let (preview, current, found) =
            (find.pane == Pane::Preview, find.current, find.found.clone());
        let highlights: Vec<_> = if preview {
            found
                .iter()
                .enumerate()
                .map(|(at, range)| {
                    let color = if at == current {
                        theme::accent().alpha(0.45)
                    } else {
                        theme::warn().alpha(0.3)
                    };
                    RangeHighlight::new(range.clone(), color)
                })
                .collect()
        } else {
            Vec::new()
        };
        let current = preview.then(|| found.get(current).cloned()).flatten();
        self.state.update(cx, |state, cx| {
            if highlights.is_empty() {
                state.clear_range_highlights(cx);
            } else {
                let _ = state.set_range_highlights(highlights, cx);
            }
            if let Some(range) = current.filter(|_| go) {
                let _ = state.reveal_range(range, cx);
            }
        });
        cx.notify();
    }

    fn find_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let find = self.find.as_ref()?;
        let typed = !find.input.read(cx).value().is_empty();
        let count = match find.found.len() {
            0 if typed => "No matches".to_string(),
            0 => String::new(),
            n => format!("{} of {n}", find.current + 1),
        };
        let step = |id: &'static str, glyph: &'static str, forward: bool| {
            ui::button(id)
                .debug_selector(move || id.into())
                .text_xs()
                .child(glyph)
                .on_click(cx.listener(move |this, _, _, cx| this.step(forward, cx)))
        };
        // Which pane this searches, and the way to the other: only while both
        // are shown, which is a Markdown tab being edited.
        let pane = match find.pane {
            Pane::Source => "the text",
            Pane::Preview => "the preview",
        };
        Some(
            div()
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .pb_1()
                .text_xs()
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_find(window, cx);
                        cx.stop_propagation();
                    }
                }))
                .child(div().w_48().min_w_24().child(ui::field(&find.input)))
                .child(step("find-previous", "\u{2191}", false))
                .child(step("find-next", "\u{2193}", true))
                .child(
                    div()
                        .min_w_20()
                        .text_color(if typed && find.found.is_empty() {
                            theme::error()
                        } else {
                            theme::fg_dim()
                        })
                        .child(count),
                )
                .when(self.editing, |bar| {
                    bar.child(
                        ui::button("find-pane")
                            .debug_selector(move || "find-pane".into())
                            .text_xs()
                            .child(format!("in {pane} \u{21c4}"))
                            .on_click(cx.listener(|this, _, _, cx| this.switch_pane(cx))),
                    )
                })
                .child(
                    ui::button("find-close")
                        .debug_selector(move || "find-close".into())
                        .text_xs()
                        .child("\u{d7}")
                        .on_click(cx.listener(|this, _, window, cx| this.close_find(window, cx))),
                ),
        )
    }

    fn toggle_editing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing = !self.editing;
        if self.editing {
            let editor = self.editor(window, cx);
            window.focus(&editor.focus_handle(cx), cx);
            // The keyboard comes with the pane that opened.
            self.aim(Pane::Source, false, cx);
        } else {
            window.focus(&self.focus, cx);
            // The text is gone from the tab, so a search can only be in the
            // preview now.
            self.aim(Pane::Preview, false, cx);
        }
        cx.notify();
    }

    /// The editor, made the first time it is needed.
    fn editor(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<EditorState> {
        if let Some(editor) = &self.editor {
            return editor.clone();
        }
        let (markdown, language) = (self.markdown, crate::language::of(&self.path));
        let editor = cx.new(|cx| {
            let editor = EditorState::new(window, cx)
                .language(language)
                .soft_wrap(markdown)
                .line_number(!markdown)
                // The editor's built-in search panel is for a code tab, which
                // has no bar of its own. A Markdown tab has one: the panel
                // takes the same chord, and re-focuses its own field whenever
                // the tab's bar writes the query, so one word typed ended one
                // letter in each. Off, the chord reaches the tab's `Find`, and
                // the tab searches the buffer through `set_search_query`, which
                // highlights without the panel.
                .searchable(!markdown);
            if markdown {
                editor.folding(false).indent_guides(false)
            } else {
                editor
            }
        });
        let text = self.text.clone();
        editor.update(cx, |editor, cx| editor.set_value(text, window, cx));
        self._edits = Some(cx.subscribe_in(
            &editor,
            window,
            |this, editor, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = editor.read(cx).value();
                    this.set_text(text, cx);
                    if matches!(this.status, Status::Saved | Status::Failed(_)) {
                        this.status = Status::Idle;
                    }
                    cx.notify();
                }
            },
        ));
        self.editor = Some(editor.clone());
        editor
    }

    fn busy(&self) -> bool {
        matches!(self.status, Status::Busy(_))
    }

    /// Save the text; `done`, if any, hears whether it was.
    fn save(&mut self, done: Option<SaveDone>, window: &mut Window, cx: &mut Context<Self>) {
        let done = done.unwrap_or_else(|| Box::new(|_, _| {}));
        if !self.unsaved() {
            return done(true, cx);
        }
        if self.busy() {
            return done(false, cx);
        }
        if self.text.len() > MAX_TEXT_BYTES {
            self.status = Status::Failed(format!(
                "larger than {} KiB: not saved",
                MAX_TEXT_BYTES / 1024
            ));
            cx.notify();
            return done(false, cx);
        }
        let mut bytes = Vec::with_capacity(self.text.len() + 3);
        if self.bom {
            bytes.extend("\u{feff}".as_bytes());
        }
        bytes.extend(self.text.as_bytes());
        let content = base64::engine::general_purpose::STANDARD.encode(bytes);
        let op = FileOp::Write {
            path: self.path.clone(),
            content: content.clone(),
            expect: self.base.clone(),
        };
        let text = self.text.clone();
        self.request(op, "Saving…", window, cx, move |this, outcome, _, cx| {
            this.status = match outcome {
                Ok(FileOutcome::Written) => {
                    this.base = Some(content);
                    this.saved = text;
                    if !this.unsaved() {
                        this.answer_asks(true, None, cx);
                    }
                    Status::Saved
                }
                Ok(FileOutcome::Changed { file }) => Status::Conflict(Theirs::of(file)),
                Ok(FileOutcome::Failed { error }) | Err(error) => Status::Failed(error),
                Ok(FileOutcome::Read { .. }) => {
                    Status::Failed("the agent's session answered a save with a read".into())
                }
            };
            done(this.status == Status::Saved, cx);
        });
    }

    /// Read the file again, as it is now.
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        let op = FileOp::Read {
            path: self.path.clone(),
        };
        // Said again once read: rereading changes nothing by itself.
        let before = self.status.clone();
        self.request(
            op,
            "Reading…",
            window,
            cx,
            move |this, outcome, window, cx| {
                this.status = before;
                match outcome {
                    Ok(FileOutcome::Read { file }) => {
                        this.arrived(Theirs::of(Some(file)), window, cx)
                    }
                    Ok(FileOutcome::Failed { error }) | Err(error) => {
                        this.status = Status::Failed(error)
                    }
                    Ok(_) => {
                        this.status = Status::Failed(
                            "the agent's session answered a read with a write".into(),
                        )
                    }
                }
            },
        );
    }

    /// Have `op` done in the agent's sandbox, saying `busy` until `then`
    /// hears how it went.
    fn request(
        &mut self,
        op: FileOp,
        busy: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Result<FileOutcome, String>, &mut Window, &mut Context<Self>)
            + 'static,
    ) {
        self.status = Status::Busy(busy);
        let (sender, outcome) = futures::channel::oneshot::channel();
        (self.files)(
            op,
            Box::new(move |result, _| {
                let _ = sender.send(result);
            }),
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let result = (outcome.await).unwrap_or_else(|_| Err("harmonium is closing".into()));
            this.update_in(cx, |this, window, cx| {
                then(this, result, window, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Keep the user's text: saved over the file as it is now.
    fn keep_mine(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Status::Conflict(theirs) = &self.status else {
            return;
        };
        self.base = theirs.raw();
        if let Theirs::Text(file) = theirs {
            self.saved = file.text.clone().into();
        }
        self.status = Status::Idle;
        self.save(None, window, cx);
        cx.notify();
    }

    /// Take the file as it is now, the user's edits dropped.
    fn take_theirs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Status::Conflict(Theirs::Text(file)) = &self.status else {
            return;
        };
        let file = file.clone();
        self.adopt(file, window, cx);
        cx.notify();
    }

    fn header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let said = match &self.status {
            Status::Busy(busy) => Some(SharedString::from(*busy)),
            _ if self.unsaved() => Some("Unsaved".into()),
            Status::Saved => Some("Saved".into()),
            _ => None,
        };
        let button = |id: &'static str, label: &'static str| {
            ui::button(id)
                .debug_selector(move || id.into())
                .text_xs()
                .child(label)
        };
        div()
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .py_1()
            .text_xs()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme::fg_dim())
                    .child(SharedString::from(self.path.clone())),
            )
            .when_some(said, |header, said| {
                header.child(div().text_color(theme::fg_dim()).child(said))
            })
            .child(
                button("text-find", "Find")
                    .on_click(cx.listener(|this, _, window, cx| this.find_in_tab(window, cx))),
            )
            .child(
                button("markdown-reload", "Reload")
                    .on_click(cx.listener(|this, _, window, cx| this.reload(window, cx))),
            )
            .when(self.markdown, |header| {
                header.child(
                    button(
                        "markdown-edit",
                        if self.editing { "Preview" } else { "Edit" },
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_editing(window, cx))),
                )
            })
            .when(self.editing || self.unsaved(), |header| {
                header.child(
                    button("markdown-save", "Save")
                        .when(!self.unsaved(), |save| save.text_color(theme::fg_dim()))
                        .on_click(cx.listener(|this, _, window, cx| this.save(None, window, cx))),
                )
            })
    }

    /// What went wrong, or the choice a conflict leaves the user.
    fn note(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if let Some((agent, _)) = &self.asking {
            let button = |id: &'static str, label: &'static str| {
                ui::button(id)
                    .debug_selector(move || id.into())
                    .text_xs()
                    .child(label)
            };
            let said = format!("{agent} wants to edit this file, which has your unsaved edits.");
            let note = ui::warning_note("edit-asked", said)
                .child(
                    button("edit-save-first", "Save mine first")
                        .on_click(cx.listener(|this, _, window, cx| this.save_first(window, cx))),
                )
                .child(button("edit-allow", "Let it edit").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.answer_asks(true, None, cx);
                        cx.notify();
                    },
                )))
                .child(
                    button("edit-stop", "Stop it")
                        .on_click(cx.listener(|this, _, _, cx| this.stop_edit(cx))),
                );
            return Some(div().px_2().pb_1().child(note).into_any_element());
        }
        let note = match &self.status {
            Status::Failed(error) => ui::error_note("markdown-error", error.clone()),
            Status::Conflict(theirs) => {
                let said = match theirs {
                    Theirs::Gone => format!("{} was removed since you started editing.", self.path),
                    Theirs::Text(_) => {
                        format!("{} changed since you started editing.", self.path)
                    }
                    Theirs::Unreadable { why, .. } => {
                        format!(
                            "The file changed since you started editing, and is not shown: {why}"
                        )
                    }
                };
                let note = ui::warning_note("markdown-conflict", said).child(
                    ui::button("markdown-keep-mine")
                        .debug_selector(|| "markdown-keep-mine".into())
                        .text_xs()
                        .child("Save mine over it")
                        .on_click(cx.listener(|this, _, window, cx| this.keep_mine(window, cx))),
                );
                match theirs {
                    Theirs::Text(_) => note.child(
                        ui::button("markdown-take-theirs")
                            .debug_selector(|| "markdown-take-theirs".into())
                            .text_xs()
                            .child("Take the file's")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.take_theirs(window, cx)),
                            ),
                    ),
                    _ => note,
                }
            }
            _ => return None,
        };
        Some(div().px_2().pb_1().child(note).into_any_element())
    }

    fn save_action(&mut self, _: &Save, window: &mut Window, cx: &mut Context<Self>) {
        self.save(None, window, cx);
    }
}

impl Searchable for TextFileView {
    fn find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find_in_tab(window, cx);
    }
}

impl Unsaved for TextFileView {
    fn unsaved(&self, _: &App) -> bool {
        TextFileView::unsaved(self)
    }

    fn save(&mut self, done: SaveDone, window: &mut Window, cx: &mut Context<Self>) {
        TextFileView::save(self, Some(done), window, cx)
    }
}

impl Focusable for TextFileView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TextFileView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let editor = self.editing.then(|| self.editor(window, cx)).map(|editor| {
            div()
                .h_full()
                .debug_selector(|| "pane-source".into())
                .when(self.markdown, |side| {
                    side.w_1_2().border_r_1().border_color(theme::border())
                })
                .when(!self.markdown, |whole| whole.flex_1().min_w_0())
                .child(Editor::new(&editor).size_full().text_sm())
        });
        let preview = self.markdown.then(|| {
            // A file's HTML is shown as the text it is written as, with the
            // two kinds of collapsible block folded to a bar (see
            // [`crate::fold`]). Set before `inert` adds its plugins.
            let extensions = self
                .folds
                .apply(MarkdownExtensions::default().raw_html(false));
            let view = TextView::new(&self.state).markdown_extensions(extensions);
            let preview = thread::inert(view, &self.text).scrollable(true);
            // Laid out with the preview, which may have started over at the
            // top: put back where it was before it is drawn. Ahead of the
            // preview, whose list is placed after this.
            let (keep, list) = (
                self.keep_scroll.clone(),
                self.state.read(cx).list_state().clone(),
            );
            let keep_place = canvas(
                move |_, _, _| {
                    if let Some((top, blocks)) = keep.get() {
                        if list.item_count() != blocks {
                            keep.set(None);
                            list.scroll_to(top);
                        }
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_0();
            div()
                .relative()
                .debug_selector(|| "pane-preview".into())
                .flex_1()
                .min_w_0()
                .min_h_0()
                .pl_4()
                .pr_1()
                .pb_2()
                .child(keep_place)
                .child(preview)
        });
        let body = div()
            .flex()
            .flex_1()
            .min_h_0()
            .children(editor)
            .children(preview);
        let list = self.state.read(cx).list_state().clone();
        let header = self.header(cx);
        let note = self.note(cx);
        let find = self.find_bar(cx);
        paging::pages(div().track_focus(&self.focus), list, cx.entity_id())
            .key_context(CONTEXT)
            .on_action(cx.listener(Self::save_action))
            .on_action(cx.listener(Self::open_find))
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::surface())
            .child(header)
            .children(note)
            .children(find)
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn b64(text: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(text)
    }

    /// The two kinds of fold, as the ask that brought them in writes them.
    const SAMPLE: &str = r#"Intro.

<details>
<summary>Variant B</summary>

```python
def b():
    return "details"
```

- a bullet inside details

</details>

> [!note]- Variant A
>
> ```python
> def a():
>     return "callout"
> ```

Tail.
"#;

    fn file(text: &str) -> TextFile {
        TextFile {
            text: text.into(),
            raw: b64(text),
            bom: false,
        }
    }

    /// A file on a disk of its own, which the view reads and writes as the
    /// agent's `harmonium-mcp` would.
    #[derive(Clone)]
    struct Disk(Rc<RefCell<Option<String>>>);

    impl Disk {
        fn new(text: &str) -> Self {
            Self(Rc::new(RefCell::new(Some(text.into()))))
        }
        fn holds(&self) -> Option<String> {
            self.0.borrow().clone()
        }
        fn set(&self, text: &str) {
            *self.0.borrow_mut() = Some(text.into());
        }
        fn files(&self) -> Files {
            let disk = self.0.clone();
            Rc::new(move |op, done, cx| {
                let encoded = disk.borrow().as_deref().map(b64);
                let outcome = match op {
                    FileOp::Read { path } => match encoded {
                        Some(content) => FileOutcome::Read {
                            file: FileArg { path, content },
                        },
                        None => FileOutcome::Failed {
                            error: "gone".into(),
                        },
                    },
                    FileOp::Write {
                        path,
                        content,
                        expect,
                    } => {
                        if expect != encoded {
                            let file = encoded.map(|content| FileArg { path, content });
                            FileOutcome::Changed { file }
                        } else {
                            let bytes = base64::engine::general_purpose::STANDARD
                                .decode(content)
                                .unwrap();
                            *disk.borrow_mut() = Some(String::from_utf8(bytes).unwrap());
                            FileOutcome::Written
                        }
                    }
                };
                cx.defer(move |cx| done(Ok(outcome), cx));
            })
        }
    }

    fn open<'a>(
        text: &str,
        disk: &Disk,
        cx: &'a mut gpui::TestAppContext,
    ) -> (Entity<TextFileView>, &'a mut gpui::VisualTestContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            crate::paging::init(cx);
            init(cx);
        });
        let holder = Rc::new(RefCell::new(None));
        let keep = holder.clone();
        let (text, files) = (text.to_string(), disk.files());
        let (_, cx) = cx.add_window_view(move |window, cx| {
            let view =
                cx.new(|cx| TextFileView::new("/w/a.md".into(), file(&text), true, files, cx));
            *keep.borrow_mut() = Some(view.clone());
            gpui_component::Root::new(view, window, cx)
        });
        let view = holder.borrow().clone().expect("the view was built");
        cx.run_until_parked();
        (view, cx)
    }

    fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        cx.run_until_parked();
        let at = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is not drawn"))
            .center();
        cx.simulate_click(at, gpui::Modifiers::default());
        cx.run_until_parked();
    }

    /// Replace the editor's text with `text`, typed.
    fn edit(view: &Entity<TextFileView>, text: &str, cx: &mut gpui::VisualTestContext) {
        let editor = view.read_with(cx, |view, _| view.editor.clone().expect("editing"));
        cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-a"
        } else {
            "ctrl-a"
        });
        cx.simulate_input(text);
        cx.run_until_parked();
    }

    /// A long file moves a screen at a time on Page Up and Down, and stops
    /// at its top.
    #[gpui::test]
    fn a_long_file_pages(cx: &mut gpui::TestAppContext) {
        let text: String = (1..=500).map(|n| format!("Line {n}\n\n")).collect();
        let disk = Disk::new(&text);
        let (view, cx) = open(&text, &disk, cx);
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

    /// Typing shows in the preview at once, and saving writes the file.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn an_edit_is_previewed_and_saved(cx: &mut gpui::TestAppContext) {
        let disk = Disk::new("# Draft\n");
        let (view, cx) = open("# Draft\n", &disk, cx);
        click(cx, "markdown-edit");
        edit(&view, "x", cx);
        view.read_with(cx, |view, cx| {
            assert_eq!(view.text.as_ref(), "x");
            assert_eq!(view.state.read(cx).rendered_text().as_str().trim_end(), "x");
            assert!(view.unsaved());
        });
        assert_eq!(disk.holds().as_deref(), Some("# Draft\n"), "saved unasked");
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-s"
        } else {
            "ctrl-s"
        });
        cx.run_until_parked();
        assert_eq!(disk.holds().as_deref(), Some("x"));
        view.read_with(cx, |view, _| {
            assert!(!view.unsaved());
            assert_eq!(view.status, Status::Saved);
        });
    }

    /// The agent changed the file while the user edited it: a save does
    /// not overwrite it unasked, and the user picks.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn a_file_changed_meanwhile_is_not_overwritten_unasked(cx: &mut gpui::TestAppContext) {
        let disk = Disk::new("a");
        let (view, cx) = open("a", &disk, cx);
        click(cx, "markdown-edit");
        edit(&view, "mine", cx);
        disk.set("theirs");
        click(cx, "markdown-save");
        assert_eq!(disk.holds().as_deref(), Some("theirs"));
        view.read_with(cx, |view, _| {
            assert_eq!(view.status, Status::Conflict(Theirs::Text(file("theirs"))));
        });
        click(cx, "markdown-keep-mine");
        assert_eq!(disk.holds().as_deref(), Some("mine"));
        view.read_with(cx, |view, _| assert!(!view.unsaved()));

        edit(&view, "again", cx);
        disk.set("theirs again");
        click(cx, "markdown-save");
        click(cx, "markdown-take-theirs");
        assert_eq!(disk.holds().as_deref(), Some("theirs again"));
        view.read_with(cx, |view, cx| {
            assert_eq!(view.text.as_ref(), "theirs again");
            let editor = view.editor.as_ref().expect("editing");
            assert_eq!(editor.read(cx).value().as_ref(), "theirs again");
            assert!(!view.unsaved());
        });
    }

    /// `show_file` with the tab of the same file puts it into the view,
    /// which keeps the user's place and edits; another file is refused
    /// while the user has edits there, rather than thrown away.
    #[gpui::test]
    fn showing_into_a_tab_keeps_the_users_edits(cx: &mut gpui::TestAppContext) {
        use super::super::{Content, FileTools, Loaded};
        use crate::mcp::tests::{record, Fixture};
        let (fixture, cx) = Fixture::new(vec![record("a")], cx);
        let tools = FileTools {
            host: crate::extension::Host::new(fixture.workspace.downgrade()),
            mcp: fixture.mcp.clone(),
            owned: Default::default(),
            texts: Default::default(),
            window: Default::default(),
        };
        let agent = "a".to_string();
        let loaded = |path: &str, text: &str| Loaded {
            path: path.into(),
            content: Content::Markdown(file(text)),
        };
        let show = |shown: Loaded, tab: Option<String>, cx: &mut gpui::VisualTestContext| {
            let result = cx.update(|window, cx| tools.show(shown, tab, &agent, window, cx));
            cx.run_until_parked();
            result.map(|shown| shown.tab)
        };
        let tab = show(loaded("/w/a.md", "a"), None, cx).unwrap();
        let key = (agent.clone(), tab.clone());
        let shown = || {
            let view = tools
                .texts
                .borrow()
                .get(&key)
                .and_then(|view| view.upgrade());
            view.expect("a text view in the tab")
        };
        let view = shown();

        assert_eq!(
            show(loaded("/w/a.md", "b"), Some(tab.clone()), cx),
            Ok(tab.clone())
        );
        assert_eq!(shown(), view, "replaced rather than updated");
        view.read_with(cx, |view, _| assert_eq!(view.text.as_ref(), "b"));

        view.update(cx, |view, cx| view.set_text("mine".into(), cx));
        let error = show(loaded("/w/other.md", "x"), Some(tab.clone()), cx).unwrap_err();
        assert!(error.contains("unsaved edits of /w/a.md"), "{error}");
        assert_eq!(shown(), view);
        assert_eq!(show(loaded("/w/a.md", "c"), Some(tab.clone()), cx), Ok(tab));
        view.read_with(cx, |view, _| {
            assert_eq!(view.text.as_ref(), "mine");
            assert_eq!(view.status, Status::Conflict(Theirs::Text(file("c"))));
        });
    }

    /// Opened by the user, as from the review: read in the agent's sandbox
    /// by its path in the agent's working directory, code put in the
    /// editor, what is not text refused saying why, and a file open already
    /// shown again in its own tab.
    #[gpui::test]
    fn a_file_opened_is_read_in_the_sandbox_and_edited_or_refused(cx: &mut gpui::TestAppContext) {
        use super::super::FileTools;
        use crate::mcp::protocol::AppMessage;
        use crate::mcp::tests::{record, Fixture};
        let (fixture, cx) = Fixture::new(vec![record("a")], cx);
        let server = fixture.connect(1, "a", "t-a", cx);
        let tools = FileTools {
            host: crate::extension::Host::new(fixture.workspace.downgrade()),
            mcp: fixture.mcp.clone(),
            owned: Default::default(),
            texts: Default::default(),
            window: Default::default(),
        };
        let info = fixture.info("a", cx);
        let open = |path: &str, content: &[u8], cx: &mut gpui::VisualTestContext| {
            let outcome = Rc::new(RefCell::new(None));
            let heard = outcome.clone();
            cx.update(|window, cx| {
                let done = Box::new(move |result, _: &mut App| *heard.borrow_mut() = Some(result));
                tools.open(&info, path.into(), done, window, cx)
            });
            cx.run_until_parked();
            // The files open, named for watching as they change.
            let request = std::iter::from_fn(|| server.try_recv().ok())
                .find(|message| !matches!(message, AppMessage::Watch { .. }));
            let Some(AppMessage::FileRequest { id, op }) = request else {
                panic!("not read in the sandbox");
            };
            let FileOp::Read { path } = op else {
                panic!("not a read: {op:?}");
            };
            let content = base64::engine::general_purpose::STANDARD.encode(content);
            let file = FileArg { path, content };
            fixture.answer_file(1, id, FileOutcome::Read { file }, cx);
            let result = outcome.borrow_mut().take();
            result.expect("answered")
        };
        let texts = |cx: &mut gpui::VisualTestContext| {
            let views: Vec<_> = (tools.texts.borrow().values())
                .filter_map(|view| view.upgrade())
                .collect();
            views
                .iter()
                .map(|view| {
                    view.read_with(cx, |view, _| {
                        (view.path.clone(), view.markdown, view.editing)
                    })
                })
                .collect::<Vec<_>>()
        };

        assert_eq!(open("src/main.rs", b"fn main() {}\n", cx), Ok(()));
        assert_eq!(
            texts(cx),
            [("/repos/p/src/main.rs".to_string(), false, true)]
        );
        let error = open("logo.bin", b"\x00\x01", cx).unwrap_err();
        assert_eq!(
            error,
            "/repos/p/logo.bin cannot be opened: the content is not text"
        );
        assert_eq!(open("src/main.rs", b"fn main() {}\n", cx), Ok(()));
        assert_eq!(texts(cx).len(), 1, "opened in a second tab");
    }

    /// Code is edited at once, with no preview to switch to.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn code_opens_in_the_editor(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            crate::paging::init(cx);
        });
        let files = Disk::new("fn main() {}").files();
        let holder = Rc::new(RefCell::new(None));
        let keep = holder.clone();
        let (_, cx) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| {
                TextFileView::new("/w/main.rs".into(), file("fn main() {}"), false, files, cx)
            });
            *keep.borrow_mut() = Some(view.clone());
            gpui_component::Root::new(view, window, cx)
        });
        cx.run_until_parked();
        let view = holder.borrow().clone().expect("the view was built");
        view.read_with(cx, |view, cx| {
            let editor = view.editor.as_ref().expect("in the editor");
            assert_eq!(editor.read(cx).value().as_ref(), "fn main() {}");
        });
        assert!(
            cx.debug_bounds("markdown-edit").is_none(),
            "a preview offered"
        );
        assert!(cx.debug_bounds("markdown-save").is_some());
    }

    /// The find key opens a bar over the preview: what is typed is found,
    /// enter goes to the next match, escape closes it.
    #[gpui::test]
    fn the_preview_finds_text(cx: &mut gpui::TestAppContext) {
        let text = "# Alpha\n\nalpha beta\n\ngamma\n";
        let disk = Disk::new(text);
        let (view, cx) = open(text, &disk, cx);
        cx.update(|window, cx| window.focus(&view.read(cx).focus_handle(cx), cx));
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-f"
        } else {
            "ctrl-f"
        });
        cx.simulate_input("alpha");
        cx.run_until_parked();
        let found = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |view, _| {
                view.find
                    .as_ref()
                    .map(|find| (find.found.clone(), find.current))
            })
        };
        assert_eq!(found(cx), Some((vec![0..5, 6..11], 0)));
        cx.simulate_keystrokes("enter");
        assert_eq!(found(cx).map(|(_, current)| current), Some(1));
        cx.simulate_keystrokes("escape");
        assert_eq!(found(cx), None);
    }

    /// A search is aimed at one pane at a time, because the two are different
    /// texts: markup is text and is not preview text, and the same word sits at
    /// different offsets in each. What is searched is the pane the bar names.
    #[gpui::test]
    fn the_split_searches_the_pane_it_is_aimed_at(cx: &mut gpui::TestAppContext) {
        let text = "# Alpha\n\nalpha **beta** alpha\n";
        let disk = Disk::new(text);
        let (view, cx) = open(text, &disk, cx);
        click(cx, "markdown-edit");
        // Turning Edit on puts the keyboard in the editor, and that is the pane
        // the bar opens aimed at.
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-f"
        } else {
            "ctrl-f"
        });
        let bar = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |view, cx| {
                view.find.as_ref().map(|find| {
                    (
                        find.pane,
                        find.found.clone(),
                        find.input.read(cx).value().to_string(),
                    )
                })
            })
        };
        // Editing, with the keyboard in the editor, so the bar opens aimed at
        // the text the user types in.
        assert_eq!(bar(cx).map(|(pane, _, _)| pane), Some(Pane::Source));
        view.read_with(cx, |view, cx| {
            let session = view
                .editor
                .as_ref()
                .expect("editing")
                .read(cx)
                .search_session();
            assert!(!session.open, "the editor drew its own search panel");
        });

        // Markup: two matches in the text, which the preview does not draw.
        cx.simulate_input("**");
        cx.run_until_parked();
        assert_eq!(
            bar(cx).map(|(pane, found, _)| (pane, found.len())),
            Some((Pane::Source, 2))
        );
        // It is the editor that holds the buffer, so it is what was searched.
        view.read_with(cx, |view, cx| {
            let session = view
                .editor
                .as_ref()
                .expect("editing")
                .read(cx)
                .search_session();
            assert_eq!(session.query, "**", "the editor was not asked");
            assert_eq!(session.matcher.len(), 2);
        });

        // The same query at the preview: the asterisks are not in what it
        // renders, so there is nothing to find.
        click(cx, "find-pane");
        assert_eq!(
            bar(cx).map(|(pane, found, query)| (pane, found.len(), query)),
            Some((Pane::Preview, 0, "**".to_string())),
            "the preview kept the text's matches"
        );

        // A word both panes have is found in each at its own offsets, and the
        // preview's count is its own, not the editor's.
        type_into(&view, "alpha", cx);
        assert_eq!(
            bar(cx).map(|(pane, found, _)| (pane, found.len())),
            Some((Pane::Preview, 3))
        );
        view.read_with(cx, |view, cx| {
            let session = view
                .editor
                .as_ref()
                .expect("editing")
                .read(cx)
                .search_session();
            assert_eq!(
                session.query, "**",
                "the editor was searched behind the bar"
            );
        });
        click(cx, "find-pane");
        let (pane, found, query) = bar(cx).expect("the bar");
        assert_eq!((pane, query), (Pane::Source, "alpha".to_string()));
        // The buffer's offsets, with "# " before the heading's word.
        assert_eq!(found.len(), 3);
        assert!(found[0].start > 0, "{found:?}");
    }

    /// A fold stands where its marker was as a bar naming what is behind it,
    /// and takes that body back when the bar is clicked. The blocks folded away
    /// keep their place in the document, and no room.
    #[gpui::test]
    fn a_fold_shows_a_bar_and_hides_its_body(cx: &mut gpui::TestAppContext) {
        let text = "before\n\n<details>\n<summary>Variants</summary>\n\n```python\nx = 1\n```\n\n</details>\n\nafter\n";
        let disk = Disk::new(text);
        let (view, cx) = open(text, &disk, cx);
        let list = view.read_with(cx, |view, cx| view.state.read(cx).list_state().clone());
        let height = |ix: usize, cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            list.bounds_for_item(ix)
                .map(|bounds| bounds.size.height)
                .unwrap_or_else(|| panic!("block {ix} is not a row"))
        };
        // The rows are: "before", the bar that took the `<details>` tag and its
        // summary, the hidden code block, the hidden `</details>`, and "after".
        assert!(
            cx.debug_bounds("fold:Variants").is_some(),
            "the fold's bar is not drawn"
        );
        let gap = gpui::px(0.75 * cx.update(|window, _| window.rem_size().as_f32()));
        assert_eq!(height(2, cx), gap, "a folded block leaves a gap");
        assert_eq!(height(3, cx), gap, "the closing tag leaves a gap");
        let closed = list
            .bounds_for_item(4)
            .unwrap_or_else(|| panic!("the last block is not a row"))
            .origin
            .y;

        click(cx, "fold:Variants");

        assert!(height(2, cx) > gpui::px(0.), "the body stayed folded");
        assert_eq!(height(3, cx), gap, "the tag showed itself");
        let opened = list
            .bounds_for_item(4)
            .unwrap_or_else(|| panic!("the last block is not a row"))
            .origin
            .y;
        assert!(
            opened > closed,
            "the last block moved from {closed} to {opened}: the fold did not open"
        );
        // The text is the file's still: nothing was rewritten to fold it.
        view.read_with(cx, |view, _| assert_eq!(view.text.as_ref(), text));
    }

    /// What is folded away is still searched: a hidden block keeps the Markdown
    /// it hides in the text the preview looks over.
    #[gpui::test]
    fn a_search_reaches_behind_a_closed_fold(cx: &mut gpui::TestAppContext) {
        let text =
            "before\n\n<details>\n<summary>Variants</summary>\n\na hidden phrase\n\n</details>\n";
        let disk = Disk::new(text);
        let (view, cx) = open(text, &disk, cx);
        cx.update(|window, cx| window.focus(&view.read(cx).focus_handle(cx), cx));
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-f"
        } else {
            "ctrl-f"
        });
        cx.simulate_input("hidden phrase");
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let found = &view.find.as_ref().expect("the bar").found;
            assert_eq!(found.len(), 1, "what is folded away was not found");
        });
    }

    /// One chord, one bar. The editable pane is a code editor, and a code
    /// editor brings a search panel of its own: it answers the chord, and
    /// re-focuses its own field whenever the query changes under it, so a word
    /// typed into the tab's bar ended with its first letter in the bar and the
    /// rest in the editor. The tab's bar is the only one, and it opens aimed at
    /// the pane that had the keyboard when it was asked for: a click moves the
    /// keyboard, and only the chord moves the search with it.
    #[gpui::test]
    fn the_tab_owns_the_search_of_an_editing_markdown_file(cx: &mut gpui::TestAppContext) {
        let text = "# Alpha\n\nalpha beta\n";
        let disk = Disk::new(text);
        let (view, cx) = open(text, &disk, cx);
        let pane = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |view, _| view.find.as_ref().map(|find| find.pane))
        };
        let panel = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |view, cx| {
                view.editor
                    .as_ref()
                    .expect("editing")
                    .read(cx)
                    .search_session()
                    .open
            })
        };

        // Turning Edit on puts the keyboard in the editor, so the bar opens on
        // the editor's text, and the editor draws no panel to fight for keys.
        click(cx, "markdown-edit");
        cx.simulate_keystrokes(crate::platform::keys::FIND);
        cx.run_until_parked();
        assert_eq!(pane(cx), Some(Pane::Source), "the bar did not open");
        assert!(!panel(cx), "the editor drew its own search panel");

        // A whole word stays where it was typed.
        cx.simulate_input("alpha");
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(
                view.find
                    .as_ref()
                    .expect("the bar")
                    .input
                    .read(cx)
                    .value()
                    .to_string(),
                "alpha",
                "the bar lost the query mid-word"
            );
        });

        // A click in the preview moves the keyboard, not the search: reading
        // the preview while typing a query must not pull the query over there.
        click(cx, "pane-preview");
        assert_eq!(pane(cx), Some(Pane::Source), "a click moved the search");

        // The chord is what follows the keyboard, and it calls the bar back.
        cx.simulate_keystrokes(crate::platform::keys::FIND);
        cx.run_until_parked();
        assert_eq!(pane(cx), Some(Pane::Preview), "the chord stayed put");
        view.read_with(cx, |view, cx| {
            let session = view
                .editor
                .as_ref()
                .expect("editing")
                .read(cx)
                .search_session();
            assert!(!session.is_active(), "the text still held the highlights");
        });

        // Into the text, and the chord moves the search with the keyboard.
        click(cx, "pane-source");
        cx.simulate_keystrokes(crate::platform::keys::FIND);
        cx.run_until_parked();
        assert_eq!(pane(cx), Some(Pane::Source));

        // Asking again with the keyboard already in the bar only calls the bar
        // back: the aim stays where the user is typing the query.
        cx.simulate_keystrokes(crate::platform::keys::FIND);
        cx.run_until_parked();
        assert_eq!(pane(cx), Some(Pane::Source), "the bar re-aimed itself");

        // Closing hands the keyboard back to the tab, so asking again aims at
        // the preview.
        click(cx, "find-close");
        cx.simulate_keystrokes(crate::platform::keys::FIND);
        cx.run_until_parked();
        assert_eq!(pane(cx), Some(Pane::Preview));

        // Turning Edit off takes the text away, and with it the search: the
        // bar is left on the preview and the editor keeps no highlights.
        click(cx, "pane-source");
        cx.simulate_keystrokes(crate::platform::keys::FIND);
        cx.run_until_parked();
        assert_eq!(pane(cx), Some(Pane::Source));
        click(cx, "markdown-edit");
        assert_eq!(pane(cx), Some(Pane::Preview), "the bar stayed on the text");
        view.read_with(cx, |view, cx| {
            let session = view
                .editor
                .as_ref()
                .expect("made")
                .read(cx)
                .search_session();
            assert!(!session.is_active(), "the hidden text held the highlights");
        });

        // Turning it on again brings the keyboard, and the search, to the text.
        click(cx, "markdown-edit");
        assert_eq!(
            pane(cx),
            Some(Pane::Source),
            "the bar did not follow the text"
        );
    }

    /// Typing `text` into the open find bar, replacing what it held.
    fn type_into(view: &Entity<TextFileView>, text: &str, cx: &mut gpui::VisualTestContext) {
        let input = view.read_with(cx, |view, _| {
            view.find.as_ref().expect("the bar").input.clone()
        });
        cx.update(|window, cx| window.focus(&input.focus_handle(cx), cx));
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-a"
        } else {
            "ctrl-a"
        });
        cx.simulate_input(text);
        cx.run_until_parked();
    }

    /// A closed callout is its bar and nothing else: its body sits inside the
    /// quote the bar stands for, so opening it grows that one row and closing
    /// it leaves no room behind. An HTML block, whose body is a run of
    /// top-level blocks, leaves a gap each.
    #[gpui::test]
    fn a_closed_callout_leaves_no_room(cx: &mut gpui::TestAppContext) {
        let text = "> [!note]- Variant A\n>\n> ```python\n> def a():\n>     pass\n> ```\n\nafter\n";
        let disk = Disk::new(text);
        let (view, cx) = open(text, &disk, cx);
        let list = view.read_with(cx, |view, cx| view.state.read(cx).list_state().clone());
        let row = |ix: usize, cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            list.bounds_for_item(ix)
                .unwrap_or_else(|| panic!("block {ix} is not a row"))
        };
        assert_eq!(
            list.item_count(),
            2,
            "the callout is one row, the tail the next"
        );
        let closed = row(0, cx).size.height;
        click(cx, "fold:Variant A");
        assert_eq!(list.item_count(), 2, "opening added no rows");
        assert!(row(0, cx).size.height > closed, "the body did not appear");
        click(cx, "fold:Variant A");
        assert_eq!(
            row(0, cx).size.height,
            closed,
            "the fold did not close again"
        );
    }

    /// What a fold hides is the file's own words still: they are in the text
    /// the preview was handed, an edit inside a closed fold reaches them, and
    /// a select-all copies the file as it is written.
    #[gpui::test]
    fn what_a_fold_hides_is_still_in_the_view(cx: &mut gpui::TestAppContext) {
        let disk = Disk::new(SAMPLE);
        let (view, cx) = open(SAMPLE, &disk, cx);
        let shown = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            view.read_with(cx, |view, cx| {
                view.state.read(cx).rendered_text().as_str().to_string()
            })
        };
        assert!(
            shown(cx).contains("def b():"),
            "the fold's code was not there to be found"
        );
        assert!(
            shown(cx).contains("> def a():"),
            "a callout's code was not there either, quoted as the file writes it"
        );
        let edited = SAMPLE.replace("def b():", "def edited():");
        view.update(cx, |view, cx| view.set_text(edited.clone().into(), cx));
        assert!(
            shown(cx).contains("def edited():"),
            "an edit inside a closed fold did not reach the preview"
        );
        let all = view.update(cx, |view, cx| {
            view.state.update(cx, |state, cx| {
                state.select_all(cx);
                state.selected_text()
            })
        });
        assert_eq!(all, edited, "copying all gave something but the file");
    }

    /// A fold the user opened stays open across an edit elsewhere in the file:
    /// its state is keyed on what its bar says, not on where it sits.
    #[gpui::test]
    fn a_fold_stays_open_across_an_edit_elsewhere(cx: &mut gpui::TestAppContext) {
        let disk = Disk::new(SAMPLE);
        let (view, cx) = open(SAMPLE, &disk, cx);
        let list = view.read_with(cx, |view, cx| view.state.read(cx).list_state().clone());
        let height = |ix: usize, cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            list.bounds_for_item(ix)
                .map(|bounds| bounds.size.height)
                .unwrap_or_else(|| panic!("block {ix} is not a row"))
        };
        let gap = gpui::px(0.75 * cx.update(|window, _| window.rem_size().as_f32()));
        // Closed: the code block and the list the HTML fold hides are gaps.
        assert_eq!(height(2, cx), gap);
        assert_eq!(height(3, cx), gap);
        click(cx, "fold:Variant B");
        assert!(height(2, cx) > gap, "the bar did not open the fold");
        view.update(cx, |view, cx| {
            view.set_text(format!("A line above.\n\n{SAMPLE}").into(), cx)
        });
        // The added line is the new first block, so the fold sits one lower.
        assert!(
            height(3, cx) > gap,
            "an edit above closed a fold the user opened"
        );
        assert_eq!(height(5, cx), gap, "the closing tag showed itself");
    }

    /// The app's search chord is bound to the same keys as this view's own
    /// `Find` on macOS. With both in the keymap, and the keyboard in the tab,
    /// the tab still gets its bar: the chord must not be spent searching a
    /// terminal that is not on screen.
    #[gpui::test]
    fn the_app_search_chord_does_not_shadow_the_preview(cx: &mut gpui::TestAppContext) {
        let text = "# Alpha\n\nalpha beta\n";
        let disk = Disk::new(text);
        // As `main` does, before the file-view extension installs its own.
        cx.update(|cx| {
            gpui_component::init(cx);
            crate::paging::init(cx);
            init(cx);
            cx.bind_keys([gpui::KeyBinding::new(
                crate::platform::keys::SEARCH_TERMINAL,
                crate::SearchTerminal,
                Some("!Input"),
            )]);
        });
        let (view, cx) = open(text, &disk, cx);
        cx.update(|window, cx| window.focus(&view.read(cx).focus_handle(cx), cx));
        cx.simulate_keystrokes(crate::platform::keys::FIND);
        cx.run_until_parked();
        let bar = view.read_with(cx, |view, _| view.find.is_some());
        assert!(bar, "the app's search chord took the key from the tab");
    }

    /// The preview stays where it was scrolled to as its text changes, even
    /// when the change adds a block, after which it would start over at
    /// the top.
    #[gpui::test]
    fn the_preview_keeps_its_place_as_the_text_changes(cx: &mut gpui::TestAppContext) {
        let text: String = (1..=500).map(|n| format!("Line {n}\n\n")).collect();
        let disk = Disk::new(&text);
        let (view, cx) = open(&text, &disk, cx);
        cx.update(|window, cx| window.focus(&view.read(cx).focus_handle(cx), cx));
        cx.simulate_keystrokes("pagedown pagedown");
        cx.run_until_parked();
        let list = view.read_with(cx, |view, cx| view.state.read(cx).list_state().clone());
        let top = list.logical_scroll_top().item_ix;
        assert!(top > 0, "never scrolled");
        view.update(cx, |view, cx| {
            view.set_text(format!("Line 0\n\n{text}").into(), cx)
        });
        cx.run_until_parked();
        assert_eq!(list.logical_scroll_top().item_ix, top);
    }

    /// An agent about to edit a file the user has unsaved edits of waits
    /// for the user, asked in the file's tab: stopped, let through, or let
    /// through once the user's edits are saved. Without edits it goes
    /// ahead at once.
    #[gpui::test]
    fn an_agent_editing_a_file_with_unsaved_edits_waits_for_the_user(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::super::{BeforeEdit, Content, FileTools, Loaded, BEFORE_EDIT};
        use crate::mcp::protocol::AppMessage;
        use crate::mcp::tests::{record, Fixture};
        use serde_json::{json, Value};
        let (fixture, cx) = Fixture::new(vec![record("a")], cx);
        let tools = FileTools {
            host: crate::extension::Host::new(fixture.workspace.downgrade()),
            mcp: fixture.mcp.clone(),
            owned: Default::default(),
            texts: Default::default(),
            window: Default::default(),
        };
        let asks = Rc::new(BeforeEdit {
            tools: tools.clone_handles(),
        });
        cx.update(|_, cx| fixture.mcp.register_internal(BEFORE_EDIT, asks, cx));
        let server = fixture.connect(1, "a", "t-a", cx);
        let shown = Loaded {
            path: "/w/a.md".into(),
            content: Content::Markdown(file("a")),
        };
        let agent = "a".to_string();
        cx.update(|window, cx| tools.show(shown, None, &agent, window, cx))
            .expect("shown");
        let view = (tools.texts.borrow().values().next())
            .and_then(|view| view.upgrade())
            .expect("a text view");
        // What the server is sent besides answers: the file to watch, and
        // the save asked for.
        let next = |cx: &mut gpui::VisualTestContext| loop {
            cx.run_until_parked();
            match server.try_recv() {
                Ok(AppMessage::Watch { paths }) => assert_eq!(paths, ["/w/a.md"]),
                Ok(other) => return Some(other),
                Err(_) => return None,
            }
        };
        let ask = |id: u64, cx: &mut gpui::VisualTestContext| {
            fixture.call(1, id, BEFORE_EDIT, json!({ "path": "/w/a.md" }), cx);
            match next(cx) {
                Some(AppMessage::Response {
                    id: answered,
                    result,
                    ..
                }) => {
                    assert_eq!(answered, id);
                    result
                }
                Some(other) => panic!("not an answer: {other:?}"),
                None => None,
            }
        };
        assert_eq!(ask(1, cx), Some(json!({ "allow": true })));

        view.update(cx, |view, cx| view.set_text("mine".into(), cx));
        assert_eq!(ask(2, cx), None, "went ahead over the user's edits");
        view.update(cx, |view, cx| view.stop_edit(cx));
        let Some(AppMessage::Response {
            result: Some(stopped),
            ..
        }) = next(cx)
        else {
            panic!("not answered");
        };
        assert_eq!(stopped["allow"], false);
        assert!(
            stopped["reason"]
                .as_str()
                .is_some_and(|why| why.contains("asked you not to")),
            "{stopped}"
        );

        assert_eq!(ask(3, cx), None);
        view.update(cx, |view, cx| view.answer_asks(true, None, cx));
        let Some(AppMessage::Response { result, .. }) = next(cx) else {
            panic!("not answered");
        };
        assert_eq!(
            result,
            Some(json!({ "allow": true, "reason": Value::Null }))
        );

        assert_eq!(ask(4, cx), None);
        cx.update(|window, cx| view.update(cx, |view, cx| view.save_first(window, cx)));
        let Some(AppMessage::FileRequest {
            id,
            op: FileOp::Write { .. },
        }) = next(cx)
        else {
            panic!("not saved first");
        };
        assert!(
            view.read_with(cx, |view, _| view.asking.is_some()),
            "let through unsaved"
        );
        fixture.answer_file(1, id, FileOutcome::Written, cx);
        let Some(AppMessage::Response { result, .. }) = next(cx) else {
            panic!("not answered once saved");
        };
        assert_eq!(result.expect("a result")["allow"], true);
    }

    /// A change on disk is shown at once, unless the user has edits, who
    /// then picks.
    #[gpui::test]
    fn a_change_on_disk_is_shown_or_put_to_the_user(cx: &mut gpui::TestAppContext) {
        let disk = Disk::new("a");
        let (view, cx) = open("a", &disk, cx);
        let changed = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| view.update(cx, |view, cx| view.changed_on_disk(window, cx)));
            cx.run_until_parked();
        };
        disk.set("b");
        changed(cx);
        view.read_with(cx, |view, _| {
            assert_eq!(view.text.as_ref(), "b");
            assert_eq!(view.status, Status::Idle);
        });
        view.update(cx, |view, cx| view.set_text("mine".into(), cx));
        disk.set("c");
        changed(cx);
        view.read_with(cx, |view, _| {
            assert_eq!(view.text.as_ref(), "mine");
            assert_eq!(view.status, Status::Conflict(Theirs::Text(file("c"))));
        });
    }

    /// Shown again by the agent, or reloaded: the file replaces what is
    /// shown, unless the user has edits, who then picks.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn a_file_coming_back_changed_waits_on_the_users_edits(cx: &mut gpui::TestAppContext) {
        let disk = Disk::new("a");
        let (view, cx) = open("a", &disk, cx);
        disk.set("b");
        click(cx, "markdown-reload");
        view.read_with(cx, |view, _| {
            assert_eq!(view.text.as_ref(), "b");
            assert_eq!(view.base, Some(b64("b")));
        });
        click(cx, "markdown-edit");
        edit(&view, "mine", cx);
        cx.update(|window, cx| view.update(cx, |view, cx| view.shown_again(file("c"), window, cx)));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.text.as_ref(), "mine", "the user's edits were dropped");
            assert_eq!(view.status, Status::Conflict(Theirs::Text(file("c"))));
        });
    }
}
