//! The tab a text file is shown and edited in. Markdown is rendered the way
//! messages are, scrolled, and selectable, a selection copied as its
//! source; the user can edit it beside a live preview. Any other text is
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
    /// The bar over this tab, while a search is open.
    find: Option<FindBar>,
    /// What that search found, in both panes.
    matches: Matches,
    /// Mirrors the editor's own search into the preview.
    _search: Option<Subscription>,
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

struct FindBar {
    input: Entity<InputState>,
    _input: Subscription,
}

/// Where a search of this tab's text stands: every match, and the one the tab
/// is on. Both panes read it, and it is written by whichever was asked — this
/// view's bar, or the editor's own panel, which takes the search key whenever
/// the editor has the keyboard.
#[derive(Default)]
struct Matches {
    /// Each match, in order: where it shows in the preview's rendered text, or
    /// `None` for one the preview does not draw — text in markup, while the tab
    /// edits — which keeps its place in the count so the two panes are never on
    /// different matches.
    found: Vec<Option<Range<usize>>>,
    /// The match the tab is on, into `found`.
    current: usize,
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
            matches: Matches::default(),
            _search: None,
            keep_scroll: Rc::default(),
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

    /// Put a find bar over both panes of a Markdown tab: while it edits, the
    /// editor's buffer holds the matches and shows them in its own pane, and
    /// the preview is given the same ones where it draws them.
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
            let focus = find.input.focus_handle(cx);
            window.focus(&focus, cx);
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find in the document"));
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
        window.focus(&input.focus_handle(cx), cx);
        self.find = Some(FindBar {
            input,
            _input: subscription,
        });
        cx.notify();
        if self.editing {
            // The editor may still be searching what was asked of it before:
            // say where that stands, rather than showing an empty list.
            self.search(true, cx);
        }
    }

    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find = None;
        self.matches = Matches::default();
        self.state
            .update(cx, |state, cx| state.clear_range_highlights(cx));
        // The editor's highlights are ours to clear as well: it has no bar of
        // its own showing here to close.
        if let Some(editor) = &self.editor {
            editor.update(cx, |editor, cx| editor.close_search(cx));
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Find the query again, and go to the match nearest to the one gone to
    /// before when `go`.
    fn search(&mut self, go: bool, cx: &mut Context<Self>) {
        let Some(query) = self.find_and_query(cx) else {
            return;
        };
        if self.editing {
            let Some(editor) = self.editor.clone() else {
                return;
            };
            // The buffer the user edits is what the matches are of: the editor
            // finds them and highlights its own pane, and the preview is given
            // the same list.
            editor.update(cx, |editor, cx| editor.set_search_query(query, true, cx));
            self.align(go, cx);
            return;
        }
        let rendered = self.state.read(cx).rendered_text();
        let found: Vec<_> = crate::text::occurrences(rendered.as_str(), &query, false)
            .into_iter()
            .take(MOST_FOUND)
            .map(Some)
            .collect();
        self.matches.current = self.matches.current.min(found.len().saturating_sub(1));
        self.matches.found = found;
        self.mark(go, cx);
    }

    /// Where the editor's search stands, put in the preview: the same matches,
    /// in the same order, on the same one. Nothing is asked again, so the two
    /// panes cannot drift apart as the text changes.
    fn align(&mut self, go: bool, cx: &mut Context<Self>) {
        let mapped = match &self.editor {
            Some(editor) => {
                let (matched, current) = {
                    let read = editor.read(cx);
                    let matcher = &read.search_session().matcher;
                    (matcher.matched_ranges().to_vec(), matcher.current())
                };
                let rendered = self.state.read(cx).rendered_text();
                let found = matched
                    .into_iter()
                    .take(MOST_FOUND)
                    .map(|range| rendered.range_for_source(range))
                    .collect::<Vec<_>>();
                Some((found, current))
            }
            None => None,
        };
        let Some((found, current)) = mapped else {
            return;
        };
        self.matches.current = current
            .unwrap_or(self.matches.current)
            .min(found.len().saturating_sub(1));
        self.matches.found = found;
        self.mark(go, cx);
    }

    /// On to the next match, or back to the previous one.
    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.editing {
            // The matches are the editor's: it moves on and scrolls its own
            // pane, and the preview is put on the same match.
            if let Some(editor) = self.editor.clone() {
                editor.update(cx, |editor, cx| {
                    if forward {
                        editor.next_search_match(cx)
                    } else {
                        editor.previous_search_match(cx)
                    }
                });
            }
            self.align(true, cx);
            return;
        }
        let count = self.matches.found.len();
        if count == 0 {
            return;
        }
        self.matches.current = if forward {
            (self.matches.current + 1) % count
        } else {
            (self.matches.current + count - 1) % count
        };
        self.mark(true, cx);
    }

    /// Highlight what was found in the preview, the current match more
    /// strongly, and scroll to that one when `go`.
    fn mark(&mut self, go: bool, cx: &mut Context<Self>) {
        let matches = &self.matches;
        let current = matches.found.get(matches.current).cloned().flatten();
        let drawn: Vec<_> = matches.found.iter().flatten().cloned().collect();
        // Which of what is drawn the current match is: a match with no box in
        // the preview is counted out of that list, not skipped in it.
        let rank = matches.found[..matches.current.min(drawn.len())]
            .iter()
            .filter(|range| range.is_some())
            .count();
        let highlights: Vec<_> = drawn
            .iter()
            .enumerate()
            .map(|(at, range)| {
                let color = if at == rank {
                    theme::accent().alpha(0.45)
                } else {
                    theme::warn().alpha(0.3)
                };
                RangeHighlight::new(range.clone(), color)
            })
            .collect();
        self.state.update(cx, |state, cx| {
            let _ = state.set_range_highlights(highlights, cx);
            if let Some(current) = current.filter(|_| go) {
                let _ = state.reveal_range(current, cx);
            }
        });
        cx.notify();
    }

    fn find_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let find = self.find.as_ref()?;
        let typed = !find.input.read(cx).value().is_empty();
        let count = match self.matches.found.len() {
            0 if typed => "No matches".to_string(),
            0 => String::new(),
            n => format!("{} of {n}", self.matches.current + 1),
        };
        let step = |id: &'static str, glyph: &'static str, forward: bool| {
            ui::button(id)
                .debug_selector(move || id.into())
                .text_xs()
                .child(glyph)
                .on_click(cx.listener(move |this, _, _, cx| this.step(forward, cx)))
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
                        .text_color(if typed && self.matches.found.is_empty() {
                            theme::error()
                        } else {
                            theme::fg_dim()
                        })
                        .child(count),
                )
                .child(
                    ui::button("find-close")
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
        } else {
            window.focus(&self.focus, cx);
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
                .line_number(!markdown);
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
        // Whatever the editor's search does, the preview shows the same: it is
        // the buffer that is matched, and it has the keyboard more often than
        // this view's bar does.
        self._search = Some(cx.observe(&editor, |this, _, cx| {
            if this.searching_in_editor(cx) {
                this.align(false, cx);
            } else if this.find.is_none() && !this.matches.found.is_empty() {
                // The editor's panel was closed, or its query emptied: what the
                // preview was showing goes with it.
                this.matches = Matches::default();
                this.state
                    .update(cx, |state, cx| state.clear_range_highlights(cx));
                cx.notify();
            }
        }));
        self.editor = Some(editor.clone());
        editor
    }

    /// Whether the editor is searching, by its own panel or by this view's bar:
    /// a query, and one of the two showing it.
    fn searching_in_editor(&self, cx: &mut Context<Self>) -> bool {
        let Some(editor) = &self.editor else {
            return false;
        };
        let read = editor.read(cx);
        let session = read.search_session();
        (!session.query.is_empty() && session.open) || self.find_and_query(cx).is_some()
    }

    /// What this view's own bar holds, as a query to search for, if it is open.
    fn find_and_query(&self, cx: &mut Context<Self>) -> Option<String> {
        let find = &self.find;
        find.as_ref()
            .map(|find| find.input.read(cx).value().to_string())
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
                .when(self.markdown, |side| {
                    side.w_1_2().border_r_1().border_color(theme::border())
                })
                .when(!self.markdown, |whole| whole.flex_1().min_w_0())
                .child(Editor::new(&editor).size_full().text_sm())
        });
        let preview = self.markdown.then(|| {
            // A file's HTML is shown as the text it is written as. Set
            // before `inert` adds its plugins to the extensions.
            let view = TextView::new(&self.state)
                .markdown_extensions(MarkdownExtensions::default().raw_html(false));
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
                    .map(|_| (view.matches.found.clone(), view.matches.current))
            })
        };
        assert_eq!(found(cx), Some((vec![Some(0..5), Some(6..11)], 0)));
        cx.simulate_keystrokes("enter");
        assert_eq!(found(cx).map(|(_, current)| current), Some(1));
        cx.simulate_keystrokes("escape");
        assert_eq!(found(cx), None);
    }

    /// In the Edit split, one bar searches both panes: the editor's buffer
    /// holds the matches, the preview shows the same ones where it draws them,
    /// and stepping moves both together.
    #[gpui::test]
    fn the_split_searches_both_panes_at_once(cx: &mut gpui::TestAppContext) {
        let text = "# Alpha\n\nalpha **beta** alpha\n";
        let disk = Disk::new(text);
        let (view, cx) = open(text, &disk, cx);
        // Edit, which puts the editor beside the preview.
        click(cx, "markdown-edit");
        cx.update(|window, cx| window.focus(&view.read(cx).focus_handle(cx), cx));
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-f"
        } else {
            "ctrl-f"
        });
        cx.simulate_input("alpha");
        cx.run_until_parked();

        let (found, current, in_editor) = view.read_with(cx, |view, cx| {
            let editor = view.editor.as_ref().expect("editing");
            (
                view.matches.found.clone(),
                view.matches.current,
                editor.read(cx).search_session().matcher.len(),
            )
        });
        // "Alpha" in the heading, where it is drawn, and "alpha" twice in the
        // paragraph: the same three the editor found.
        assert_eq!(found.len(), 3, "{found:?}");
        assert_eq!(in_editor, 3, "the editor was not asked to search");
        assert_eq!(current, 0);
        let drawn = found.iter().filter(|range| range.is_some()).count();
        assert_eq!(drawn, 3, "every one of them is body text: {found:?}");

        // Stepping goes to the next match in both panes at once.
        cx.simulate_keystrokes("enter");
        let (current, in_editor) = view.read_with(cx, |view, cx| {
            view.find.as_ref().expect("the bar is open");
            (
                view.matches.current,
                view.editor
                    .as_ref()
                    .expect("editing")
                    .read(cx)
                    .search_session()
                    .matcher
                    .current(),
            )
        });
        assert_eq!(current, 1, "the preview did not follow");
        assert_eq!(in_editor, Some(1), "the editor is on another match");
    }

    /// With the keyboard in the editor, the search key is the editor's and
    /// opens its own panel: the preview shows the same matches without a second
    /// bar, since it is the buffer that is searched.
    #[gpui::test]
    fn the_editors_own_search_shows_in_the_preview(cx: &mut gpui::TestAppContext) {
        let text = "# Alpha\n\nalpha beta alpha\n";
        let disk = Disk::new(text);
        let (view, cx) = open(text, &disk, cx);
        click(cx, "markdown-edit");
        let editor = view.read_with(cx, |view, _| view.editor.clone().expect("editing"));
        cx.update(|window, cx| window.focus(&editor.read(cx).focus_handle(cx), cx));
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-f"
        } else {
            "ctrl-f"
        });
        cx.simulate_input("alpha");
        cx.run_until_parked();

        view.read_with(cx, |view, cx| {
            let session = editor.read(cx).search_session();
            assert_eq!(session.query, "alpha", "the editor was not searched");
            assert_eq!(view.matches.found.len(), session.matcher.len());
            assert_eq!(session.matcher.len(), 3, "{:?}", view.matches.found);
            assert!(view.find.is_none(), "a second bar opened over the tab");
        });

        // Closing the editor's search leaves nothing highlighted in the preview.
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| editor.close_search(cx));
            window.focus(&view.read(cx).focus_handle(cx), cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.matches.found.is_empty(), "{:?}", view.matches.found);
        });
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
