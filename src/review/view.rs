//! The Review tab: what the agent changed, the comments on it, and Send.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    div, point, px, rems, size, AnyElement, App, AppContext as _, Bounds, ClickEvent,
    ClipboardItem, Context, Div, Entity, FocusHandle, Focusable as _, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseDownEvent, ParentElement as _, Pixels,
    Render, ScrollHandle, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _,
    Subscription, WeakEntity, Window,
};
use gpui_component::button::Button;
use gpui_component::diff::{
    Diff, DiffAnnotation, DiffChangeIndicator, DiffEvent, DiffFile, DiffFileStatus,
    DiffGutterMarker, DiffHunkSeparator, DiffLinePosition, DiffLineRange, DiffMode, DiffSide,
    DiffSpanHighlight, DiffState,
};
use gpui_component::input::{
    Editor as CodeEditor, EditorState, InputEvent, InputState, TextareaState,
};
use gpui_component::list::ListItem;
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::radio::Radio;
use gpui_component::resizable::{h_resizable, resizable_panel, ResizableState};
use gpui_component::scroll::{Scrollbar, ScrollbarAxis, ScrollbarMode};
use gpui_component::select::{Select, SelectDelegate, SelectEvent, SelectItem, SelectState};
use gpui_component::tab::TabBar;
use gpui_component::tree::{tree, TreeEvent, TreeState};
use gpui_component::ActiveTheme as _;
use gpui_component::IndexPath;
use gpui_component::Sizable as _;
use std::ops::Not as _;

use super::agent::{AgentReview, Asked, Shown};
use super::anchor::{Anchor, Outdated};
use super::diff::FileChange;
use super::file_tree;
use super::message::{compared_from, suggestion_hunk, utc};
use super::repo::Base;
use super::revert::{self, What};
use super::store::{
    Asking, By, Message, Point, Removed, Review, ReviewId, Side, Target, Thread, ThreadId, Verdict,
    View,
};
use crate::extension::TabLabel;
use crate::mcp::Mcp;
use crate::paging::{PageDown, PageUp, Paged as _};
use crate::text::occurrences;
use crate::ui::button;
use crate::{theme, thread, ui};

gpui::actions!(review, [FindInDiff, FindInConversation, CopyMarked]);

/// The comparison page, where [`FindInDiff`] is bound.
pub const COMPARE_CONTEXT: &str = "ReviewCompare";
/// The Conversation page, where [`FindInConversation`] is bound.
pub const CONVERSATION_CONTEXT: &str = "ReviewConversation";
/// The tab as a whole, wherever its keyboard is: what the copy key of a
/// marked piece of the diff is heard on.
pub const REVIEW_CONTEXT: &str = "ReviewTab";

/// Lines a fold's arrows unfold at a time.
const UNFOLD: usize = 10;

pub struct ReviewTab {
    review: Entity<AgentReview>,
    mcp: Mcp,
    diff: Entity<DiffState>,
    /// The version of what is shown that the diff holds.
    shown_version: u64,
    parse_error: Option<String>,
    /// The patch the diff holds, the files it shows in full, and the
    /// changed files shown whole: it is given its files again only when
    /// these change, which would lose its scroll and what was unfolded.
    patch: Option<(String, Vec<(String, String)>, BTreeSet<String>)>,
    /// The file to scroll to once the diff has it: one just added.
    go_to: Option<SharedString>,
    /// The line last under the pointer: about where the user is reading,
    /// returned to when new code is shown.
    reading: Option<DiffLinePosition>,
    /// The lines last marked by dragging numbers: pressing a + clears the
    /// mark before its own click lands, so what the button hands over can
    /// be just the line it stands on. This says what was really marked.
    marked: Option<DiffLineRange>,
    split: bool,
    /// Which of the tab's pages is shown.
    page: Page,
    /// Where the pages other than the comparison are scrolled to. An
    /// element keeps that only while it is drawn, so without these going
    /// to another tab or page and back would start them at the top again.
    conversation_scroll: ScrollHandle,
    past_scroll: ScrollHandle,
    submit_scroll: ScrollHandle,
    /// The thread last written in on another page: the Conversation page,
    /// drawn next, is held with its end at the bottom.
    written_in: Option<ThreadId>,
    /// What the Conversation page is held at, while `aim` holds it.
    held: Option<HeldAt>,
    aim: Option<Aim>,
    /// The messages' text, parsed, so a page is as tall as it was when
    /// its tab is shown again, and stays where it was scrolled to.
    texts: thread::Texts,
    /// Held by those pages, rather than by anything on them, once clicked
    /// where nothing else takes the keyboard.
    page_focus: FocusHandle,
    /// Held by the whole tab, where harmonium puts the keyboard as it shows
    /// it: the search key opens the comparison's bar from there too.
    pub(super) focus: FocusHandle,
    /// What had focus as a press on a page began: a press that leaves it
    /// there landed on nothing that takes focus, and gives it to the page.
    focus_at_press: Option<FocusHandle>,
    /// The review being submitted: the message on it as a whole, and what
    /// it decides.
    summary: Entity<TextareaState>,
    verdict: Verdict,
    /// How many reviews there were when one was submitted, until it is
    /// recorded: then the page goes back to the comparison.
    submitted: Option<usize>,
    clear_summary: bool,
    /// Past reviews folded or unfolded by hand; the rest follow
    /// [`Self::folded`]'s default.
    folds: HashMap<ReviewId, bool>,
    /// The two ends of the comparison. From picks the base as well: one
    /// of its choices is to compare from a base, and which.
    from: Entity<FromSelect>,
    to: Entity<PointSelect>,
    /// What the boxes offer and show, as last set: they are set again only
    /// when the review changes them.
    offered: Option<(FromList, Vec<PointOption>, View)>,
    /// The files beside the diff: its filter narrows the diff to the files
    /// whose path has what it holds in it.
    compare_files: FileSidebar,
    /// The files beside the Conversation page: its filter narrows the
    /// threads to those on a file whose path has what it holds in it.
    conversation_files: FileSidebar,
    /// Every file the diff has, before the filter.
    files: Vec<DiffFile>,
    /// Finding text in the diff, from a bar over it while it is open.
    search: Entity<InputState>,
    searching: bool,
    match_case: bool,
    /// What the bar found in the files the diff shows.
    matches: Matches,
    /// The searches in the files' titles, each of its own file, by path.
    in_file: HashMap<SharedString, FileSearch>,
    /// The old line each unchanged line of the new code is, by file: split,
    /// such a line is drawn on both sides, and so is what is found in it.
    twins: HashMap<SharedString, HashMap<usize, usize>>,
    editor: Option<Editor>,
    /// Each open thread's reply, always there under it, by thread.
    replies: HashMap<ThreadId, Editor>,
    /// The diffs drawn inside cards, by thread and kind, with the text each
    /// was made from.
    snippets: HashMap<(ThreadId, String), (String, Snippet)>,
    /// The Deleted sections unfolded: under Conversation (`None`), and in
    /// each past review. They are folded until unfolded by hand.
    deleted_open: HashSet<Option<ReviewId>>,
    /// The notes closed, by their text: one comes back when what it says
    /// changes.
    closed_notes: HashSet<SharedString>,
    /// Threads folded or unfolded by hand; the rest are folded when
    /// resolved.
    thread_folds: HashMap<SharedString, bool>,
    /// Messages folded to the line naming who said them, by thread and
    /// where in it.
    message_folds: HashSet<(ThreadId, usize)>,
    /// Finding text in the messages under Conversation.
    in_conversation: ConversationFind,
    /// Why a file could not be opened in a tab, by path, until it is
    /// opened again.
    open_errors: HashMap<SharedString, String>,
    /// The revert the bar over the diff is asking to be sure of: what it
    /// writes, and the words naming it. It is asked because it changes the
    /// agent's files, not just the review.
    reverting: Option<(What, String)>,
    _subscriptions: Vec<Subscription>,
}

/// Which page a [`FileSidebar`] is beside.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Beside {
    /// The diff's files; a file clicked is scrolled to.
    Compare,
    /// The files threads are on; a file clicked filters the threads to it.
    Conversation,
}

/// Files listed beside a page as a tree of their directories, with a
/// field narrowing them and a footer hiding them.
struct FileSidebar {
    filter: Entity<InputState>,
    /// The files the filter lets through, by directory.
    tree: Entity<TreeState>,
    /// The tree's files by directory, and what it was made from: the files
    /// listed, and every file when all are listed.
    index: file_tree::Index,
    source: (Vec<SharedString>, Option<std::sync::Arc<[String]>>),
    /// The tree's directories opened or closed by hand, by id, kept as its
    /// files change; the rest are open when a file listed is in them.
    opened_dirs: HashMap<SharedString, bool>,
    /// The tree lists every file of the code compared to, not only those
    /// listed.
    all_files: bool,
    /// Whether the tree is shown, and how wide.
    shown: bool,
    panel: Entity<ResizableState>,
}

impl FileSidebar {
    fn new(
        side: Beside,
        window: &mut Window,
        cx: &mut Context<ReviewTab>,
    ) -> (Self, Vec<Subscription>) {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter files…"));
        let tree = cx.new(|cx| TreeState::new(cx));
        let subscriptions = vec![
            cx.subscribe(&filter, move |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.filtered(side, cx);
                    cx.notify();
                }
            }),
            cx.subscribe(&tree, move |this, _, event: &TreeEvent, cx| match event {
                TreeEvent::Collapsed(id) => {
                    this.sidebar_mut(side).opened_dirs.insert(id.clone(), false);
                }
                // What is in it is made now.
                TreeEvent::Expanded(id) => {
                    this.sidebar_mut(side).opened_dirs.insert(id.clone(), true);
                    this.show_tree_files(side, cx);
                }
            }),
        ];
        let sidebar = Self {
            filter,
            tree,
            index: file_tree::Index::default(),
            source: (Vec::new(), None),
            opened_dirs: HashMap::new(),
            all_files: false,
            shown: true,
            panel: cx.new(|_| ResizableState::default()),
        };
        (sidebar, subscriptions)
    }

    /// What the filter holds, in lower case: nothing while the tree it sits
    /// in is hidden, so nothing stays filtered out of sight.
    fn filter_text(&self, cx: &App) -> String {
        if self.shown {
            ui::text(&self.filter, cx).to_lowercase()
        } else {
            String::new()
        }
    }

    /// Give the tree the files `listed`, and every other file of `all`
    /// when all files are listed; in its open directories, those the
    /// filter lets through. The selected row stays selected.
    fn set_files(
        &mut self,
        listed: Vec<SharedString>,
        all: Option<std::sync::Arc<[String]>>,
        cx: &mut App,
    ) {
        let source = (listed, all.filter(|_| self.all_files));
        let same = source.0 == self.source.0
            && match (&source.1, &self.source.1) {
                (Some(new), Some(old)) => std::sync::Arc::ptr_eq(new, old),
                (None, None) => true,
                _ => false,
            };
        if !same {
            let listed: HashSet<&str> = source.0.iter().map(|p| p.as_ref()).collect();
            let others = source
                .1
                .iter()
                .flat_map(|all| all.iter())
                .map(String::as_str)
                .filter(|path| !listed.contains(path))
                .map(|path| (path, false));
            self.index =
                file_tree::Index::new(listed.iter().map(|path| (*path, true)).chain(others));
            self.source = source;
        }
        let filter = self.filter_text(cx);
        let passes = |path: &str| path.to_lowercase().contains(&filter);
        let filter = (!filter.is_empty()).then_some(&passes as &dyn Fn(&str) -> bool);
        let items = self.index.items(&self.opened_dirs, filter);
        self.tree.update(cx, |tree, cx| {
            let selected = tree.selected_item().map(|item| item.id.clone());
            tree.set_items(items, cx);
            if let Some(ix) = selected.and_then(|id| tree.index_of(&id)) {
                tree.set_selected_index(Some(ix), cx);
            }
        });
    }
}

/// The search over the Conversation page, in a field always at its top.
struct ConversationFind {
    input: Entity<InputState>,
    match_case: bool,
    matches: Matches<InMessage>,
    /// What going to a match unfolded, folded again when a later one is
    /// elsewhere: a thread's card, with how it was folded by hand before,
    /// and a message. What is folded or unfolded by hand meanwhile is the
    /// user's, and left be.
    unfolded_thread: Option<(SharedString, Option<bool>)>,
    unfolded_message: Option<(ThreadId, usize)>,
}

/// The tab's pages: the comparison, with the drafts written on it, and
/// the reviews sent so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Compare,
    /// Every thread, open or resolved.
    Conversation,
    Past,
    /// The review about to be sent: its message, its verdict, its comments.
    Submit,
}

/// A comment being written.
struct Editor {
    what: Writing,
    input: Entity<TextareaState>,
    /// The lines it is on, as they are, where code can be suggested in
    /// their place, and the file's language.
    code: Option<(String, &'static str)>,
    /// The code suggested, once asked for.
    suggestion: Option<Entity<EditorState>>,
    /// What waits to be confirmed: something written is lost by it.
    confirming: Option<Confirm>,
    _submit: Subscription,
}

impl Editor {
    fn parts(&self, cx: &App) -> EditorParts {
        EditorParts {
            what: self.what.clone(),
            input: self.input.clone(),
            suggestion: self.suggestion.clone(),
            suggestion_rows: self
                .suggestion
                .as_ref()
                .map_or(0, |code| code.read(cx).value().lines().count()),
            suggestible: self.code.is_some(),
            confirming: self.confirming,
        }
    }
}

/// What the editor asks before doing, since it loses what was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Confirm {
    /// Cancel, with something written.
    Discard,
    /// No suggestion, with the code changed.
    DropSuggestion,
}

/// Which editor: the one opened to start a thread or edit a draft, or a
/// thread's reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Which {
    Opened,
    Reply(ThreadId),
}

#[derive(Clone, Debug, PartialEq)]
enum Writing {
    /// Where a new thread starts.
    New { target: Target, place: Place },
    /// In this thread, in the reply under it.
    Reply(ThreadId),
    /// This draft of this thread, again.
    Edit(ThreadId, usize),
}

/// Where in the tab something is shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// Under this line of the diff.
    Line(DiffLinePosition),
    /// Under this file's header.
    File(SharedString),
    /// In the panel above the diff.
    Panel,
}

impl Writing {
    fn which(&self) -> Which {
        match self {
            Writing::Reply(id) => Which::Reply(*id),
            _ => Which::Opened,
        }
    }
}

impl ReviewTab {
    pub fn new(
        review: Entity<AgentReview>,
        mcp: Mcp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // The patch has more around each change than the three lines shown:
        // the rest is folded, for the user to unfold a few lines at a time.
        let diff = cx.new(|cx| {
            DiffState::new(Vec::<DiffFile>::new(), cx)
                .with_context_lines(Some(super::diff::CONTEXT as usize))
                .with_expansion_lines(UNFOLD)
        });
        let summary = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("What to say about the change as a whole…")
                .auto_grow(3, 16)
                .soft_wrap(true)
        });
        let mut subscriptions = vec![cx.observe(&review, |this, review, cx| {
            this.sync(cx);
            this.find_in_conversation(false, cx);
            // A submitted review recorded: back to the comparison, with a
            // fresh message for the next one.
            let recorded = review
                .read(cx)
                .review
                .as_ref()
                .map_or(0, |r| r.reviews.len());
            if this.submitted.is_some_and(|before| recorded > before) {
                this.submitted = None;
                this.page = Page::Compare;
                this.clear_summary = true;
            } else if this.submitted.is_some() && !review.read(cx).sending {
                // It failed; the page says why.
                this.submitted = None;
            }
            cx.notify();
        })];
        let (compare_files, subscribed) = FileSidebar::new(Beside::Compare, window, cx);
        subscriptions.extend(subscribed);
        let (conversation_files, subscribed) = FileSidebar::new(Beside::Conversation, window, cx);
        subscriptions.extend(subscribed);
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Find in diff…"));
        subscriptions.push(cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
            match event {
                InputEvent::Change => this.find(true, cx),
                InputEvent::PressEnter { shift, .. } => this.go_to_found(!shift, cx),
                _ => return,
            }
            cx.notify();
        }));
        let in_conversation =
            cx.new(|cx| InputState::new(window, cx).placeholder("Find in conversation…"));
        subscriptions.push(
            cx.subscribe(&in_conversation, |this, _, event: &InputEvent, cx| {
                match event {
                    InputEvent::Change => this.find_in_conversation(true, cx),
                    InputEvent::PressEnter { shift, .. } => this.step_in_conversation(!shift, cx),
                    _ => return,
                }
                cx.notify();
            }),
        );
        // Which threads are drawn depends on which files are collapsed.
        subscriptions.push(cx.subscribe(&diff, |this, _, event: &DiffEvent, cx| {
            match event {
                DiffEvent::FileCollapsed(_) => cx.notify(),
                // The mark the user drew, kept past the press of a +.
                DiffEvent::SelectionStarted(_) => {}
                DiffEvent::SelectionChanged(Some(range)) => {
                    this.marked = Some(range.clone());
                }
                DiffEvent::SelectionChanged(None) => {}
                DiffEvent::SelectionEnded(range) => {
                    this.marked = Some(range.clone());
                }
                // A file left collapsed was not unfolded with the rest.
                DiffEvent::FileExpanded(path) => {
                    if this.unfold(Some(path), cx) {
                        let path = path.clone();
                        this.diff
                            .update(cx, |diff, cx| diff.scroll_to_file(&path, cx));
                    }
                    cx.notify();
                }
                _ => {}
            }
        }));
        let from =
            cx.new(|cx| FromSelect::new(FromList::default(), None, window, cx).searchable(true));
        let to =
            cx.new(|cx| PointSelect::new(PointList::default(), None, window, cx).searchable(true));
        subscriptions.push(
            cx.subscribe(&from, |this, _, event: &SelectEvent<FromList>, cx| {
                let SelectEvent::Confirm(Some(choice)) = event else {
                    return;
                };
                this.review.update(cx, |review, cx| match choice.clone() {
                    Start::Base(base) => {
                        // Measured as its row shows it.
                        let Some(common) = review.review.as_ref().map(|r| shown_common(r, &base))
                        else {
                            return;
                        };
                        review.compare_from_base(base, common, cx);
                    }
                    Start::Point(point) => {
                        let Some(mut view) = review.review.as_ref().map(|r| r.view.clone()) else {
                            return;
                        };
                        view.from = point;
                        // What it is compared to has to come after it.
                        let order =
                            |point: &Point| review.review.as_ref().map_or(0, |r| r.order(point));
                        if order(&view.to) <= order(&view.from) {
                            view.to = Point::Current;
                        }
                        review.set_view(view, cx);
                    }
                });
            }),
        );
        subscriptions.push(
            cx.subscribe(&to, |this, _, event: &SelectEvent<PointList>, cx| {
                let SelectEvent::Confirm(Some(point)) = event else {
                    return;
                };
                let point = point.clone();
                this.review.update(cx, |review, cx| {
                    let Some(mut view) = review.review.as_ref().map(|r| r.view.clone()) else {
                        return;
                    };
                    view.to = point;
                    review.set_view(view, cx);
                });
            }),
        );
        let mut tab = Self {
            review,
            mcp,
            from,
            to,
            offered: None,
            compare_files,
            conversation_files,
            files: Vec::new(),
            search,
            searching: false,
            match_case: false,
            matches: Matches::default(),
            in_file: HashMap::new(),
            twins: HashMap::new(),
            diff,
            shown_version: u64::MAX,
            parse_error: None,
            patch: None,
            go_to: None,
            reading: None,
            marked: None,
            split: false,
            page: Page::Compare,
            conversation_scroll: ScrollHandle::default(),
            past_scroll: ScrollHandle::default(),
            submit_scroll: ScrollHandle::default(),
            written_in: None,
            held: None,
            aim: None,
            texts: thread::Texts::default(),
            page_focus: cx.focus_handle(),
            focus: cx.focus_handle(),
            focus_at_press: None,
            summary,
            verdict: Verdict::RequestChanges,
            submitted: None,
            clear_summary: false,
            folds: HashMap::new(),
            editor: None,
            replies: HashMap::new(),
            snippets: HashMap::new(),
            deleted_open: HashSet::new(),
            thread_folds: HashMap::new(),
            message_folds: HashSet::new(),
            open_errors: HashMap::new(),
            reverting: None,
            in_conversation: ConversationFind {
                input: in_conversation,
                match_case: false,
                matches: Matches::default(),
                unfolded_thread: None,
                unfolded_message: None,
            },
            closed_notes: HashSet::new(),
            _subscriptions: subscriptions,
        };
        tab.sync(cx);
        tab
    }

    /// Take in what the review shows now, if it changed.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let review = self.review.read(cx);
        if review.shown_version == self.shown_version {
            return;
        }
        self.shown_version = review.shown_version;
        self.show_tree_files(Beside::Conversation, cx);
        let review = self.review.read(cx);
        let patch = review
            .shown
            .as_ref()
            .map(|shown| (shown.diff.patch.clone(), shown.in_full.clone()))
            .unwrap_or_default();
        let whole = review
            .review
            .as_ref()
            .map(|review| review.whole_files.clone())
            .unwrap_or_default();
        let patch = (patch.0, patch.1, whole);
        // A comment written, answered or resolved changes what is shown,
        // not the diff: it stays where it is scrolled to. The tree may
        // list other files all the same.
        if self.patch.as_ref() == Some(&patch) {
            self.show_tree_files(Beside::Compare, cx);
            return;
        }
        let mut files = match DiffFile::parse(&patch.0) {
            Ok(files) => {
                self.parse_error = None;
                files
            }
            Err(error) => {
                self.parse_error = Some(format!("cannot show the diff: {}", error.message()));
                Vec::new()
            }
        };
        // A change is numbered in the comparison it was seen in: a different
        // one asks the question again, of what is shown now.
        self.reverting = None;
        files.extend(
            patch
                .1
                .iter()
                .map(|(path, text)| DiffFile::unchanged(path.clone(), text)),
        );
        self.twins = twins(&patch.0, &files);
        self.files = files;
        self.patch = Some(patch);
        self.show_files(cx);
    }

    /// Back to about where the user was reading: the line last under the
    /// pointer if the new code has it, else its file, else the top. The
    /// diff says no more of where it was scrolled to.
    fn return_to_reading(&mut self, cx: &mut Context<Self>) {
        let line = self.reading.clone();
        self.diff.update(cx, |diff, cx| {
            let has_file = |path: &str| diff.files().iter().any(|file| file.path() == path);
            match line {
                Some(line) if diff.has_line(&line) => diff.scroll_to_line(line, cx),
                Some(line) if has_file(line.path()) => diff.scroll_to_file(line.path(), cx),
                _ => {
                    if let Some(first) = diff.files().first().map(|file| file.path().clone()) {
                        diff.scroll_to_file(&first, cx);
                    }
                }
            }
        });
    }

    /// Unfold what the diff must show however it is folded: every line of
    /// the files asked for whole, and the lines threads are on, as a fold
    /// would hide a thread with its line. Only in `only` when given, and
    /// not in a collapsed file: unfolding it would open it. Whether
    /// anything was looked for, which scrolls the diff.
    fn unfold(&mut self, only: Option<&SharedString>, cx: &mut Context<Self>) -> bool {
        let review = self.review.read(cx);
        let (Some(shown), Some(on)) = (&review.shown, &review.review) else {
            return false;
        };
        let diff = self.diff.read(cx);
        let wanted = |path: &SharedString| {
            only.is_none_or(|only| only == path) && !diff.is_file_collapsed(path)
        };
        let mut lines = Vec::new();
        for path in &on.whole_files {
            let Some((path, twins)) = self.twins.get_key_value(path.as_str()) else {
                continue;
            };
            if wanted(path) {
                lines.extend(
                    fold_lines(twins)
                        .map(|line| DiffLinePosition::new(path.clone(), DiffSide::Modified, line)),
                );
            }
        }
        for (_, anchor) in &shown.anchors {
            let (side, path, start, end) = match anchor {
                Anchor::Lines {
                    side,
                    path,
                    start,
                    end,
                } => (*side, path, *start, *end),
                Anchor::Outdated {
                    near: Some(near), ..
                } => (near.side, &near.path, near.line, near.line),
                _ => continue,
            };
            let Some(file) = diff.files().iter().find(|file| names(file, path)) else {
                continue;
            };
            if wanted(file.path()) {
                lines.extend((start..=end).map(|line| {
                    DiffLinePosition::new(file.path().clone(), side_of(side), line as usize)
                }));
            }
        }
        if lines.is_empty() {
            return false;
        }
        // Going to a folded line is what unfolds it from outside the diff.
        self.diff.update(cx, |diff, cx| {
            for line in lines {
                diff.scroll_to_line(line, cx);
            }
        });
        true
    }

    fn sidebar(&self, side: Beside) -> &FileSidebar {
        match side {
            Beside::Compare => &self.compare_files,
            Beside::Conversation => &self.conversation_files,
        }
    }

    fn sidebar_mut(&mut self, side: Beside) -> &mut FileSidebar {
        match side {
            Beside::Compare => &mut self.compare_files,
            Beside::Conversation => &mut self.conversation_files,
        }
    }

    /// What `side`'s filter lets through changed, or whether it is shown.
    fn filtered(&mut self, side: Beside, cx: &mut Context<Self>) {
        match side {
            Beside::Compare => self.show_files(cx),
            Beside::Conversation => {
                self.show_tree_files(side, cx);
                self.find_in_conversation(false, cx);
            }
        }
    }

    /// The Conversation page, its threads filtered to those on `path`.
    fn conversation_of(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.page = Page::Conversation;
        let sidebar = &mut self.conversation_files;
        sidebar.shown = true;
        sidebar.filter.update(cx, |input, cx| {
            input.set_value(path.to_string(), window, cx)
        });
        self.filtered(Beside::Conversation, cx);
        window.focus(&self.page_focus, cx);
        cx.notify();
    }

    /// Give the diff the files the filter lets through, and go back to
    /// where the user was reading in them.
    fn show_files(&mut self, cx: &mut Context<Self>) {
        let filter = self.compare_files.filter_text(cx);
        let files: Vec<DiffFile> = self
            .files
            .iter()
            .filter(|file| passes(file, &filter))
            .cloned()
            .collect();
        self.diff.update(cx, |diff, cx| diff.set_files(files, cx));
        // The mark a + press may still be asked about was of the files
        // shown before this feed; after it, nothing is owed.
        self.marked = None;
        self.unfold(None, cx);
        self.find(false, cx);
        let paths: Vec<SharedString> = self.in_file.keys().cloned().collect();
        for path in paths {
            self.find_in_file(&path, false, cx);
        }
        self.show_tree_files(Beside::Compare, cx);
        match self.go_to.clone() {
            Some(path) if self.diff.read(cx).files().iter().any(|f| *f.path() == path) => {
                self.go_to = None;
                self.diff
                    .update(cx, |diff, cx| diff.scroll_to_file(&path, cx));
            }
            _ => self.return_to_reading(cx),
        }
    }

    /// Open the search bar, or with it open take the keyboard back to it,
    /// with what it holds selected so typing replaces it.
    fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.page != Page::Compare {
            return;
        }
        if !self.searching {
            self.searching = true;
            self.find(false, cx);
        }
        window.focus(&self.search.focus_handle(cx), cx);
        window.dispatch_action(Box::new(gpui_component::input::SelectAll), cx);
        cx.notify();
    }

    /// Close the search bar, taking its highlights with it, and give the
    /// keyboard to the diff.
    fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.searching = false;
        self.find(false, cx);
        window.focus(&self.diff.focus_handle(cx), cx);
        cx.notify();
    }

    /// Find what the bar holds in the files the diff shows now. With `go`,
    /// what it holds changed, and the diff goes to what it finds.
    fn find(&mut self, go: bool, cx: &mut Context<Self>) {
        let query = if self.searching {
            ui::text(&self.search, cx)
        } else {
            String::new()
        };
        let found = find_in(self.diff.read(cx).files(), &query, self.match_case);
        let line = self.matches.set(found, go).map(|found| found.position);
        self.go_to_line(line, cx);
    }

    /// Go to the bar's next match, or with `forward` false the one before.
    fn go_to_found(&mut self, forward: bool, cx: &mut Context<Self>) {
        let line = self.matches.step(forward).map(|found| found.position);
        self.go_to_line(line, cx);
    }

    /// Find what the title of the file at `path` holds, in that file alone,
    /// as [`Self::find`] does in them all.
    fn find_in_file(&mut self, path: &SharedString, go: bool, cx: &mut Context<Self>) {
        let Some(search) = self.in_file.get(path) else {
            return;
        };
        let query = ui::text(&search.input, cx);
        let diff = self.diff.read(cx);
        let found = match diff.files().iter().find(|file| file.path() == path) {
            Some(file) => find_in(std::slice::from_ref(file), &query, false),
            None => Vec::new(),
        };
        let line = self
            .in_file
            .get_mut(path)
            .and_then(|search| search.matches.set(found, go))
            .map(|found| found.position);
        self.go_to_line(line, cx);
    }

    /// Show the field in the title of the file at `path`, the keyboard in
    /// it.
    fn open_file_search(
        &mut self,
        path: &SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(search) = self.in_file.get_mut(path) else {
            return;
        };
        search.open = true;
        window.focus(&search.input.focus_handle(cx), cx);
        cx.notify();
    }

    /// Empty the field in the title of the file at `path`, taking its
    /// highlights with it, and show its Find button again.
    fn close_file_search(
        &mut self,
        path: &SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(search) = self.in_file.get_mut(path) else {
            return;
        };
        search.open = false;
        search
            .input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.find_in_file(path, false, cx);
        window.focus(&self.diff.focus_handle(cx), cx);
        cx.notify();
    }

    fn step_in_file(&mut self, path: &SharedString, forward: bool, cx: &mut Context<Self>) {
        let line = self
            .in_file
            .get_mut(path)
            .and_then(|search| search.matches.step(forward))
            .map(|found| found.position);
        self.go_to_line(line, cx);
    }

    /// A search for each file the diff shows that has none yet; those of
    /// files no longer compared are dropped.
    fn file_searches(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let all = &self.files;
        self.in_file
            .retain(|path, _| all.iter().any(|file| file.path() == path));
        let shown: Vec<SharedString> = self
            .diff
            .read(cx)
            .files()
            .iter()
            .map(|file| file.path().clone())
            .filter(|path| !self.in_file.contains_key(path))
            .collect();
        for path in shown {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find in file…"));
            let searched = path.clone();
            let subscription = cx.subscribe(&input, move |this, _, event: &InputEvent, cx| {
                match event {
                    InputEvent::Change => this.find_in_file(&searched, true, cx),
                    InputEvent::PressEnter { shift, .. } => {
                        this.step_in_file(&searched, !shift, cx)
                    }
                    _ => return,
                }
                cx.notify();
            });
            self.in_file.insert(
                path,
                FileSearch {
                    input,
                    open: false,
                    matches: Matches::default(),
                    _subscription: subscription,
                },
            );
        }
    }

    /// The Compare page at the lines `thread` is on, or at its file: see
    /// [`in_comparison`]. A filter hiding the file is cleared.
    fn go_to_thread(&mut self, thread: ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        let review = self.review.read(cx);
        let anchor = review
            .shown
            .iter()
            .flat_map(|shown| &shown.anchors)
            .find(|(id, _)| *id == thread)
            .map(|(_, anchor)| anchor);
        let Some((path, line)) = in_comparison(&self.files, anchor) else {
            return;
        };
        self.page = Page::Compare;
        if !self.diff.read(cx).files().iter().any(|f| *f.path() == path) {
            self.compare_files
                .filter
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.show_files(cx);
        }
        // Read from there on, as if the pointer were on it.
        self.reading = line.clone().or(self.reading.take());
        self.diff.update(cx, |diff, cx| match line {
            Some(line) if diff.has_line(&line) => diff.scroll_to_line(line, cx),
            _ => diff.scroll_to_file(&path, cx),
        });
        cx.notify();
    }

    fn go_to_line(&mut self, line: Option<DiffLinePosition>, cx: &mut Context<Self>) {
        if let Some(line) = line {
            self.diff
                .update(cx, |diff, cx| diff.scroll_to_line(line, cx));
        }
    }

    /// Find what the Conversation page's field holds in its messages. With
    /// `go`, what it holds changed, and the page goes to what it finds.
    fn find_in_conversation(&mut self, go: bool, cx: &mut Context<Self>) {
        let query = ui::text(&self.in_conversation.input, cx);
        let filter = self.conversation_files.filter_text(cx);
        let found = self
            .review
            .read(cx)
            .review
            .as_ref()
            .map(|review| in_messages(review, &query, self.in_conversation.match_case, &filter))
            .unwrap_or_default();
        let at = self.in_conversation.matches.set(found, go);
        self.go_to_message(at.map(|found| found.at), cx);
    }

    fn step_in_conversation(&mut self, forward: bool, cx: &mut Context<Self>) {
        let at = self.in_conversation.matches.step(forward);
        self.go_to_message(at.map(|found| found.at), cx);
    }

    /// Scroll the Conversation page to the match in message `index` of
    /// `thread`, unfolding the thread and the message if they are folded.
    /// What the match gone to before unfolded is folded again, unless this
    /// one is in it too.
    fn go_to_message(&mut self, at: Option<(ThreadId, usize)>, cx: &mut Context<Self>) {
        let Some((thread, index)) = at else {
            return;
        };
        let card = conversation_card(thread);
        let find = &mut self.in_conversation;
        if let Some((was, fold)) = find.unfolded_thread.take_if(|(was, _)| *was != card) {
            match fold {
                Some(folded) => self.thread_folds.insert(was, folded),
                None => self.thread_folds.remove(&was),
            };
        }
        if let Some(was) = find.unfolded_message.take_if(|was| *was != (thread, index)) {
            self.message_folds.insert(was);
        }
        let folded = self
            .review
            .read(cx)
            .review
            .as_ref()
            .and_then(|review| review.thread(thread))
            .is_some_and(|thread| self.folded_thread(&card, thread));
        if folded {
            let before = self.thread_folds.insert(card.clone(), false);
            self.in_conversation.unfolded_thread = Some((card, before));
        }
        if self.message_folds.remove(&(thread, index)) {
            self.in_conversation.unfolded_message = Some((thread, index));
        }
        self.aim_at((thread, index), false, cx);
    }

    /// The oldest of `thread`'s messages the user has not seen, gone to on
    /// the Conversation page, at its bottom; then all of them seen. The
    /// thread and message are unfolded as by hand: a search going on does
    /// not fold them again.
    fn go_to_unseen(&mut self, thread: ThreadId, cx: &mut Context<Self>) {
        let first = self
            .review
            .read(cx)
            .review
            .as_ref()
            .and_then(|review| review.thread(thread))
            .and_then(Thread::first_unseen);
        if let Some(index) = first {
            self.fold_by_hand(conversation_card(thread), false);
            self.in_conversation
                .unfolded_message
                .take_if(|was| *was == (thread, index));
            self.message_folds.remove(&(thread, index));
            self.aim_at((thread, index), true, cx);
        }
        self.review
            .update(cx, |review, cx| review.mark_seen(thread, cx));
    }

    /// Scroll the Conversation page to message `at` once it is laid out,
    /// to its bottom or its top.
    fn aim_at(&mut self, (thread, index): (ThreadId, usize), bottom: bool, cx: &mut Context<Self>) {
        self.held = Some(HeldAt::Message(thread, index));
        self.aim = Some(Aim::new(if bottom { Align::Start } else { Align::Top }));
        cx.notify();
    }

    /// The keyboard to the Conversation page's field, with what it holds
    /// selected so typing replaces it.
    fn focus_conversation_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.in_conversation.input.focus_handle(cx), cx);
        window.dispatch_action(Box::new(gpui_component::input::SelectAll), cx);
    }

    /// The field over the Conversation page that searches its messages.
    fn conversation_find_bar(&self, cx: &mut Context<Self>) -> Div {
        let find = &self.in_conversation;
        let typed = !ui::text(&find.input, cx).is_empty();
        let count = find.matches.count(typed);
        let none = find.matches.found.is_empty();
        div()
            .flex()
            .items_center()
            .gap_2()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    window.focus(&this.page_focus, cx);
                    cx.stop_propagation();
                }
            }))
            .child(div().w_64().child(ui::field(&find.input)))
            .child(match_case_chip(
                "conversation-find-match-case",
                find.match_case,
                cx.listener(|this, _, _, cx| {
                    this.in_conversation.match_case = !this.in_conversation.match_case;
                    this.find_in_conversation(true, cx);
                    cx.notify();
                }),
            ))
            .child(find_steps(
                "conversation-find",
                STEP_TIPS,
                none,
                cx.listener(|this, forward: &bool, _, cx| {
                    this.step_in_conversation(*forward, cx);
                    cx.notify();
                }),
            ))
            .child(found_count(count, typed && none).text_sm())
    }

    /// The bar over the diff that searches it.
    fn search_bar(&self, cx: &mut Context<Self>) -> Div {
        let typed = !ui::text(&self.search, cx).is_empty();
        let count = self.matches.count(typed);
        let none = self.matches.found.is_empty();
        div()
            .flex()
            .items_center()
            .gap_2()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    this.close_search(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(label("Find"))
            .child(div().w_64().child(ui::field(&self.search)))
            .child(match_case_chip(
                "find-match-case",
                self.match_case,
                cx.listener(|this, _, _, cx| {
                    this.match_case = !this.match_case;
                    this.find(true, cx);
                    cx.notify();
                }),
            ))
            .child(find_steps(
                "find",
                STEP_TIPS,
                none,
                cx.listener(|this, forward: &bool, _, cx| {
                    this.go_to_found(*forward, cx);
                    cx.notify();
                }),
            ))
            .child(found_count(count, typed && none).text_sm())
            .child(div().flex_1())
            .child(
                icon_button(
                    "find-close".into(),
                    "Close (escape)",
                    theme::fg_dim(),
                    theme::fg(),
                )
                .size_6()
                .child("×")
                .on_click(cx.listener(|this, _, window, cx| this.close_search(window, cx))),
            )
    }

    /// Give `side`'s tree its files: the diff's beside the diff, those
    /// threads are on beside the conversation.
    fn show_tree_files(&mut self, side: Beside, cx: &mut Context<Self>) {
        let agent = self.review.read(cx);
        let all = agent.shown.as_ref().map(|s| s.paths.clone());
        let listed = match side {
            Beside::Compare => self.files.iter().map(|file| file.path().clone()).collect(),
            Beside::Conversation => agent
                .review
                .as_ref()
                .map(|review| {
                    commented_paths(review)
                        .into_iter()
                        .map(Into::into)
                        .collect()
                })
                .unwrap_or_default(),
        };
        self.sidebar_mut(side).set_files(listed, all, cx);
    }

    /// Show the file at `path` in full and scroll to it, or go to it if
    /// the diff has it.
    fn open_file(&mut self, path: SharedString, cx: &mut Context<Self>) {
        if self.diff.read(cx).files().iter().any(|f| *f.path() == path) {
            self.diff
                .update(cx, |diff, cx| diff.scroll_to_file(&path, cx));
            return;
        }
        self.go_to = Some(path.clone());
        self.review
            .update(cx, |review, cx| review.add_file(path.to_string(), cx));
    }

    /// What is marked in the diff, onto the clipboard, from anywhere on the
    /// comparison: the diff's own cmd-c is heard only while it holds the
    /// keyboard, and reading a diff takes it elsewhere — to the search, a
    /// thread's card, the file filter. With nothing marked the key is left
    /// to whatever else would take it.
    fn copy_marked(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let text = self.diff.read(cx).selected_text(cx);
        // Nothing marked: the key goes on to whatever has the keyboard, which
        // is what would have copied it had the diff held no mark either.
        if text.is_empty() {
            cx.propagate();
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    /// Ask before reverting: it writes into the agent's worktree, so the
    /// question is asked once and its answer carried out in front of the
    /// diff. Another marker, or a file's Revert, moves the question there.
    fn ask_revert(&mut self, what: What, words: String, cx: &mut Context<Self>) {
        self.reverting = Some((what, words));
        cx.notify();
    }

    /// Carry out the revert the bar over the diff holds, if it still holds
    /// one. The job is the review's: it writes the file, takes the code in
    /// again, and tells the agent.
    fn do_revert(&mut self, cx: &mut Context<Self>) {
        let Some((what, _)) = self.reverting.take() else {
            return;
        };
        self.review.update(cx, |review, cx| review.revert(what, cx));
        cx.notify();
    }

    /// Leave the question alone, with nothing written.
    fn stop_revert(&mut self, cx: &mut Context<Self>) {
        self.reverting = None;
        cx.notify();
    }

    /// Put back what the last revert took away, where nothing has been
    /// written to the file since. It asks nothing: it is the answer to a
    /// question asked a moment ago.
    fn undo_revert(&mut self, cx: &mut Context<Self>) {
        self.review.update(cx, |review, cx| review.undo_revert(cx));
        cx.notify();
    }

    /// Over the diff: the revert waiting for an answer, and the offer to
    /// undo the one last done. Both say what they write to the agent's
    /// files, and that the agent is told of it, since it cannot see the
    /// file change under it.
    fn revert_bar(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let review = self.review.read(cx);
        let blocked = review.cannot_revert(cx);
        let row = |note: Div, buttons: Vec<AnyElement>| {
            Some(
                note.flex()
                    .items_center()
                    .gap_2()
                    .children(buttons)
                    .into_any_element(),
            )
        };
        if let Some((_, words)) = self.reverting.as_ref() {
            let (doing, stopping) = (cx.entity().clone(), cx.entity().clone());
            // Worth saying: the agent is writing there, so the file it has
            // open, and what it does next, may not be what it expects.
            let working = review
                .working(cx)
                .then_some(" The agent is working on it now.");
            // Comments are written against the code as it stands; a comparison
            // of two captured states is not, and a revert of one writes back
            // what was taken at some earlier point.
            let past = review
                .review
                .as_ref()
                .is_some_and(|review| !review.commenting())
                .then_some(
                    " This is one captured state back to another, not the code as it stands.",
                );
            let text = format!(
                "Revert {words}? It writes the file.{}{} The agent is told.",
                working.unwrap_or_default(),
                past.unwrap_or_default(),
            );
            let buttons = vec![
                match blocked {
                    None => button("revert-now")
                        .debug_selector(|| "revert-now".into())
                        .child("Revert")
                        .text_color(theme::error())
                        .on_click(move |_, _, cx| {
                            doing.update(cx, |this, cx| this.do_revert(cx));
                        })
                        .into_any_element(),
                    Some(why) => {
                        unavailable(button("revert-now").child("Revert"), why).into_any_element()
                    }
                },
                button("revert-cancel")
                    .debug_selector(|| "revert-cancel".into())
                    .child("Cancel")
                    .on_click(move |_, _, cx| {
                        stopping.update(cx, |this, cx| this.stop_revert(cx));
                    })
                    .into_any_element(),
            ];
            return row(ui::note("revert-ask", theme::warn(), text), buttons);
        }
        let effect = review.reverted()?;
        let words = effect.description();
        let undoing = cx.entity().clone();
        row(
            ui::note("reverted", theme::ok(), format!("Reverted {words}.")),
            vec![button("revert-undo")
                .debug_selector(|| "revert-undo".into())
                .child("Undo")
                .on_click(move |_, _, cx| {
                    undoing.update(cx, |this, cx| this.undo_revert(cx));
                })
                .into_any_element()],
        )
    }

    /// Whether the thread drawn as `card` is folded to its headline: as it
    /// was folded by hand there, else when it is resolved.
    fn folded_thread(&self, card: &SharedString, thread: &Thread) -> bool {
        self.thread_folds
            .get(card)
            .copied()
            .unwrap_or(thread.resolved)
    }

    /// Fold the thread drawn as `card`, or unfold it, as the user does:
    /// then it is theirs, and a search no longer folds it again.
    fn fold_by_hand(&mut self, card: SharedString, folded: bool) {
        self.in_conversation
            .unfolded_thread
            .take_if(|(was, _)| *was == card);
        self.thread_folds.insert(card, folded);
    }

    /// Hold the text of `card`'s messages parsed, see [`Self::texts`].
    fn keep_texts(&self, id: &str, card: &Card, cx: &mut App) {
        for (index, message, _) in &card.messages {
            self.texts.keep(body_id(id, *index), &message.body, cx);
        }
    }

    /// `thread` drawn as `card`, showing `messages` of it: as a list shows
    /// it, read and not acted on, under the lines it is about, `quote`.
    fn card(
        &self,
        card: &SharedString,
        thread: &Thread,
        messages: Vec<(usize, Message, bool)>,
        quote: Option<&Snippet>,
    ) -> Card {
        Card {
            thread: thread.id,
            heading: format!("Thread {}", thread.id.0),
            location: location(&thread.target),
            goes_to: false,
            messages,
            quote: quote.cloned(),
            live: false,
            resolved: thread.resolved,
            deletable: false,
            restorable: false,
            deleted: thread.deleted.is_some(),
            folded: self.folded_thread(card, thread),
            unseen: 0,
            outdated: None,
            quoted: None,
            change: None,
            target: thread.target.clone(),
        }
    }

    /// Whether review `id` is folded away in the list. The one being
    /// written and the newest sent are open until said otherwise, the
    /// older ones folded.
    fn folded(&self, id: ReviewId, review: &Review) -> bool {
        self.folds
            .get(&id)
            .copied()
            .unwrap_or_else(|| id.0 < review.reviews.len() as u32)
    }

    fn toggle_fold(&mut self, id: ReviewId, cx: &mut Context<Self>) {
        let Some(review) = self.review.read(cx).review.clone() else {
            return;
        };
        let folded = self.folded(id, &review);
        self.folds.insert(id, !folded);
        cx.notify();
    }

    /// `list`, a page scrolled by `scroll`, with a scrollbar beside it.
    fn scroller(&self, list: AnyElement, scroll: &ScrollHandle, cx: &Context<Self>) -> Div {
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .track_focus(&self.page_focus)
            .capture_any_mouse_down(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                this.focus_at_press = window.focused(cx);
            }))
            .on_any_mouse_down(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                if window.focused(cx) == this.focus_at_press.take() {
                    window.focus(&this.page_focus, cx);
                }
            }))
            .child(list)
            // The bar sits in a still box over the scroller: inside it, it
            // would be laid out in content space and slide away with what
            // it scrolls.
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .child(
                        Scrollbar::new(scroll)
                            .id("review-page-scrollbar")
                            .axis(ScrollbarAxis::Vertical)
                            // Drawn only while the page overflows.
                            .mode(ScrollbarMode::Always),
                    ),
            )
    }

    /// The review about to be sent: the message on it as a whole, whether it
    /// approves, and every draft that goes with it.
    fn submit_page(
        &mut self,
        review: &Review,
        quotes: &HashMap<ThreadId, Snippet>,
        drawn: &Rc<Drawn>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if std::mem::take(&mut self.clear_summary) {
            self.summary
                .update(cx, |summary, cx| summary.set_value("", window, cx));
        }
        let agent = self.review.read(cx);
        let sending = agent.sending;
        let error = agent.error.clone();
        let blocked = self.cannot_submit(review, cx);
        let this = cx.entity().downgrade();
        let pick = |verdict: Verdict| {
            let this = this.clone();
            move |_: &bool, _: &mut Window, cx: &mut App| {
                this.update(cx, |tab, cx| {
                    tab.verdict = verdict;
                    cx.notify();
                })
                .ok();
            }
        };
        let mut page = div()
            .id("submit-review")
            .track_scroll(&self.submit_scroll)
            .px_2()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .child(label("Overall message"))
            .child(ui::field(&self.summary))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        Radio::new("verdict-approve")
                            .label("Approve: the agent may commit")
                            .checked(self.verdict == Verdict::Approve)
                            .on_click(pick(Verdict::Approve)),
                    )
                    .child(
                        Radio::new("verdict-changes")
                            .label("Request changes: another round before it commits")
                            .checked(self.verdict == Verdict::RequestChanges)
                            .on_click(pick(Verdict::RequestChanges)),
                    )
                    .child(
                        Radio::new("verdict-comment")
                            .label("Comment: discussion only, no changes to the code")
                            .checked(self.verdict == Verdict::Comment)
                            .on_click(pick(Verdict::Comment)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(primary(
                        "submit-send",
                        if sending {
                            "Sending…".into()
                        } else {
                            "Submit".into()
                        },
                        blocked,
                        cx.listener(|this, _, _, cx| this.submit(cx)),
                    ))
                    .child(button("submit-cancel").child("Back").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.page = Page::Compare;
                            cx.notify();
                        },
                    ))),
            );
        if let Some(error) = error {
            page = page.child(ui::error_note("submit-error", error));
        }
        // What the submit sends: the open threads with drafts not sent yet.
        // What was sent now is under Conversation; a
        // resolved thread's drafts are held back.
        let drafted: Vec<&Thread> = review.submitting().collect();
        page = page.child(label(if drafted.is_empty() {
            "No comments"
        } else {
            "Comments"
        }));
        // Each thread's drafts, under what was said in it before.
        for thread in drafted {
            let id = SharedString::from(format!("submit-{}", thread.id.0));
            let messages = thread
                .messages
                .iter()
                .cloned()
                .enumerate()
                .map(|(index, message)| {
                    let context = !message.unsent();
                    (index, message, context)
                })
                .collect();
            let card = self.card(&id, thread, messages, quotes.get(&thread.id));
            self.keep_texts(&id, &card, cx);
            page = page.child(thread_card(drawn, &id, &card, false));
        }
        page.into_any_element()
    }

    /// Why the review cannot be submitted now, if it cannot.
    fn cannot_submit(&self, review: &Review, cx: &App) -> Option<&'static str> {
        let empty = !review.has_drafts() && ui::text(&self.summary, cx).is_empty();
        self.review.read(cx).cannot_send(cx).or_else(|| {
            (self.verdict != Verdict::Approve && empty)
                .then_some("say what this review is about: a message or a comment")
        })
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let summary = ui::text(&self.summary, cx);
        let verdict = self.verdict;
        let before = self
            .review
            .read(cx)
            .review
            .as_ref()
            .map_or(0, |r| r.reviews.len());
        self.submitted = Some(before);
        self.review
            .update(cx, |review, cx| review.send(verdict, summary, cx));
        cx.notify();
    }

    /// Every review sent, newest first, with its threads. The one being
    /// written is under Conversation.
    fn past_reviews(
        &self,
        review: &Review,
        quotes: &HashMap<ThreadId, Snippet>,
        drawn: &Rc<Drawn>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut list = div()
            .id("past-reviews")
            .track_scroll(&self.past_scroll)
            .px_2()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2();
        if review.reviews.is_empty() {
            return list
                .child(
                    div()
                        .text_color(theme::fg_dim())
                        .child("No review has been sent yet."),
                )
                .into_any_element();
        }
        for (position, sent) in review.reviews.iter().enumerate().rev() {
            let id = sent.id;
            let from_is = compared_from(&review.reviews[..position], sent);
            let lines = vec![format!(
                "Compared state {} ({from_is}) with state {}.",
                sent.from.0, sent.to.0
            )];
            let header = Header {
                id,
                title: format!("Review {}", id.0),
                tag: sent.verdict.map(|verdict| match verdict {
                    Verdict::Approve => ("approved", theme::ok()),
                    Verdict::RequestChanges => ("changes requested", theme::warn()),
                    Verdict::Comment => ("comments only", theme::fg_dim()),
                }),
                meta: format!("{} · {}", sent.reviewer, utc(sent.sent)),
                lines,
                summary: sent.summary.clone(),
            };
            list = self.review_section(list, review, header, quotes, drawn, cx);
        }
        list.into_any_element()
    }

    /// One review in the list: a header that folds it, what it compared and
    /// decided, then a card for each thread it has messages in. A card
    /// shows the review's messages and the agent's answers to them, up to
    /// the next review's.
    fn review_section(
        &self,
        list: Stateful<Div>,
        review: &Review,
        header: Header,
        quotes: &HashMap<ThreadId, Snippet>,
        drawn: &Rc<Drawn>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let id = header.id;
        let (threads, count) = section(review, id);
        let count = match count {
            1 => "1 comment".to_string(),
            n => format!("{n} comments"),
        };
        let folded = self.folded(id, review);
        let meta = if header.meta.is_empty() {
            count
        } else {
            format!("{} · {count}", header.meta)
        };
        let mut list = list.child(
            ui::control(SharedString::from(format!("fold-review-{}", id.0)))
                .flex()
                .gap_2()
                .text_color(theme::fg_dim())
                .items_center()
                .hover(|s| s.bg(theme::hover_bg()))
                .child(ui::fold_chevron(!folded))
                .child(div().text_color(theme::fg()).child(header.title))
                .when_some(header.tag, |row, (tag, color)| {
                    row.child(div().text_color(color).child(tag))
                })
                .child(meta)
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_fold(id, cx))),
        );
        if folded {
            return list;
        }
        let mut body = div().pl_4().flex().flex_col().gap_2();
        for line in header.lines {
            body = body.child(div().text_sm().text_color(theme::fg_dim()).child(line));
        }
        if !header.summary.is_empty() {
            let summary = SharedString::from(format!("past-summary-{}", id.0));
            self.texts.keep(summary.clone(), &header.summary, cx);
            body = body.child(
                div()
                    .text_sm()
                    .child(self.texts.markdown(summary, header.summary)),
            );
        }
        for (thread, shown) in threads {
            let card_id = SharedString::from(format!("past-{}-{}", id.0, thread.id.0));
            let card = Card {
                deletable: true,
                ..self.card(&card_id, thread, shown, quotes.get(&thread.id))
            };
            self.keep_texts(&card_id, &card, cx);
            body = body.child(thread_card(drawn, &card_id, &card, false));
        }
        // What was deleted of it, folded away under its own heading.
        let deleted = deleted_in_section(review, id);
        let open = self.deleted_open.contains(&Some(id));
        let list_of = DeletedList {
            count: deleted_count(deleted.iter().map(|(thread, shown)| (*thread, shown.len()))),
            open,
            cards: deleted
                .iter()
                .map(|(thread, _)| past_deleted_card(id, thread.id))
                .filter(|_| open)
                .collect(),
        };
        body = body.children(deleted_section(drawn, &list_of, Some(id), cx));
        list = list.child(body);
        list
    }

    /// The reviews the Past page shows open: those not folded.
    fn open_sections(&self, review: &Review) -> Vec<ReviewId> {
        review
            .reviews
            .iter()
            .map(|sent| sent.id)
            .filter(|id| !self.folded(*id, review))
            .collect()
    }

    /// Keep the compare boxes in step with the review: the bases and
    /// points it has, and the two it compares.
    fn offer_points(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let agent = self.review.read(cx);
        let Some(review) = agent.review.as_ref() else {
            return;
        };
        let offered = Some((
            FromList::new(
                review,
                agent.default_branch.as_deref(),
                agent.upstream.as_deref(),
                agent.pull_request.as_deref(),
                &agent.branches,
            )
            .owned_by(self.review.downgrade()),
            to_points(review),
            review.view.clone(),
        ));
        if offered == self.offered {
            return;
        }
        let from = start_of(review, agent.pull_request.is_some());
        let Some((from_list, to_list, view)) = offered.clone() else {
            return;
        };
        self.from.update(cx, |select, cx| {
            select.set_items(from_list, window, cx);
            select.set_selected_value(&from, window, cx);
        });
        self.to.update(cx, |select, cx| {
            select.set_items(PointList::new(to_list), window, cx);
            select.set_selected_value(&view.to, window, cx);
        });
        self.offered = offered;
    }

    fn start(
        &mut self,
        what: Writing,
        text: &str,
        suggestion: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = self.new_editor(what, text, suggestion, window, cx);
        window.focus(&editor.input.focus_handle(cx), cx);
        self.editor = Some(editor);
        cx.notify();
    }

    /// An editor for `what`, holding `text` and the code `suggestion`.
    fn new_editor(
        &self,
        what: Writing,
        text: &str,
        suggestion: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Editor {
        let text = text.to_string();
        let code = self.code_for(&what, cx);
        let placeholder = match what {
            Writing::Reply(_) => {
                "Reply: add to the review (secondary-enter), or comment now \
                                  (secondary-shift-enter)…"
            }
            _ => "Add to the review (secondary-enter), or comment now (secondary-shift-enter)…",
        };
        let input = cx.new(|cx| {
            // One line until more is written.
            let mut state = TextareaState::new(window, cx)
                .placeholder(crate::platform::keys::label(placeholder))
                .auto_grow(1, 12)
                .soft_wrap(true);
            if !text.is_empty() {
                state.set_value(text, window, cx);
            }
            state
        });
        let which = what.which();
        let submit = cx.subscribe(&input, move |this, _, event: &InputEvent, cx| {
            if let InputEvent::PressEnter {
                secondary: true,
                shift,
            } = event
            {
                // Sent at once only where it could be asked by the button.
                let now = *shift && this.review.read(cx).cannot_ask(cx).is_none();
                if *shift && !now {
                    return;
                }
                this.save(which, now, cx);
            }
        });
        let suggestion = match (suggestion, &code) {
            (Some(text), Some((_, language))) => Some(code_editor(text, language, window, cx)),
            _ => None,
        };
        Editor {
            what,
            input,
            code,
            suggestion,
            confirming: None,
            _submit: submit,
        }
    }

    fn editor_mut(&mut self, which: Which) -> Option<&mut Editor> {
        match which {
            Which::Opened => self.editor.as_mut(),
            Which::Reply(id) => self.replies.get_mut(&id),
        }
    }

    /// Put `which` away: the opened one closes, a reply starts again empty
    /// the next time it is drawn.
    fn drop_editor(&mut self, which: Which) {
        match which {
            Which::Opened => self.editor = None,
            Which::Reply(id) => {
                self.replies.remove(&id);
            }
        }
    }

    /// Give every open thread drawn live its reply, and let those of
    /// threads gone go.
    fn keep_replies(&mut self, threads: &[ThreadId], window: &mut Window, cx: &mut Context<Self>) {
        let known: HashSet<ThreadId> = self
            .review
            .read(cx)
            .review
            .as_ref()
            .map(|review| review.threads.iter().map(|thread| thread.id).collect())
            .unwrap_or_default();
        self.replies.retain(|id, _| known.contains(id));
        for &id in threads {
            if !self.replies.contains_key(&id) {
                let editor = self.new_editor(Writing::Reply(id), "", None, window, cx);
                self.replies.insert(id, editor);
            } else if self.replies[&id].code.is_none() {
                // The comparison may not have been there to take it from.
                let code = self.code_for(&Writing::Reply(id), cx);
                if let Some(editor) = self.replies.get_mut(&id) {
                    editor.code = code;
                }
            }
        }
    }

    /// The lines a comment being written is on, as they are, and the
    /// file's language, where code can be suggested in their place: lines
    /// of the code as it is now.
    fn code_for(&self, what: &Writing, cx: &App) -> Option<(String, &'static str)> {
        let agent = self.review.read(cx);
        let shown = agent.shown.as_ref()?;
        let thread = match what {
            Writing::New { .. } => None,
            Writing::Reply(id) | Writing::Edit(id, _) => Some(*id),
        };
        let target = match (what, thread) {
            (Writing::New { target, .. }, _) => target.clone(),
            (_, Some(id)) => agent.review.as_ref()?.thread(id)?.target.clone(),
            _ => return None,
        };
        let Target::Lines {
            side: Side::New,
            path,
            start,
            end,
            ..
        } = &target
        else {
            return None;
        };
        let code = match thread.and_then(|id| shown.quotes.get(&id)) {
            // As the thread's state has them, which is what the
            // suggestion is shown against.
            Some(lines) => lines.join("\n"),
            None => {
                let files = self.diff.read(cx).files();
                let file = files.iter().find(|file| names(file, path))?;
                let wanted = *start as usize..=*end as usize;
                let lines: Vec<&str> = file
                    .source_lines()
                    .filter(|(position, _)| {
                        position.side() == DiffSide::Modified && wanted.contains(&position.line())
                    })
                    .map(|(_, text)| text.trim_end_matches(['\n', '\r']))
                    .collect();
                lines.join("\n")
            }
        };
        Some((code, crate::language::of(path)))
    }

    /// Suggest code in place of the lines the comment is on, starting from
    /// them as they are; or no longer.
    /// One with the code changed asks first.
    fn toggle_suggestion(&mut self, which: Which, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editor_mut(which) else {
            return;
        };
        let changed = match (&editor.suggestion, &editor.code) {
            (Some(code), Some((original, _))) => code.read(cx).value().as_ref() != original,
            _ => false,
        };
        if changed && editor.confirming != Some(Confirm::DropSuggestion) {
            editor.confirming = Some(Confirm::DropSuggestion);
            cx.notify();
            return;
        }
        editor.confirming = None;
        editor.suggestion = match (&editor.suggestion, &editor.code) {
            (Some(_), _) | (None, None) => None,
            (None, Some((code, language))) => Some(code_editor(code, language, window, cx)),
        };
        cx.notify();
    }

    /// Start a comment on the lines picked in the diff.
    fn on_lines(&mut self, range: &DiffLineRange, window: &mut Window, cx: &mut Context<Self>) {
        // Pressing the + takes the mark away before the press lands: the
        // window clears the diff's selection on the mouse-down, the button
        // draws again with none, and hands over just the line it stands on.
        // Either the live mark or the one the tab kept from the drag says
        // what the user marked: when it holds the line pressed, the comment
        // is on all of it, not on the one.
        let kept = self.marked.take();
        let mark = self.diff.read(cx).selected_lines().or(kept);
        let range = match &mark {
            Some(mark) if holds(mark, range) => mark.clone(),
            _ => range.clone(),
        };
        let Some(shown) = self.review.read(cx).shown.clone() else {
            return;
        };
        let files = self.diff.read(cx).files().to_vec();
        let Some((target, place)) = target_of(&range, &files, &shown) else {
            return;
        };
        self.start(Writing::New { target, place }, "", None, window, cx);
    }

    fn on_file(&mut self, path: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        self.start(
            Writing::New {
                target: Target::File {
                    path: path.to_string(),
                },
                place: Place::File(path),
            },
            "",
            None,
            window,
            cx,
        );
    }

    /// Write what the editor holds: as a question asked right away, or as
    /// a comment for the next review.
    fn save(&mut self, which: Which, ask: bool, cx: &mut Context<Self>) {
        let Some(editor) = self.editor_mut(which) else {
            return;
        };
        let body = ui::text(&editor.input, cx);
        let suggestion = editor
            .suggestion
            .as_ref()
            .map(|code| code.read(cx).value().to_string());
        let what = editor.what.clone();
        if body.is_empty() && suggestion.is_none() {
            // An empty reply stays where it is, ready.
            if which == Which::Opened {
                self.drop_editor(which);
            }
            cx.notify();
            return;
        }
        self.drop_editor(which);
        if let (Writing::Reply(id) | Writing::Edit(id, _), false) =
            (&what, self.page == Page::Conversation)
        {
            self.written_in = Some(*id);
        }
        self.review.update(cx, |review, cx| match (what, ask) {
            (Writing::New { target, .. }, true) => {
                review.ask(Asking::Target(target), body, suggestion, cx)
            }
            (Writing::New { target, .. }, false) => review.comment(target, body, suggestion, cx),
            (Writing::Reply(id), true) => {
                review.mark_seen(id, cx);
                review.ask(Asking::Thread(id), body, suggestion, cx)
            }
            (Writing::Reply(id), false) => {
                review.mark_seen(id, cx);
                review.reply(id, body, suggestion, cx)
            }
            (Writing::Edit(id, index), true) => review.send_draft(id, index, body, suggestion, cx),
            (Writing::Edit(id, index), false) => review.edit_draft(id, index, body, suggestion, cx),
        });
        cx.notify();
    }

    /// Close the editor; when something is written in it, ask first.
    fn cancel(&mut self, which: Which, cx: &mut Context<Self>) {
        let Some(editor) = self.editor_mut(which) else {
            return;
        };
        let written = !ui::text(&editor.input, cx).is_empty() || editor.suggestion.is_some();
        if written && editor.confirming != Some(Confirm::Discard) {
            editor.confirming = Some(Confirm::Discard);
        } else {
            self.drop_editor(which);
        }
        cx.notify();
    }

    /// Go on writing after all.
    fn keep_writing(&mut self, which: Which, cx: &mut Context<Self>) {
        if let Some(editor) = self.editor_mut(which) {
            editor.confirming = None;
        }
        cx.notify();
    }

    /// The tree of `side`'s files: each with what kind of change it is,
    /// its lines added and taken out, and its open threads. Beside the
    /// diff, a file clicked is scrolled to, shown in full first if the
    /// diff does not have it, and the one last read in is marked; beside
    /// the conversation, a file clicked filters the threads to it, and the
    /// one they are filtered to is marked.
    fn files_tree(
        &self,
        side: Beside,
        review: &Review,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        // Open threads on the paths `on` names; beside the diff, only those
        // still on the code compared.
        let detached = detached(self.review.read(cx).shown.as_ref());
        let open = |on: &dyn Fn(&str) -> bool, beside_diff: bool| {
            review
                .threads
                .iter()
                .filter(|thread| !thread.resolved && thread.shown())
                .filter(|thread| !beside_diff || !detached.contains(&thread.id))
                .filter(|thread| thread.target.path().is_some_and(on))
                .count()
        };
        let row = |file: &DiffFile, threads| FileRow {
            status: file.status(),
            added: file.additions(),
            removed: file.deletions(),
            threads,
        };
        let rows: Rc<HashMap<SharedString, FileRow>> = Rc::new(match side {
            Beside::Compare => self
                .diff
                .read(cx)
                .files()
                .iter()
                .map(|file| {
                    let threads = open(&|path| names(file, path), true);
                    (file.path().clone(), row(file, threads))
                })
                .collect(),
            // As the diff has them, if it does.
            Beside::Conversation => commented_paths(review)
                .into_iter()
                .map(|path| {
                    let threads = open(&|on| on == path, false);
                    let row = match self.files.iter().find(|file| names(file, path)) {
                        Some(file) => row(file, threads),
                        None => FileRow {
                            status: DiffFileStatus::Unchanged,
                            added: 0,
                            removed: 0,
                            threads,
                        },
                    };
                    (SharedString::from(path.to_string()), row)
                })
                .collect(),
        });
        let marked = match side {
            Beside::Compare => self.reading.as_ref().map(|line| line.path().clone()),
            Beside::Conversation => {
                let filter = self.conversation_files.filter_text(cx);
                rows.keys()
                    .find(|path| path.to_lowercase() == filter)
                    .cloned()
            }
        };
        let tab = cx.entity().downgrade();
        tree(
            &self.sidebar(side).tree,
            move |ix, entry, _selected, _, _| {
                let id = entry.item().id.clone();
                let mut row = div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_1()
                    .pl(gpui::px(12. * entry.depth() as f32))
                    .text_sm();
                let item = ListItem::new(ix).px_2().py_0();
                if entry.is_folder() {
                    row = row.child(ui::fold_chevron(entry.is_expanded())).child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(theme::fg_dim())
                            .child(entry.item().label.clone()),
                    );
                    return item.child(row);
                }
                let read_here = marked.as_ref() == Some(&id);
                // A file the diff does not show is one to open; one no
                // thread is on, one with none to show.
                let shown = rows.contains_key(&id);
                row = row.child(div().w_3().flex_none()).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(if read_here {
                            theme::accent()
                        } else if shown {
                            theme::fg()
                        } else {
                            theme::fg_dim()
                        })
                        .child(entry.item().label.clone()),
                );
                if let Some(file) = rows.get(&id) {
                    let small = |text: String, color| {
                        div().flex_none().text_xs().text_color(color).child(text)
                    };
                    if file.threads > 0 {
                        row = row.child(small(format!("●{}", file.threads), theme::accent()));
                    }
                    let mark = match file.status {
                        DiffFileStatus::Added => Some(("A", theme::ok())),
                        DiffFileStatus::Deleted => Some(("D", theme::error())),
                        DiffFileStatus::Renamed => Some(("R", theme::warn())),
                        _ => None,
                    };
                    if let Some((mark, color)) = mark {
                        row = row.child(small(mark.into(), color));
                    }
                    if file.added > 0 {
                        row = row.child(small(format!("+{}", file.added), theme::ok()));
                    }
                    if file.removed > 0 {
                        row = row.child(small(format!("−{}", file.removed), theme::error()));
                    }
                }
                let tab = tab.clone();
                item.child(row).on_click(move |_, window, cx| {
                    let path = id.clone();
                    tab.update(cx, |this, cx| match side {
                        Beside::Compare => this.open_file(path, cx),
                        Beside::Conversation => this.conversation_of(&path, window, cx),
                    })
                    .ok();
                })
            },
        )
    }

    fn toolbar(&self, review: &Review, busy: bool, cx: &mut Context<Self>) -> Div {
        // Three groups that wrap as wholes, so no label is left on a line
        // without what it labels.
        let group = || div().flex().flex_none().items_center().gap_1();
        let compare = group()
            .child(label("From"))
            .child(
                div()
                    .w_40()
                    // Wider open than shut: branch names run long, and the
                    // usual bases say what they are beside their names.
                    .child(
                        Select::new(&self.from)
                            .small()
                            .cleanable(false)
                            .menu_width(px(FROM_MENU_WIDTH))
                            .menu_max_h(FROM_MENU_HEIGHT),
                    ),
            )
            .child(label("To"))
            .child(
                div()
                    .w_40()
                    .child(Select::new(&self.to).small().cleanable(false)),
            );
        let mut row = group().child(
            button("review-refresh")
                .child(if busy { "Refreshing…" } else { "Refresh" })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.review.update(cx, |review, cx| review.refresh(cx));
                })),
        );
        // Hidden from the tree's own footer; shown again from here.
        row = row.children(self.show_files_button(Beside::Compare, cx));
        let split = self.split;
        row = row.child(
            button("review-split")
                .child(if split { "Unified" } else { "Split" })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.split = !this.split;
                    let mode = if this.split {
                        DiffMode::Split
                    } else {
                        DiffMode::Unified
                    };
                    this.diff.update(cx, |diff, cx| diff.set_mode(mode, cx));
                    cx.notify();
                })),
        );
        let searching = self.searching;
        row = row.child(
            chip("review-find", searching)
                .child("Find")
                .tooltip(|window, cx| {
                    let keys = crate::platform::keys::label(crate::platform::keys::FIND);
                    gpui_component::tooltip::Tooltip::new(format!("Find in the diff ({keys})"))
                        .build(window, cx)
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    if searching {
                        this.close_search(window, cx);
                    } else {
                        this.open_search(window, cx);
                    }
                })),
        );
        let title = match review.drafts().count() {
            0 => "Submit review…".to_string(),
            n => format!("Submit review ({n})…"),
        };
        let actions = row.child(primary(
            "review-submit",
            title,
            review
                .commenting()
                .not()
                .then_some("only a comparison to Current is reviewed"),
            cx.listener(|this, _, _, cx| {
                this.page = Page::Submit;
                cx.notify();
            }),
        ));
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x_4()
            .gap_y_1()
            .child(compare)
            .child(div().flex_1())
            .child(actions)
    }

    /// The notes not closed, each with a × that closes it. Those closed
    /// that are no longer said are forgotten.
    fn note_rows(&mut self, cx: &mut Context<Self>) -> Vec<Div> {
        let notes = self.notes(cx);
        self.closed_notes
            .retain(|closed| notes.iter().any(|(text, _)| text == closed));
        notes
            .into_iter()
            .filter(|(text, _)| !self.closed_notes.contains(text))
            .enumerate()
            .map(|(index, (text, color))| {
                let closed = text.clone();
                ui::note(("note", index), color, text).child(
                    icon_button(
                        SharedString::from(format!("close-note-{index}")),
                        "Close",
                        theme::fg_dim(),
                        theme::fg(),
                    )
                    .child("×")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.closed_notes.insert(closed.clone());
                        cx.notify();
                    })),
                )
            })
            .collect()
    }

    fn notes(&self, cx: &App) -> Vec<(SharedString, gpui::Hsla)> {
        let agent = self.review.read(cx);
        let mut notes = Vec::new();
        let mut say = |text: String, color| notes.push((SharedString::from(text), color));
        if let Some(error) = &agent.unreadable {
            say(
                format!("The saved review cannot be read, and is left as it is: {error}"),
                theme::error(),
            );
        }
        if let Some(error) = &agent.error {
            say(error.clone(), theme::error());
        }
        if let Some(error) = &self.parse_error {
            say(error.clone(), theme::error());
        }
        if let Some(error) = &agent.base_error {
            say(format!("No base: {error}"), theme::warn());
        }
        if let Some(note) = agent
            .review
            .as_ref()
            .and_then(|review| review.base.resolved.as_ref())
            .and_then(|base| base.note.clone())
        {
            say(note, theme::warn());
        }
        if !self.mcp.connected(&agent.agent, cx) {
            say(
                "Not connected: the agent receives reviews over harmonium's MCP server, which its \
                 session has not started. It needs the harmonium environment ticked, a command \
                 that hands the agent what the environment adds for it, as the shipped presets \
                 do, and a running session."
                    .into(),
                theme::warn(),
            );
        }
        if let Some(shown) = &agent.shown {
            if !shown.diff.not_comparable.is_empty() {
                let paths: Vec<String> = shown
                    .diff
                    .not_comparable
                    .iter()
                    .map(|path| format!("{} ({})", path.path, reason(path.reason)))
                    .collect();
                say(
                    format!(
                        "Not compared, their content was not kept: {}",
                        paths.join(", ")
                    ),
                    theme::fg_dim(),
                );
            }
        }
        if let Some(notice) = &agent.notice {
            say(notice.clone(), theme::ok());
        }
        notes
    }
}

fn reason(reason: super::state::OmitReason) -> &'static str {
    match reason {
        super::state::OmitReason::TooLarge => "over 10 MB",
        super::state::OmitReason::NotAFile => "not a regular file",
    }
}

fn label(text: &'static str) -> Div {
    div().text_sm().text_color(theme::fg_dim()).child(text)
}

fn chip(id: impl Into<gpui::ElementId>, picked: bool) -> Stateful<Div> {
    ui::control(id)
        .bg(if picked {
            theme::accent()
        } else {
            theme::raised()
        })
        .border_color(if picked {
            theme::accent()
        } else {
            theme::border()
        })
        .text_color(if picked {
            theme::on_accent()
        } else {
            theme::fg()
        })
        .hover(move |s| {
            if picked {
                s.opacity(0.85)
            } else {
                s.bg(theme::hover_bg())
            }
        })
}

/// Who wrote a message, as a card labels it.
fn said_by(message: &Message) -> String {
    match (message.by, message.sent_now) {
        (By::Agent, _) => "agent".into(),
        (By::Draft, false) => "you · draft".into(),
        (By::Draft, true) => "you · comment".into(),
        (By::Review(id), false) => format!("you · review {}", id.0),
        (By::Review(id), true) => format!("you · comment · review {}", id.0),
    }
}

/// The button that does what the page is for, greyed out with the reason
/// when it cannot.
fn primary(
    id: &'static str,
    title: String,
    blocked: Option<&'static str>,
    click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let button = ui::control(id).px_3().child(title);
    match blocked {
        None => button
            .bg(theme::accent())
            .border_color(theme::accent())
            .text_color(theme::on_accent())
            .hover(|s| s.opacity(0.9))
            .on_click(click),
        Some(why) => unavailable(button, why),
    }
}

/// A button that cannot be pressed now, greyed out, with `why` as its
/// tooltip.
fn unavailable(button: Stateful<Div>, why: &'static str) -> Stateful<Div> {
    button
        .border_color(theme::border())
        .text_color(theme::fg_dim())
        .cursor_default()
        .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(why).build(window, cx))
}

/// A square for one icon or glyph, the same for every such action, with
/// what it does as its tooltip.
/// Drawn as the sidebar draws its row actions: `tint`, and on hover its
/// grey with `hover_tint`, set together, since a second hover style would
/// replace the first.
fn icon_button(
    id: SharedString,
    what: impl Into<SharedString> + 'static,
    tint: gpui::Hsla,
    hover_tint: gpui::Hsla,
) -> Stateful<Div> {
    let what = what.into();
    div()
        .id(id)
        .size_4()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .rounded(theme::CORNER_RADIUS)
        .text_color(tint)
        .hover(move |s| s.bg(theme::selected_bg()).text_color(hover_tint))
        .tooltip(move |window, cx| {
            let what = what.clone();
            gpui_component::tooltip::Tooltip::new(what).build(window, cx)
        })
}

/// The square a revert marker is drawn in: an [`icon_button`] whose tooltip
/// is a phrase, which the lane beside a line has room for and nothing else.
fn marker_button(id: SharedString, words: String) -> Stateful<Div> {
    let seen = id.clone();
    icon_button(
        id,
        format!("Revert {words}"),
        theme::fg_dim(),
        theme::accent(),
    )
    .debug_selector(move || seen.to_string())
    .child(div().text_xs().child("↺"))
}

/// An [`icon_button`] showing the svg at `path`, dim until hovered, then
/// `hover_tint` as a glyph's would be. An svg takes no colour from what
/// holds it, so it is tinted itself, following the button's hover.
fn svg_icon_button(
    id: SharedString,
    what: &'static str,
    path: &'static str,
    hover_tint: gpui::Hsla,
) -> Stateful<Div> {
    icon_button(id.clone(), what, theme::fg_dim(), hover_tint)
        .group(id.clone())
        .child(
            gpui::svg()
                .path(path)
                .size_3()
                .text_color(theme::fg_dim())
                .group_hover(id, move |s| s.text_color(hover_tint)),
        )
}

/// What the file tree says of a file.
struct FileRow {
    status: DiffFileStatus,
    added: usize,
    removed: usize,
    /// Open threads on it.
    threads: usize,
}

/// What heads a review in the list.
struct Header {
    /// The review's number; for the one being written, the one it will get.
    id: ReviewId,
    title: String,
    /// A label after the title: what the review decided, or that it is not
    /// sent yet.
    tag: Option<(&'static str, gpui::Hsla)>,
    meta: String,
    lines: Vec<String>,
    summary: String,
}

/// A thread as the tab draws it.
#[derive(Clone)]
struct Card {
    thread: ThreadId,
    heading: String,
    /// What it is on, after the heading.
    location: String,
    /// Its location goes to its place in the comparison: it is still on
    /// the code compared, not outdated, so where it is is where it was
    /// written.
    goes_to: bool,
    /// The messages shown: where each is in the thread, and whether it is
    /// only there as context, dimmed.
    messages: Vec<(usize, Message, bool)>,
    /// The lines it is about, shown first: where the code around it is not.
    quote: Option<Snippet>,
    /// It can be answered, resolved, its drafts edited: in the comparison,
    /// not in a list of what was or will be sent.
    live: bool,
    resolved: bool,
    /// Its thread and messages can be deleted: shown as the user said them.
    deletable: bool,
    /// It is in a Deleted section: what of it was deleted can be restored.
    restorable: bool,
    /// The thread itself was deleted, not only messages in it.
    deleted: bool,
    /// Shown as its heading alone.
    folded: bool,
    unseen: usize,
    outdated: Option<(Outdated, String)>,
    /// For an outdated thread: the lines it was on, and what became of
    /// them, each drawn as a diff.
    quoted: Option<Snippet>,
    change: Option<Snippet>,
    target: Target,
}

/// A small diff drawn inside a card, and how many rows it has.
#[derive(Clone)]
struct Snippet {
    state: Entity<DiffState>,
    rows: usize,
    /// Lines quoted, not a change: drawn as plain code.
    quote: bool,
}

/// The editor as the cards draw it.
struct EditorParts {
    what: Writing,
    input: Entity<TextareaState>,
    suggestion: Option<Entity<EditorState>>,
    /// How many lines the suggestion has.
    suggestion_rows: usize,
    /// Code can be suggested: it is on lines of the code as it is now.
    suggestible: bool,
    /// What waits to be confirmed.
    confirming: Option<Confirm>,
}

/// What the cards and the editor need while the diff draws them.
struct Drawn {
    tab: WeakEntity<ReviewTab>,
    cards: HashMap<SharedString, Card>,
    row_height: gpui::Pixels,
    editor: Option<EditorParts>,
    /// Each open thread's reply.
    replies: HashMap<ThreadId, EditorParts>,
    /// Each suggestion, by thread and where in it, as a diff.
    suggested: HashMap<(ThreadId, usize), Snippet>,
    /// Why a question cannot be asked now, if it cannot.
    cannot_ask: Option<&'static str>,
    /// What the diff is drawn on, and so every thread outside it too.
    ground: gpui::Hsla,
    message_folds: HashSet<(ThreadId, usize)>,
    /// Threads with a comment sent at once on its way or unanswered.
    asked: HashMap<ThreadId, Asked>,
    texts: thread::Texts,
    /// Under Conversation, the messages its search finds.
    found: Option<FoundMarks>,
}

/// The messages a search under Conversation finds, by thread and where
/// in it, and the current match; with the message the page is held at,
/// how, and what holds it there.
struct FoundMarks {
    found: HashSet<(ThreadId, usize)>,
    current: Option<(ThreadId, usize)>,
    held: Option<((ThreadId, usize), Aim)>,
    tab: WeakEntity<ReviewTab>,
    scroll: ScrollHandle,
}

impl Render for ReviewTab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .track_focus(&self.focus)
            .key_context(REVIEW_CONTEXT)
            // What is marked in the diff, copied from anywhere on the tab:
            // the diff's own cmd-c is heard only while it holds the keyboard,
            // and reading a diff takes it to the search, a card, the filter.
            .on_action(cx.listener(|this, _: &CopyMarked, window, cx| {
                if this.page == Page::Compare {
                    this.copy_marked(window, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &crate::SearchTerminal, window, cx| {
                // The find bar of the page on screen.
                if this.page == Page::Conversation {
                    this.focus_conversation_find(window, cx)
                } else {
                    this.open_search(window, cx)
                }
            }))
            // Wherever the keyboard is in the tab, on the page on screen.
            .on_action(cx.listener(|this, _: &PageUp, window, cx| this.page_by(false, window, cx)))
            .on_action(cx.listener(|this, _: &PageDown, window, cx| this.page_by(true, window, cx)))
            .child(self.page(window, cx))
    }
}

impl ReviewTab {
    /// Page Up or Down, `down`, on the page on screen. The diff pages
    /// through itself while it has the keyboard, so on the comparison it is
    /// given the keyboard and the key again.
    fn page_by(&mut self, down: bool, window: &mut Window, cx: &mut Context<Self>) {
        let scroll = match self.page {
            Page::Conversation => &self.conversation_scroll,
            Page::Past => &self.past_scroll,
            Page::Submit => &self.submit_scroll,
            Page::Compare => {
                let diff = self.diff.read(cx).focus_handle(cx);
                if diff.is_focused(window) {
                    return;
                }
                window.focus(&diff, cx);
                let key = if down { "pagedown" } else { "pageup" };
                let key = gpui::Keystroke::parse(key).expect("a key");
                window.defer(cx, move |window, cx| {
                    window.dispatch_keystroke(key, cx);
                });
                return;
            }
        };
        scroll.page(down);
        cx.notify();
    }

    fn page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        // Held only while it is on screen: left, it is not gone back to.
        if self.page != Page::Conversation {
            self.aim = None;
        }
        self.offer_points(window, cx);
        self.file_searches(window, cx);
        let agent = self.review.read(cx);
        let (review, busy, shown, unreadable) = (
            agent.review.clone(),
            agent.busy,
            agent.shown.clone(),
            agent.unreadable.is_some(),
        );
        let Some(review) = review else {
            let text = if unreadable {
                "The saved review cannot be read."
            } else {
                "Reading the review…"
            };
            return div()
                .size_full()
                .px_2()
                .py_1()
                .text_color(theme::fg_dim())
                .children(self.note_rows(cx))
                .child(text)
                .into_any_element();
        };
        let files = self.diff.read(cx).files().to_vec();
        let commenting = review.commenting();
        // A comment on a file the filter hides is hidden with it.
        let filter = self.compare_files.filter_text(cx);
        let all_files = &self.files;
        let filtered_out = |target: &Target| match target {
            Target::Lines { path, .. } | Target::File { path } => {
                all_files.iter().any(|file| names(file, path))
                    && !all_files
                        .iter()
                        .any(|file| names(file, path) && passes(file, &filter))
            }
            Target::Overall => false,
        };
        let diff_state = self.diff.read(cx);
        let has_line = |position: &DiffLinePosition| diff_state.has_line(position);

        // The open threads still on the code, placed where they are; the
        // rest are under Conversation. A collapsed file's are left out with
        // its lines; its header counts them with the rest.
        let mut panel: Vec<SharedString> = Vec::new();
        let mut cards: HashMap<SharedString, Card> = HashMap::new();
        let mut annotations = Vec::new();
        if let Some(shown) = &shown {
            for (id, anchor) in &shown.anchors {
                let Some(thread) = review.thread(*id) else {
                    continue;
                };
                if thread.resolved || !thread.shown() || matches!(anchor, Anchor::Outdated { .. }) {
                    continue;
                }
                let drafting = thread.messages.iter().any(|m| m.by == By::Draft);
                let placed = place(anchor, &thread.target, &files, &has_line);
                if !shown_here(&placed, &thread.target, !drafting) || filtered_out(&thread.target) {
                    continue;
                }
                let in_file = match &placed {
                    Place::Line(position) => Some(position.path()),
                    Place::File(path) => Some(path),
                    Place::Panel => None,
                };
                if in_file.is_some_and(|path| diff_state.is_file_collapsed(path)) {
                    continue;
                }
                let card_id = SharedString::from(format!("thread-{}", id.0));
                // In the diff, where it is answered: the code is around it.
                let card = Card {
                    live: true,
                    deletable: true,
                    unseen: thread.unseen(),
                    outdated: match anchor {
                        Anchor::Outdated { reason, change, .. } => Some((*reason, change.clone())),
                        _ => None,
                    },
                    ..self.card(&card_id, thread, not_deleted(thread), None)
                };
                push(
                    &mut annotations,
                    &mut panel,
                    &mut cards,
                    card_id,
                    placed,
                    Some(card),
                );
            }
        }
        if let Some(Editor {
            what: Writing::New { place, .. },
            ..
        }) = &self.editor
        {
            let place = match place {
                Place::Line(position) if !has_line(position) => Place::Panel,
                other => other.clone(),
            };
            push(
                &mut annotations,
                &mut panel,
                &mut cards,
                "editor".into(),
                place,
                None,
            );
        }

        // Every thread, on the Conversation page: the open ones, then those
        // resolved; then what was deleted, under its own fold.
        let mut conversation: Vec<(SharedString, bool)> = Vec::new();
        let mut deleted_cards: Vec<SharedString> = Vec::new();
        if self.page == Page::Conversation {
            let anchors: HashMap<ThreadId, &Anchor> = shown
                .iter()
                .flat_map(|shown| shown.anchors.iter().map(|(id, anchor)| (*id, anchor)))
                .collect();
            let filter = self.conversation_files.filter_text(cx);
            for thread in conversation_order(&review, &filter) {
                let card_id = conversation_card(thread.id);
                let card = Card {
                    live: true,
                    deletable: true,
                    unseen: thread.unseen(),
                    goes_to: in_comparison(&self.files, anchors.get(&thread.id).copied()).is_some(),
                    outdated: match anchors.get(&thread.id) {
                        Some(Anchor::Outdated { reason, change, .. }) => {
                            Some((*reason, change.clone()))
                        }
                        _ => None,
                    },
                    ..self.card(&card_id, thread, not_deleted(thread), None)
                };
                cards.insert(card_id.clone(), card);
                conversation.push((card_id, thread.resolved));
            }
            if self.deleted_open.contains(&None) {
                for thread in review.threads.iter().filter(|t| t.has_deleted()) {
                    if !on_filtered(thread, &filter) {
                        continue;
                    }
                    let card_id =
                        SharedString::from(format!("conversation-deleted-{}", thread.id.0));
                    let card = Card {
                        restorable: true,
                        ..self.card(&card_id, thread, deleted_of(thread), None)
                    };
                    cards.insert(card_id.clone(), card);
                    deleted_cards.push(card_id);
                }
            }
        }

        // The outdated threads' quotes and changes, as diffs: made once per
        // text and kept while the thread is shown.
        let quotes = shown
            .as_ref()
            .map(|shown| shown.quotes.clone())
            .unwrap_or_default();
        let quote_of = |thread: ThreadId, target: &Target| {
            quotes
                .get(&thread)
                .and_then(|code| quote_patch(target, code))
        };
        let mut kept = HashMap::new();
        for card in cards.values_mut() {
            let Some((_, change)) = card.outdated.clone() else {
                continue;
            };
            // The lines commented on are left to the change when it has
            // them all, as they were, on its old side.
            let quoted =
                quote_of(card.thread, &card.target).filter(|_| !has_lines(&change, &card.target));
            let texts = [
                ("quoted", quoted),
                ("change", Some(change).filter(|change| !change.is_empty())),
            ];
            for (kind, text) in texts {
                let Some(text) = text else {
                    continue;
                };
                let key = (card.thread, kind.to_string());
                let snippet = match self.snippets.remove(&key) {
                    Some((held, snippet)) if held == text => snippet,
                    _ => snippet(&text, kind == "quoted", cx),
                };
                match kind {
                    "quoted" => card.quoted = Some(snippet.clone()),
                    _ => card.change = Some(snippet.clone()),
                }
                kept.insert(key, (text, snippet));
            }
        }
        // The quotes of the threads on the submit page or in the past
        // reviews shown open, the same way.
        let mut listed_quotes: HashMap<ThreadId, Snippet> = HashMap::new();
        let listed: Vec<&Thread> = match self.page {
            Page::Submit => review.submitting().collect(),
            Page::Past => self
                .open_sections(&review)
                .into_iter()
                .flat_map(|id| {
                    let (threads, _) = section(&review, id);
                    let deleted = deleted_in_section(&review, id);
                    threads.into_iter().chain(deleted)
                })
                .map(|(thread, _)| thread)
                .collect(),
            Page::Conversation => review.threads.iter().collect(),
            Page::Compare => Vec::new(),
        };
        let picked = shown
            .as_ref()
            .map(|shown| shown.picked.clone())
            .unwrap_or_default();
        for thread in listed {
            // Lines picked with lines taken out show the change across them.
            let change = match (&thread.target, picked.get(&thread.id)) {
                (Target::Lines { path, .. }, Some(change)) => Some(format!(
                    "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n{change}"
                )),
                _ => None,
            };
            let quoted = change.is_none();
            let Some(text) = change.or_else(|| quote_of(thread.id, &thread.target)) else {
                continue;
            };
            let key = (thread.id, "listed".to_string());
            let snippet = match self.snippets.remove(&key) {
                Some((held, snippet)) if held == text => snippet,
                _ => snippet(&text, quoted, cx),
            };
            listed_quotes.insert(thread.id, snippet.clone());
            kept.insert(key, (text, snippet));
        }
        // Every suggestion, as a diff of the lines it is for.
        let mut suggested = HashMap::new();
        for thread in &review.threads {
            let Target::Lines { path, start, .. } = &thread.target else {
                continue;
            };
            let Some(code) = quotes.get(&thread.id) else {
                continue;
            };
            for (index, message) in thread.messages.iter().enumerate() {
                let Some(suggestion) = &message.suggestion else {
                    continue;
                };
                let text = format!(
                    "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n{}",
                    suggestion_hunk(*start, code, suggestion)
                );
                let key = (thread.id, format!("suggestion-{index}"));
                let snippet = match self.snippets.remove(&key) {
                    Some((held, snippet)) if held == text => snippet,
                    _ => snippet(&text, false, cx),
                };
                suggested.insert((thread.id, index), snippet.clone());
                kept.insert(key, (text, snippet));
            }
        }
        self.snippets = kept;
        // The past reviews' Deleted sections unfolded, with their quotes.
        if self.page == Page::Past {
            for id in self.open_sections(&review) {
                if !self.deleted_open.contains(&Some(id)) {
                    continue;
                }
                for (thread, shown) in deleted_in_section(&review, id) {
                    let card_id = past_deleted_card(id, thread.id);
                    let card = Card {
                        restorable: true,
                        ..self.card(&card_id, thread, shown, listed_quotes.get(&thread.id))
                    };
                    cards.insert(card_id, card);
                }
            }
        }
        // A thread in the conversation shows the lines it is on: no code is
        // around it there. An outdated one shows them as it was commented on.
        for id in conversation.iter().map(|(id, _)| id).chain(&deleted_cards) {
            if let Some(card) = cards.get_mut(id).filter(|card| card.outdated.is_none()) {
                card.quote = listed_quotes.get(&card.thread).cloned();
            }
        }
        let row_height = window.line_height();

        let replying: Vec<ThreadId> = cards
            .values()
            .filter(|card| card.live && !card.resolved && commenting)
            .map(|card| card.thread)
            .collect();
        self.keep_replies(&replying, window, cx);
        // Only where comments can be written: kept, not shown, elsewhere.
        let replies = replying
            .iter()
            .filter_map(|id| Some((*id, self.replies.get(id)?.parts(cx))))
            .collect();
        for (id, card) in &cards {
            self.keep_texts(id, card, cx);
        }
        let cannot_ask = self.review.read(cx).cannot_ask(cx);
        let asked = self.review.read(cx).asked(cx);
        if self.page == Page::Conversation {
            if let Some(id) = self.written_in.take() {
                self.held = Some(HeldAt::Thread(id));
                self.aim = Some(Aim::new(Align::End));
            }
            let held = self.held.map(|held| conversation_card(held.thread()));
            // A thread the filter hides is not waited for.
            if !held.is_some_and(|card| conversation.iter().any(|(id, _)| *id == card)) {
                self.aim = None;
            }
            if self.aim.is_none() {
                self.held = None;
            }
        }
        let drawn = Rc::new(Drawn {
            tab: cx.entity().downgrade(),
            cards,
            row_height,
            editor: self.editor.as_ref().map(|editor| editor.parts(cx)),
            replies,
            suggested,
            cannot_ask,
            message_folds: self.message_folds.clone(),
            ground: cx.theme().background,
            asked,
            texts: self.texts.clone(),
            found: (self.page == Page::Conversation).then(|| {
                let matches = &self.in_conversation.matches;
                FoundMarks {
                    found: matches.found.iter().map(|found| found.at).collect(),
                    current: matches.current().map(|found| found.at),
                    held: match (self.held, self.aim) {
                        (Some(HeldAt::Message(thread, index)), Some(aim)) => {
                            Some(((thread, index), aim))
                        }
                        _ => None,
                    },
                    tab: cx.entity().downgrade(),
                    scroll: self.conversation_scroll.clone(),
                }
            }),
        });

        let open_threads = review
            .threads
            .iter()
            .filter(|t| !t.resolved && t.shown())
            .count();
        let unseen = review
            .threads
            .iter()
            .any(|t| t.unseen() > 0 && t.deleted.is_none());
        // The pages' tabs run edge to edge under the agent's, as a row of
        // the same kind; what is under them sits close, with little room
        // around it.
        let tabs = // Submitting is a step of the comparison, so its tab stays on.
            TabBar::new("review-pages")
                .underline()
                .small()
                .pl_2()
                .selected_index(match self.page {
                    Page::Compare | Page::Submit => 0,
                    Page::Conversation => 1,
                    Page::Past => 2,
                })
                .child(
                    TabLabel {
                        title: "Compare".into(),
                        ..TabLabel::default()
                    }
                    .tab(),
                )
                .child(
                    TabLabel {
                        title: "Conversation".into(),
                        badge: u32::try_from(open_threads).ok().filter(|n| *n > 0),
                        attention: unseen,
                    }
                    .tab(),
                )
                .child(
                    TabLabel {
                        title: "Past reviews".into(),
                        badge: u32::try_from(review.reviews.len()).ok().filter(|n| *n > 0),
                        attention: false,
                    }
                    .tab(),
                )
                .on_click(cx.listener(|this, index: &usize, window, cx| {
                    this.page = match *index {
                        1 => Page::Conversation,
                        2 => Page::Past,
                        _ => Page::Compare,
                    };
                    if this.page != Page::Compare {
                        window.focus(&this.page_focus, cx);
                    }
                    cx.notify();
                }));
        let page = |tabs, content: Div| {
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(tabs)
                // The line under the agent's tabs, under these too.
                .child(div().h_px().bg(theme::border()))
                .child(content)
                .into_any_element()
        };
        // Text and controls get room at the sides; the diff runs to the
        // edges.
        let mut column = div().flex_1().min_h_0().flex().flex_col().gap_1().pt_1();

        if self.page == Page::Conversation {
            let filter_now = self.conversation_files.filter_text(cx);
            let filtered = !filter_now.is_empty();
            let deleted = DeletedList {
                count: deleted_count(
                    review
                        .threads
                        .iter()
                        .filter(|t| t.has_deleted() && on_filtered(t, &filter_now))
                        .map(|t| (t, deleted_of(t).len())),
                ),
                open: self.deleted_open.contains(&None),
                cards: deleted_cards,
            };
            let held = match (self.held, self.aim) {
                (Some(HeldAt::Thread(id)), Some(aim)) => Some(Held {
                    card: conversation_card(id),
                    aim,
                    tab: cx.entity().downgrade(),
                    scroll: self.conversation_scroll.clone(),
                }),
                _ => None,
            };
            let list = conversation_page(&drawn, &conversation, &deleted, filtered, held, cx)
                .track_scroll(&self.conversation_scroll)
                .into_any_element();
            let content = column
                .key_context(CONVERSATION_CONTEXT)
                .on_action(cx.listener(|this, _: &FindInConversation, window, cx| {
                    this.focus_conversation_find(window, cx)
                }))
                .on_action(cx.listener(|this, _: &crate::SearchTerminal, window, cx| {
                    this.focus_conversation_find(window, cx)
                }))
                .child(
                    div()
                        .px_2()
                        .flex()
                        .items_center()
                        .gap_2()
                        .children(self.show_files_button(Beside::Conversation, cx))
                        .child(self.conversation_find_bar(cx)),
                )
                .child(self.with_files(
                    Beside::Conversation,
                    &review,
                    self.scroller(list, &self.conversation_scroll, cx),
                    cx,
                ));
            return page(tabs, content);
        }
        if self.page == Page::Past {
            let list = self.past_reviews(&review, &listed_quotes, &drawn, cx);
            let content = column.child(self.scroller(list, &self.past_scroll, cx));
            return page(tabs, content);
        }
        if self.page == Page::Submit {
            let list = self.submit_page(&review, &listed_quotes, &drawn, window, cx);
            // Ctrl-enter submits, from the message or anywhere on the page,
            // as in the other forms.
            let content = column
                .key_context(crate::extension::FORM_CONTEXT)
                .on_action(cx.listener(|this, _: &crate::extension::Submit, _, cx| {
                    let ready = (this.review.read(cx).review.as_ref())
                        .is_some_and(|review| this.cannot_submit(review, cx).is_none());
                    if ready {
                        this.submit(cx);
                    }
                }))
                .child(self.scroller(list, &self.submit_scroll.clone(), cx));
            return page(tabs, content);
        }
        column = column
            .key_context(COMPARE_CONTEXT)
            .on_action(cx.listener(|this, _: &FindInDiff, window, cx| this.open_search(window, cx)))
            .child(div().px_2().child(self.toolbar(&review, busy, cx)))
            .children(self.revert_bar(cx).map(|bar| div().px_2().child(bar)));
        column = column.children(
            self.note_rows(cx)
                .into_iter()
                .map(|row| div().px_2().child(row)),
        );

        // Above the diff: threads on the change as a whole, and those with
        // no place in it.
        let tab = cx.entity().downgrade();
        let mut top = div().flex().flex_col().gap_1().when(!commenting, |top| {
            top.child(
                div()
                    .text_sm()
                    .text_color(theme::fg_dim())
                    .child("Comments are written comparing to Current."),
            )
        });
        // Threads on the change as a whole, and those with no place left in
        // the diff.
        if !panel.is_empty() {
            top = top.child(label("Not in the diff"));
        }
        for id in &panel {
            top = top.child(draw(&drawn, id, false));
        }
        column = column.child(top.px_2());

        let body: AnyElement = match &shown {
            None if busy => div()
                .px_2()
                .text_color(theme::fg_dim())
                .child("Comparing…")
                .into_any_element(),
            None => div()
                .px_2()
                .text_color(theme::fg_dim())
                .child("Nothing to compare yet: the base or the code has not been captured.")
                .into_any_element(),
            Some(shown) if shown.diff.patch.is_empty() && shown.in_full.is_empty() => div()
                .px_2()
                .text_color(theme::fg_dim())
                .child(no_changes(&review, shown))
                .into_any_element(),
            Some(_) if files.is_empty() => div()
                .px_2()
                .text_color(theme::fg_dim())
                .child("No file in the diff matches the filter.")
                .into_any_element(),
            Some(shown) => {
                let annotate = drawn.clone();
                let on_file = tab.clone();
                let on_lines = tab.clone();
                let reading = tab.clone();
                // What a revert could take back, and where: a marker beside
                // each change, and the files that revert whole.
                let can = revertible(&files, shown);
                let revertible_whole = can.whole;
                // A hunk holds much more than is shown, folded: where it
                // starts says nothing; that lines are left out between, does.
                let mut diff = Diff::new(&self.diff)
                    .hunk_separator(DiffHunkSeparator::LineInfo)
                    // Code here is read, marked and copied, so it asks for
                    // the cursor of text rather than of a thing to press.
                    .text_cursor(gpui::CursorStyle::IBeam)
                    .on_line_hover(move |line, _, cx| {
                        if let Some(line) = line {
                            let line = line.clone();
                            reading.update(cx, |this, _| this.reading = Some(line)).ok();
                        }
                    })
                    .annotations(annotations)
                    .span_highlights({
                        let twins = self.split.then_some(&self.twins);
                        let in_file = self
                            .in_file
                            .values()
                            .flat_map(|search| search.matches.highlights(twins));
                        self.matches
                            .highlights(twins)
                            .chain(in_file)
                            .collect::<Vec<_>>()
                    })
                    .render_annotation(move |annotation, _, _| {
                        draw(&annotate, annotation.id_string(), true)
                    });
                // Comments are written on the code the agent works on now.
                if commenting {
                    diff = diff.on_add_annotation(move |range, window, cx| {
                        on_lines
                            .update(cx, |this, cx| this.on_lines(range, window, cx))
                            .ok();
                    });
                }
                // A marker in the lane beside the line each change reaches:
                // what presses it is asked about above the diff, where the
                // answer can be read with the file still in view.
                if !can.markers.is_empty() {
                    let asked = tab.clone();
                    let targets = can.targets;
                    diff = diff.gutter_markers(can.markers).render_gutter_marker(
                        move |marker, _, _| {
                            let Some((what, words)) = targets.get(&marker.id_string()) else {
                                return div().into_any_element();
                            };
                            let (what, words, asked) = (what.clone(), words.clone(), asked.clone());

                            let id = SharedString::from(format!("{}-button", marker.id_string()));
                            marker_button(id, format!("Revert {words}"))
                                .on_click(move |_, _, cx| {
                                    asked
                                        .update(cx, |this, cx| {
                                            this.ask_revert(what.clone(), words.clone(), cx)
                                        })
                                        .ok();
                                })
                                .into_any_element()
                        },
                    );
                }
                let added = review.added_files.clone();
                let whole = review.whole_files.clone();
                // Every unresolved thread on each file, wherever it is shown.
                let unresolved: HashMap<SharedString, usize> = files
                    .iter()
                    .map(|file| {
                        let on_file = |thread: &&Thread| {
                            thread.target.path().is_some_and(|path| names(file, path))
                        };
                        let n = review
                            .threads
                            .iter()
                            .filter(|thread| !thread.resolved && thread.shown())
                            .filter(on_file)
                            .count();
                        (file.path().clone(), n)
                    })
                    .filter(|(_, n)| *n > 0)
                    .collect();
                // Each file's own search open in its title, as it shows it.
                let in_file: HashMap<SharedString, (Entity<InputState>, String, bool)> = self
                    .in_file
                    .iter()
                    .filter(|(_, search)| search.open)
                    .map(|(path, search)| {
                        let typed = !ui::text(&search.input, cx).is_empty();
                        let count = search.matches.count(typed);
                        let none = search.matches.found.is_empty();
                        (path.clone(), (search.input.clone(), count, none))
                    })
                    .collect();
                let on_find = tab.clone();
                // Opening a file for the user to read or edit whole, as the
                // agent has it now.
                let opener = {
                    let review = self.review.read(cx);
                    let host = review.host().clone();
                    (host.opens_files(cx)).then(|| (host, review.agent.clone()))
                };
                let open_errors = self.open_errors.clone();
                let on_open = tab.clone();
                // The library's header, but with a name that can be selected
                // and copied; its own title is plain text.
                diff = diff.render_header(move |file, _, cx| {
                    let path = file.path().clone();
                    let name: SharedString = match (file.original_path(), file.modified_path()) {
                        (Some(old), Some(new)) if old != new => format!("{old} → {new}").into(),
                        _ => path.clone(),
                    };
                    let status = match file.status() {
                        DiffFileStatus::Added => Some("Added file"),
                        DiffFileStatus::Deleted => Some("Deleted file"),
                        DiffFileStatus::Renamed => Some("Renamed"),
                        DiffFileStatus::Copied => Some("Copied"),
                        DiffFileStatus::Conflicted => Some("Conflicts"),
                        _ => None,
                    };
                    let counted = !matches!(
                        file.status(),
                        DiffFileStatus::Unchanged | DiffFileStatus::Conflicted
                    );
                    let counts = format!("+{} −{}", file.additions(), file.deletions());
                    let threads = unresolved.get(&path).map(|n| match n {
                        1 => "1 unresolved thread".to_string(),
                        n => format!("{n} unresolved threads"),
                    });
                    // Part of the header line, not controls set on it.
                    let link = |what: SharedString| {
                        let seen = format!("{what}-file-{path}");
                        div()
                            .id(SharedString::from(seen.clone()))
                            .debug_selector(move || seen.clone())
                            .px_1()
                            .text_xs()
                            .text_color(theme::fg_dim())
                            .cursor_pointer()
                            .hover(|s| s.text_color(theme::accent()))
                            .child(what)
                    };
                    let removable =
                        file.status() == DiffFileStatus::Unchanged && added.contains(path.as_ref());
                    // An added or deleted file is whole already.
                    let wholeable = matches!(
                        file.status(),
                        DiffFileStatus::Modified | DiffFileStatus::Renamed
                    );
                    let is_whole = whole.contains(path.as_ref());
                    let toggle = on_file.clone();
                    let toggled = path.to_string();
                    let (comment, remove) = (on_file.clone(), on_file.clone());
                    let (converse, conversed) = (on_file.clone(), path.clone());
                    let commented = path.clone();
                    let removed = path.to_string();
                    let quiet = |text: SharedString| {
                        div().text_xs().text_color(theme::fg_dim()).child(text)
                    };
                    // The search in the title, while open: a field, its two
                    // steps, where it is and a close. Escape closes it.
                    let find = in_file.get(&path).map(|(input, count, none)| {
                        let typed = !ui::text(input, cx).is_empty();
                        let steps = {
                            let tab = on_find.clone();
                            let searched = path.clone();
                            find_steps(
                                &format!("find-{path}"),
                                [
                                    "Previous match in the file (shift-enter)",
                                    "Next match in the file (enter)",
                                ],
                                *none,
                                move |forward, _, cx| {
                                    tab.update(cx, |this, cx| {
                                        this.step_in_file(&searched, *forward, cx);
                                        cx.notify();
                                    })
                                    .ok();
                                },
                            )
                        };
                        let tab = on_find.clone();
                        let close = {
                            let tab = on_find.clone();
                            let searched = path.clone();
                            icon_button(
                                SharedString::from(format!("find-close-{path}")),
                                "Close (escape)",
                                theme::fg_dim(),
                                theme::fg(),
                            )
                            .child("×")
                            .on_click(move |_, window, cx| {
                                tab.update(cx, |this, cx| {
                                    this.close_file_search(&searched, window, cx)
                                })
                                .ok();
                            })
                        };
                        let searched = path.clone();
                        // In a narrow pane the field gives way, so the
                        // search never runs out of the header.
                        div()
                            .flex()
                            .min_w_0()
                            .items_center()
                            .gap_1()
                            .text_xs()
                            .on_key_down(move |event: &KeyDownEvent, window, cx| {
                                if event.keystroke.key == "escape" {
                                    tab.update(cx, |this, cx| {
                                        this.close_file_search(&searched, window, cx)
                                    })
                                    .ok();
                                    cx.stop_propagation();
                                }
                            })
                            .child(div().w_48().min_w_24().child(ui::field(input)))
                            .child(steps)
                            .child(found_count(count.clone(), typed && *none).min_w_16())
                            .child(close)
                    });
                    let searching = find.is_some();
                    let (opens, opened) = (on_find.clone(), path.clone());
                    let about = div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_2()
                        // Under Conversation, filtered to this file.
                        .when_some(threads.filter(|_| !searching), |row, threads| {
                            row.child(link(threads.into()).on_click(
                                move |_: &ClickEvent, window, cx| {
                                    converse
                                        .update(cx, |this, cx| {
                                            this.conversation_of(&conversed, window, cx)
                                        })
                                        .ok();
                                },
                            ))
                        })
                        .when(counted, |row| row.child(quiet(counts.into())))
                        .when_some(status, |row, status| row.child(quiet(status.into())))
                        .when(!searching, |row| {
                            row.child(link("Find".into()).on_click(move |_, window, cx| {
                                opens
                                    .update(cx, |this, cx| {
                                        this.open_file_search(&opened, window, cx)
                                    })
                                    .ok();
                            }))
                        })
                        .when(wholeable, |row| {
                            let what = if is_whole { "Changes only" } else { "Expand" };
                            row.child(link(what.into()).on_click(move |_, _, cx| {
                                let path = toggled.clone();
                                toggle
                                    .update(cx, |this, cx| {
                                        this.review.update(cx, |review, cx| {
                                            review.set_whole(path, !is_whole, cx)
                                        })
                                    })
                                    .ok();
                            }))
                        })
                        .when_some(
                            opener
                                .clone()
                                .filter(|_| file.status() != DiffFileStatus::Deleted),
                            |row, (host, agent)| {
                                let (tab, opened) = (on_open.clone(), path.clone());
                                row.child(link("Open".into()).on_click(move |_, window, cx| {
                                    let (tab, opened) = (tab.clone(), opened.clone());
                                    host.open_file(
                                        &agent,
                                        opened.to_string(),
                                        Box::new(move |result, cx| {
                                            tab.update(cx, |this, cx| {
                                                match result {
                                                    Ok(()) => this.open_errors.remove(&opened),
                                                    Err(error) => {
                                                        this.open_errors.insert(opened, error)
                                                    }
                                                };
                                                cx.notify();
                                            })
                                            .ok();
                                        }),
                                        window,
                                        cx,
                                    );
                                }))
                            },
                        )
                        .when(
                            !searching && revertible_whole.contains(path.as_ref()),
                            |row| {
                                let tab = on_file.clone();
                                let what = What::File {
                                    path: path.to_string(),
                                };
                                row.child(link("Revert".into()).on_click(move |_, _, cx| {
                                    let words = what.describe(None);
                                    tab.update(cx, |this, cx| {
                                        this.ask_revert(what.clone(), words, cx)
                                    })
                                    .ok();
                                }))
                            },
                        )
                        .when(removable, |row| {
                            row.child(link("Hide".into()).on_click(move |_, _, cx| {
                                let path = removed.clone();
                                remove
                                    .update(cx, |this, cx| {
                                        this.review
                                            .update(cx, |review, cx| review.hide_file(path, cx))
                                    })
                                    .ok();
                            }))
                        })
                        .when(commenting, |row| {
                            row.child(link("Comment".into()).on_click(
                                move |_: &ClickEvent, window, cx| {
                                    let path = commented.clone();
                                    comment
                                        .update(cx, |this, cx| this.on_file(path, window, cx))
                                        .ok();
                                },
                            ))
                        });
                    // The name gives way first, down to an ellipsis after a
                    // few words; past that the controls take a line of their
                    // own rather than squeezing it into a column of letters.
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .w_full()
                        .min_w_0()
                        .gap_x_2()
                        .gap_y_1()
                        .whitespace_nowrap()
                        .child(
                            div()
                                .flex_1()
                                .min_w(rems(10.))
                                .truncate()
                                .font_weight(FontWeight::MEDIUM)
                                .child(ui::selectable(
                                    SharedString::from(format!("name-{path}")),
                                    name,
                                )),
                        )
                        .child(
                            // The search and the rest each wrap as a whole.
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_end()
                                .ml_auto()
                                .min_w_0()
                                .gap_2()
                                .children(find)
                                .child(about),
                        )
                        .when_some(open_errors.get(&path).cloned(), |header, error| {
                            header.child(
                                div()
                                    .w_full()
                                    .text_xs()
                                    .text_color(theme::error())
                                    .whitespace_normal()
                                    .child(error),
                            )
                        })
                });
                diff.into_any_element()
            }
        };
        let diff = div().flex_1().min_h_0().overflow_hidden().child(body);
        let diff = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .when(self.searching, |column| {
                column.child(
                    // Level with the file filter beside it.
                    div().px_2().pb_1().child(self.search_bar(cx)),
                )
            })
            .child(diff);
        let content = column.child(self.with_files(Beside::Compare, &review, diff, cx));
        page(tabs, content)
    }

    /// `content` with `side`'s files beside it, and a footer that hides
    /// them, as the workspace's sidebar has; without, when they are hidden.
    fn with_files(
        &self,
        side: Beside,
        review: &Review,
        content: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let sidebar = self.sidebar(side);
        if !sidebar.shown {
            return content.into_any_element();
        }
        let (id, listed) = match side {
            Beside::Compare => ("review-files", "Changed files"),
            Beside::Conversation => ("conversation-files", "Commented files"),
        };
        let files = div()
            .size_full()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().px_2().child(ui::field(&sidebar.filter)))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(self.files_tree(side, review, cx)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .p_2()
                    .border_t_1()
                    .border_color(theme::border())
                    .child(
                        div()
                            .id(SharedString::from(format!("{id}-hide")))
                            .px_1()
                            .py_0p5()
                            .rounded(theme::CORNER_RADIUS)
                            .text_color(theme::fg_dim())
                            .text_sm()
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::hover_bg()).text_color(theme::fg()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.sidebar_mut(side).shown = false;
                                this.filtered(side, cx);
                                cx.notify();
                            }))
                            .items_center()
                            .group(SharedString::from(format!("{id}-hide")))
                            .child(
                                ui::chevron(ui::Chevron::Left)
                                    .group_hover(SharedString::from(format!("{id}-hide")), |s| {
                                        s.text_color(theme::fg())
                                    }),
                            ),
                    )
                    .child(div().flex_1())
                    .child({
                        // A select box: which files the tree lists.
                        let view = cx.entity();
                        let all = sidebar.all_files;
                        Button::new(SharedString::from(format!("{id}-all")))
                            .outline()
                            .xsmall()
                            .text_xs()
                            .dropdown_caret(true)
                            .label(if all { "All files" } else { listed })
                            .dropdown_menu(move |mut menu, _, _| {
                                for (label, pick) in [(listed, false), ("All files", true)] {
                                    let view = view.clone();
                                    menu =
                                        menu.item(
                                            // Its own text, or the menu's larger
                                            // one, not the box's.
                                            PopupMenuItem::element(move |_, _| {
                                                div().text_xs().child(label)
                                            })
                                            .accessibility_label(label)
                                            .checked(pick == all)
                                            .on_click(move |_, _, cx| {
                                                view.update(cx, |this, cx| {
                                                    let sidebar = this.sidebar_mut(side);
                                                    if sidebar.all_files != pick {
                                                        sidebar.all_files = pick;
                                                        this.show_tree_files(side, cx);
                                                        cx.notify();
                                                    }
                                                });
                                            }),
                                        );
                                }
                                menu
                            })
                    }),
            );
        div()
            .flex_1()
            .min_h_0()
            .child(
                h_resizable(id)
                    .with_state(&sidebar.panel)
                    .child(
                        resizable_panel()
                            .size(gpui::px(240.))
                            .size_range(gpui::px(120.)..gpui::px(600.))
                            .fixed()
                            .child(files),
                    )
                    .child(
                        resizable_panel().child(div().size_full().flex().flex_col().child(content)),
                    ),
            )
            .into_any_element()
    }

    /// The button that shows `side`'s files again, while they are hidden.
    fn show_files_button(&self, side: Beside, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let id = match side {
            Beside::Compare => "review-files",
            Beside::Conversation => "conversation-files",
        };
        (!self.sidebar(side).shown).then(|| {
            button(id)
                .child("Files")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.sidebar_mut(side).shown = true;
                    this.filtered(side, cx);
                    cx.notify();
                }))
        })
    }
}

/// Every file a thread is on, by path.
fn commented_paths(review: &Review) -> BTreeSet<&str> {
    review
        .threads
        .iter()
        .filter(|thread| thread.shown())
        .filter_map(|thread| thread.target.path())
        .collect()
}

/// Whether `thread` is on a file whose path has `filter`, in lower case,
/// in it; with nothing to filter by, every thread is.
fn on_filtered(thread: &Thread, filter: &str) -> bool {
    filter.is_empty()
        || thread
            .target
            .path()
            .is_some_and(|path| path.to_lowercase().contains(filter))
}

/// The threads in the order the Conversation page lists them: the open
/// ones, then those resolved; those on a file `filter` lets through.
fn conversation_order<'a>(review: &'a Review, filter: &str) -> Vec<&'a Thread> {
    let mut threads: Vec<&Thread> = review
        .threads
        .iter()
        .filter(|thread| thread.shown() && on_filtered(thread, filter))
        .collect();
    threads.sort_by_key(|thread| thread.resolved);
    threads
}

/// The card `thread` is drawn as under Conversation.
fn conversation_card(thread: ThreadId) -> SharedString {
    SharedString::from(format!("conversation-{}", thread.0))
}

/// A message holding what is searched for under Conversation: its thread
/// and where in it, and its place on the page.
#[derive(Clone, Copy, Debug, PartialEq)]
struct InMessage {
    at: (ThreadId, usize),
    order: (usize, usize),
}

impl Hit for InMessage {
    type Order = (usize, usize);
    fn order(&self) -> Self::Order {
        self.order
    }
    fn same(&self, other: &Self) -> bool {
        self.at == other.at
    }
}

/// The messages of `review` that have `query` in them, or in the code
/// they suggest, in the order the Conversation page shows them, those on a
/// file `filter` lets through.
fn in_messages(review: &Review, query: &str, match_case: bool, filter: &str) -> Vec<InMessage> {
    if query.is_empty() {
        return Vec::new();
    }
    let has = |text: &str| !occurrences(text, query, match_case).is_empty();
    conversation_order(review, filter)
        .into_iter()
        .enumerate()
        .flat_map(|(place, thread)| {
            thread
                .messages
                .iter()
                .enumerate()
                .filter(|(_, message)| {
                    message.deleted.is_none()
                        && (has(&message.body) || message.suggestion.as_deref().is_some_and(has))
                })
                .map(move |(index, _)| InMessage {
                    at: (thread.id, index),
                    order: (place, index),
                })
                .collect::<Vec<_>>()
        })
        .take(MOST_FOUND)
        .collect()
}

/// `row`, the message `at`, marked if the search found it, the current
/// match more strongly; scrolled to once laid out if it is the message
/// gone to and that is asked for.
fn mark_found(row: Div, at: (ThreadId, usize), marks: &FoundMarks) -> Div {
    let row = if marks.found.contains(&at) {
        row.rounded(theme::CORNER_RADIUS)
            .bg(if marks.current == Some(at) {
                theme::accent().alpha(0.25)
            } else {
                theme::warn().alpha(0.15)
            })
    } else {
        row
    };
    // The oldest new message is held with the rest of its thread, by the
    // thread's card.
    match marks.held {
        Some((held, aim)) if held == at && aim.align != Align::Start => {
            held_at(row, aim, marks.tab.clone(), &marks.scroll)
        }
        _ => row,
    }
}

/// How the Conversation page is held at what was gone to (see
/// [`held_at`]). It is held there as the page is laid out anew, as when a
/// long text's parse comes in, until the user scrolls.
#[derive(Clone, Copy, Debug)]
struct Aim {
    align: Align,
    /// Where the page was last scrolled to, to hold it; only to tell that
    /// the user scrolled: found anywhere else, it was moved by them.
    scrolled_to: Option<gpui::Point<Pixels>>,
}

impl Aim {
    fn new(align: Align) -> Self {
        Self {
            align,
            scrolled_to: None,
        }
    }
}

/// Where on the page what was gone to is held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Align {
    /// Its bottom, however tall: the end of a thread just written in.
    End,
    /// Its top, a line down, if it is not shown whole: a match.
    Top,
    /// Its bottom, with what came before it above; its top if it is taller
    /// than the page: a thread from its oldest new message to its end,
    /// read from that message.
    Start,
}

/// What the Conversation page is held at: a thread's card, or a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeldAt {
    Thread(ThreadId),
    Message(ThreadId, usize),
}

impl HeldAt {
    fn thread(self) -> ThreadId {
        match self {
            Self::Thread(id) | Self::Message(id, _) => id,
        }
    }
}

/// `element`, what the page `scroll` moves is held at as `aim` says, `tab`
/// keeping where it is held: where it is is known only once laid out, so
/// the page is moved to it each time it is drawn, until the user scrolls it.
fn held_at(element: Div, mut aim: Aim, tab: WeakEntity<ReviewTab>, scroll: &ScrollHandle) -> Div {
    let scroll = scroll.clone();
    let measure = gpui::canvas(
        move |bounds, window, cx| {
            let offset = scroll.offset();
            let view = scroll.bounds();
            let whole = bounds.top() >= view.top() && bounds.bottom() <= view.bottom();
            let held = if aim.scrolled_to.is_some_and(|at| at != offset)
                || (aim.scrolled_to.is_none() && aim.align == Align::Top && whole)
            {
                None
            } else {
                let moved = match aim.align {
                    Align::End => end_at_bottom(bounds, &scroll),
                    Align::Start => {
                        let height = bounds.size.height.min(view.size.height);
                        let start = Bounds::new(bounds.origin, size(bounds.size.width, height));
                        end_at_bottom(start, &scroll)
                    }
                    Align::Top => {
                        let y = (offset.y - (bounds.top() - view.top()) + window.line_height())
                            .min(px(0.))
                            .max(-scroll.max_offset().y);
                        scroll.set_offset(point(offset.x, y));
                        y != offset.y
                    }
                };
                if moved {
                    // This frame was laid out where the page was: drawn
                    // again where it is now. A refresh while drawing does
                    // nothing.
                    let tab = tab.clone();
                    window.on_next_frame(move |_, cx| {
                        tab.update(cx, |_, cx| cx.notify()).ok();
                    });
                }
                aim.scrolled_to = Some(scroll.offset());
                Some(aim)
            };
            tab.update(cx, |tab, _| tab.aim = held).ok();
        },
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full();
    element.relative().child(measure)
}

/// Scroll the page `scroll` moves so `bounds` ends at its bottom, as far
/// as it scrolls; whether that moved it.
fn end_at_bottom(bounds: Bounds<Pixels>, scroll: &ScrollHandle) -> bool {
    let offset = scroll.offset();
    let y = (offset.y + scroll.bounds().bottom() - bounds.bottom())
        .min(px(0.))
        .max(-scroll.max_offset().y);
    if y == offset.y {
        return false;
    }
    scroll.set_offset(point(offset.x, y));
    true
}

/// The card the Conversation page is held with its end at the bottom, how,
/// and the page's scroll.
struct Held {
    card: SharedString,
    aim: Aim,
    tab: WeakEntity<ReviewTab>,
    scroll: ScrollHandle,
}

/// Every thread, as `conversation` lists them by card: the open ones,
/// then under a label those resolved, `held`'s end at the page's bottom;
/// then what was deleted.
fn conversation_page(
    drawn: &Rc<Drawn>,
    conversation: &[(SharedString, bool)],
    deleted: &DeletedList,
    filtered: bool,
    mut held: Option<Held>,
    cx: &mut Context<ReviewTab>,
) -> Stateful<Div> {
    let mut list = div()
        .id("conversation")
        .px_2()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap_2();
    if conversation.is_empty() {
        list = list.child(div().text_color(theme::fg_dim()).child(if filtered {
            "No thread is on a file the filter matches."
        } else {
            "No comment has been written yet."
        }));
    }
    let mut resolved_label = false;
    for (id, resolved) in conversation {
        if *resolved && !resolved_label {
            list = list.child(label("Resolved"));
            resolved_label = true;
        }
        let card = draw(drawn, id, false);
        list = list.child(match held.take_if(|held| held.card == *id) {
            Some(held) => {
                held_at(div().child(card), held.aim, held.tab, &held.scroll).into_any_element()
            }
            None => card,
        });
    }
    list.children(deleted_section(drawn, deleted, None, cx))
}

/// What a Deleted section lists: how much was deleted, whether it is
/// unfolded, and its cards when it is.
struct DeletedList {
    /// The threads deleted, and the messages deleted in the rest.
    count: (usize, usize),
    open: bool,
    cards: Vec<SharedString>,
}

/// How many threads of `deleted` were deleted, and how many messages in
/// the others, each as a Deleted section shows it.
fn deleted_count<'a>(deleted: impl IntoIterator<Item = (&'a Thread, usize)>) -> (usize, usize) {
    deleted.into_iter().fold(
        (0, 0),
        |(threads, messages), (thread, shown)| match thread.deleted {
            Some(_) => (threads + 1, messages),
            None => (threads, messages + shown),
        },
    )
}

/// The Deleted section of the Conversation page (`review` none) or of a
/// past review: a heading that folds it, then its cards. Nothing when
/// nothing was deleted.
fn deleted_section(
    drawn: &Rc<Drawn>,
    deleted: &DeletedList,
    review: Option<ReviewId>,
    cx: &mut Context<ReviewTab>,
) -> Option<Div> {
    let count = match deleted.count {
        (0, 0) => return None,
        (1, 0) => "1 thread".to_string(),
        (0, 1) => "1 message".to_string(),
        (threads, 0) => format!("{threads} threads"),
        (0, messages) => format!("{messages} messages"),
        (threads, messages) => format!(
            "{threads} thread{}, {messages} message{}",
            if threads == 1 { "" } else { "s" },
            if messages == 1 { "" } else { "s" },
        ),
    };
    let key = match review {
        None => "deleted-fold".to_string(),
        Some(id) => format!("deleted-fold-{}", id.0),
    };
    let open = deleted.open;
    let heading = ui::control(SharedString::from(key.clone()))
        .debug_selector(|| key)
        .flex()
        .gap_2()
        .text_color(theme::fg_dim())
        .items_center()
        .hover(|s| s.bg(theme::hover_bg()))
        .child(ui::fold_chevron(open))
        .child("Deleted")
        .child(count)
        .on_click(cx.listener(move |this, _, _, cx| {
            if !this.deleted_open.remove(&review) {
                this.deleted_open.insert(review);
            }
            cx.notify();
        }));
    let mut section = div().flex().flex_col().gap_2().child(heading);
    if open {
        for id in &deleted.cards {
            section = section.child(draw(drawn, id, false));
        }
    }
    Some(section)
}

/// The card `thread` is drawn as in past review `review`'s Deleted section.
fn past_deleted_card(review: ReviewId, thread: ThreadId) -> SharedString {
    SharedString::from(format!("past-deleted-{}-{}", review.0, thread.0))
}

/// The messages of `thread` not deleted, as a card shows them.
fn not_deleted(thread: &Thread) -> Vec<(usize, Message, bool)> {
    thread
        .messages
        .iter()
        .cloned()
        .enumerate()
        .filter(|(_, message)| message.deleted.is_none())
        .map(|(index, message)| (index, message, false))
        .collect()
}

/// What a Deleted section shows of `thread`: all of a thread deleted, else
/// the messages deleted in it.
fn deleted_of(thread: &Thread) -> Vec<(usize, Message, bool)> {
    thread
        .messages
        .iter()
        .cloned()
        .enumerate()
        .filter(|(_, message)| thread.deleted.is_some() || message.deleted.is_some())
        .map(|(index, message)| (index, message, false))
        .collect()
}

/// The threads no longer on the code compared: shown under Conversation
/// only.
fn detached(shown: Option<&Shown>) -> HashSet<ThreadId> {
    shown
        .into_iter()
        .flat_map(|shown| &shown.anchors)
        .filter(|(_, anchor)| matches!(anchor, Anchor::Outdated { .. }))
        .map(|(id, _)| *id)
        .collect()
}

/// What review `id` shows of each thread it has messages in, and how many
/// of those are its own: from its first message on, with the agent's
/// answers, up to the next review's.
fn section(review: &Review, id: ReviewId) -> (Vec<(&Thread, Vec<(usize, Message, bool)>)>, usize) {
    let mut count = 0;
    let threads = in_section(review, id)
        .filter(|(thread, _)| thread.deleted.is_none())
        .filter_map(|(thread, shown)| {
            let shown: Vec<_> = shown
                .into_iter()
                .filter(|(_, message, _)| message.deleted.is_none())
                .collect();
            count += shown
                .iter()
                .filter(|(_, m, _)| m.by == By::Review(id))
                .count();
            (!shown.is_empty()).then_some((thread, shown))
        })
        .collect();
    (threads, count)
}

/// What review `id` showed of each thread and was deleted since: all of
/// a thread deleted, else the messages deleted in it.
fn deleted_in_section(
    review: &Review,
    id: ReviewId,
) -> Vec<(&Thread, Vec<(usize, Message, bool)>)> {
    in_section(review, id)
        .filter_map(|(thread, shown)| {
            let shown: Vec<_> = shown
                .into_iter()
                .filter(|(_, message, _)| thread.deleted.is_some() || message.deleted.is_some())
                .collect();
            (!shown.is_empty()).then_some((thread, shown))
        })
        .collect()
}

/// Every thread review `id` has messages in, deleted or not, with what it
/// shows of it: from its first message on, with the agent's answers, up
/// to the next review's.
fn in_section(
    review: &Review,
    id: ReviewId,
) -> impl Iterator<Item = (&Thread, Vec<(usize, Message, bool)>)> {
    let ours = move |message: &Message| message.by == By::Review(id);
    review.threads.iter().filter_map(move |thread| {
        let start = thread.messages.iter().position(ours)?;
        let shown = thread.messages[start..]
            .iter()
            .take_while(|m| ours(m) || m.by == By::Agent)
            .enumerate()
            .map(|(at, message)| (start + at, message.clone(), false))
            .collect();
        Some((thread, shown))
    })
}

fn no_changes(review: &Review, shown: &Shown) -> String {
    format!(
        "No changes from {} to {} (code as of {}).",
        point_label(review, &review.view.from).to_lowercase(),
        point_label(review, &review.view.to).to_lowercase(),
        utc(shown.taken)
    )
}

/// A point as the compare boxes name it.
fn point_label(review: &Review, point: &Point) -> String {
    match point {
        Point::Base => match &review.base.resolved {
            Some(base) => format!("Base ({})", base.label),
            None => "Base".into(),
        },
        Point::Ref(name) => format!("Ref {name}"),
        Point::Review(id) => format!("Review {}", id.0),
        Point::LastReview => match review.reviews.last() {
            Some(last) => format!("Last review (Review {})", last.id.0),
            None => "Last review".into(),
        },
        Point::Current => "Current".into(),
    }
}

fn option(review: &Review, point: Point) -> PointOption {
    PointOption {
        label: point_label(review, &point).into(),
        point,
    }
}

/// What the To box offers: the points after the one compared from, the
/// current code first.
pub fn to_points(review: &Review) -> Vec<PointOption> {
    let after = review.order(&review.view.from);
    let mut points = vec![option(review, Point::Current)];
    if let Point::Ref(_) = &review.view.to {
        points.push(option(review, review.view.to.clone()));
    }
    points.extend(
        review
            .reviews
            .iter()
            .rev()
            .map(|sent| Point::Review(sent.id))
            .filter(|point| review.order(point) > after)
            .map(|point| option(review, point)),
    );
    points
}

#[derive(Clone, Debug, PartialEq)]
pub struct PointOption {
    label: SharedString,
    point: Point,
}

impl SelectItem for PointOption {
    type Value = Point;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.point
    }
}

/// The points a compare box offers, narrowed by what is typed in its
/// search, which is also offered as a ref of its own.
#[derive(Clone, Debug, Default, PartialEq)]
struct PointList {
    all: Vec<PointOption>,
    shown: Vec<PointOption>,
}

impl PointList {
    fn new(all: Vec<PointOption>) -> Self {
        Self {
            shown: all.clone(),
            all,
        }
    }
}

/// `all` narrowed to what `query` names, led by `query` itself as a ref.
pub fn matching(all: &[PointOption], query: &str) -> Vec<PointOption> {
    let query = query.trim();
    if query.is_empty() {
        return all.to_vec();
    }
    let lower = query.to_lowercase();
    let mut shown: Vec<PointOption> = all
        .iter()
        .filter(|option| option.label.to_lowercase().contains(&lower))
        .cloned()
        .collect();
    let typed = Point::Ref(query.to_string());
    if !shown.iter().any(|option| option.point == typed) {
        shown.insert(
            0,
            PointOption {
                label: format!("Ref {query}").into(),
                point: typed,
            },
        );
    }
    shown
}

impl SelectDelegate for PointList {
    type Item = PointOption;

    fn items_count(&self, _: usize) -> usize {
        self.shown.len()
    }

    fn item(&self, ix: IndexPath) -> Option<&Self::Item> {
        self.shown.get(ix.row)
    }

    fn position<V>(&self, value: &V) -> Option<IndexPath>
    where
        Self::Item: SelectItem<Value = V>,
        V: PartialEq,
    {
        self.shown
            .iter()
            .position(|option| option.value() == value)
            .map(|ix| IndexPath::default().row(ix))
    }

    fn perform_search(&mut self, query: &str, _: &mut Window, _: &mut App) -> gpui::Task<()> {
        self.shown = matching(&self.all, query);
        gpui::Task::ready(())
    }
}

type PointSelect = SelectState<PointList>;

/// Where the From box compares from: a base, which it also makes the
/// review's base, or another point.
#[derive(Clone, Debug, PartialEq)]
pub enum Start {
    Base(Base),
    Point(Point),
}

/// What the From box shows picked. Without a pull request, its base is
/// the default branch, as the base is then found.
fn start_of(review: &Review, pull_request: bool) -> Start {
    match (&review.view.from, &review.base.base) {
        (Point::Base, Base::PullRequest) if !pull_request => Start::Base(Base::DefaultBranch),
        (Point::Base, base) => Start::Base(base.clone()),
        (point, _) => Start::Point(point.clone()),
    }
}

/// Whether `base` is measured from the latest common commit as the From
/// box shows it: as picked when it is the base, else as by default.
fn shown_common(review: &Review, base: &Base) -> bool {
    if review.base.base == *base {
        review.base.common()
    } else {
        base.common_by_default()
    }
}

/// A choice the From box offers: its name, and what kind of choice it is
/// when the name alone does not say.
#[derive(Clone, Debug, PartialEq)]
pub struct FromOption {
    label: SharedString,
    hint: Option<SharedString>,
    start: Start,
    /// For a branch: whether it is measured from the latest commit it
    /// shares with the agent's, which its button turns on and off.
    common: Option<bool>,
    /// Whose base the button sets.
    owner: Option<WeakEntity<AgentReview>>,
}

impl FromOption {
    fn base(label: impl Into<SharedString>, hint: Option<SharedString>, base: Base) -> Self {
        Self {
            label: label.into(),
            hint,
            start: Start::Base(base),
            common: None,
            owner: None,
        }
    }

    /// A branch, which can be measured from the latest common commit.
    fn branch(
        review: &Review,
        label: impl Into<SharedString>,
        hint: Option<SharedString>,
        base: Base,
    ) -> Self {
        Self {
            common: Some(shown_common(review, &base)),
            ..Self::base(label, hint, base)
        }
    }

    fn point(review: &Review, point: Point) -> Self {
        Self {
            label: point_label(review, &point).into(),
            hint: None,
            start: Start::Point(point),
            common: None,
            owner: None,
        }
    }

    /// The button that measures it from the latest common commit, or as
    /// it is: lit when on. Pressing it picks the branch too.
    fn common_button(&self) -> Option<Stateful<Div>> {
        let (Some(on), Start::Base(base)) = (self.common, &self.start) else {
            return None;
        };
        let owner = self.owner.clone();
        let base = base.clone();
        let tint = if on { theme::accent() } else { theme::fg_dim() };
        let id: SharedString = format!("common-{}", self.label).into();
        Some(
            icon_button(id, "Latest common commit", tint, theme::fg())
                .ml_auto()
                .mr_1()
                .child(
                    gpui::svg()
                        .path("icons/git-merge.svg")
                        .size_3()
                        .text_color(tint),
                )
                .on_click(move |_, _, cx| {
                    // Not a click on the row, which would pick it as it is.
                    cx.stop_propagation();
                    if let Some(owner) = owner.as_ref().and_then(WeakEntity::upgrade) {
                        let base = base.clone();
                        owner.update(cx, |review, cx| review.compare_from_base(base, !on, cx));
                    }
                }),
        )
    }
}

impl SelectItem for FromOption {
    type Value = Start;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn render(&self, _: &mut Window, _: &mut App) -> impl IntoElement {
        div()
            .flex()
            .w(px(FROM_ROW_WIDTH))
            .items_center()
            .gap_2()
            .child(div().flex_none().child(self.label.clone()))
            .children(self.hint.clone().map(|hint| {
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(theme::fg_dim())
                    .child(hint)
            }))
            .children(self.common_button())
    }

    fn value(&self) -> &Self::Value {
        &self.start
    }
}

/// The From box's last section, after the usual bases and the reviews.
const BRANCHES: usize = 2;

/// What the From box offers, in three sections split by lines: the bases
/// people usually mean, the reviews sent, newest first, and every branch
/// not already among the first. What is typed in its search narrows them
/// all, and is offered as a ref of its own.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FromList {
    all: [Vec<FromOption>; 3],
    shown: [Vec<FromOption>; 3],
}

impl FromList {
    /// What is picked is offered too, even a ref that is no branch. The
    /// pull request's base only when there is one: `pull_request`, the
    /// branch it goes into.
    pub fn new(
        review: &Review,
        default_branch: Option<&str>,
        upstream: Option<&str>,
        pull_request: Option<&str>,
        branches: &[String],
    ) -> Self {
        let base = &review.base.base;
        let mut favorites = Vec::new();
        if let Some(branch) = pull_request {
            // As found, when it is the base: the copy here or origin's.
            let label = match (base, &review.base.resolved) {
                (Base::PullRequest, Some(resolved)) => resolved.label.clone(),
                _ => branch.to_string(),
            };
            favorites.push(FromOption::branch(
                review,
                "PR base",
                Some(label.into()),
                Base::PullRequest,
            ));
        }
        favorites.push(FromOption::branch(
            review,
            default_branch.unwrap_or("Default branch"),
            Some("default branch".into()),
            Base::DefaultBranch,
        ));
        // Kept while picked, though the branch no longer tracks one.
        if upstream.is_some() || *base == Base::Upstream {
            favorites.push(FromOption::branch(
                review,
                upstream.unwrap_or("Upstream"),
                Some("upstream".into()),
                Base::Upstream,
            ));
        }
        favorites.push(FromOption::base(
            "HEAD",
            Some("uncommitted changes".into()),
            Base::Head,
        ));

        // Whichever review is the newest: keeps the changes since the last
        // review in sight as reviews go on.
        let mut reviews = Vec::new();
        if !review.reviews.is_empty() {
            reviews.push(FromOption::point(review, Point::LastReview));
        }
        reviews.extend(
            review
                .reviews
                .iter()
                .rev()
                .map(|sent| FromOption::point(review, Point::Review(sent.id))),
        );

        // Without a branch of its name here, the default branch is
        // origin's copy.
        let default_here = default_branch.map(|name| {
            if branches.iter().any(|branch| branch == name) {
                name.to_string()
            } else {
                format!("origin/{name}")
            }
        });
        let mut rest: Vec<FromOption> = branches
            .iter()
            .filter(|branch| Some(branch.as_str()) != upstream)
            .filter(|branch| Some(*branch) != default_here.as_ref())
            .map(|branch| {
                FromOption::branch(review, branch.clone(), None, Base::Ref(branch.clone()))
            })
            .collect();
        if let Base::Ref(name) = base {
            if !rest
                .iter()
                .any(|option| option.start == Start::Base(base.clone()))
            {
                rest.insert(
                    0,
                    FromOption::base(name.clone(), Some("ref".into()), base.clone()),
                );
            }
        }
        // A ref compared from as it is, not as a base: set by an agent.
        if let Point::Ref(_) = &review.view.from {
            rest.insert(0, FromOption::point(review, review.view.from.clone()));
        }
        let all = [favorites, reviews, rest];
        Self {
            shown: all.clone(),
            all,
        }
    }

    /// With buttons that set `owner`'s base.
    pub fn owned_by(mut self, owner: WeakEntity<AgentReview>) -> Self {
        for option in self.all.iter_mut().chain(&mut self.shown).flatten() {
            option.owner = Some(owner.clone());
        }
        self
    }

    /// Narrowed to what `query` names, then `query` itself as a ref unless
    /// a choice is called that: last, so enter picks a branch it names.
    fn search(&mut self, query: &str) {
        let query = query.trim();
        let lower = query.to_lowercase();
        self.shown = self.all.clone().map(|section| {
            section
                .into_iter()
                .filter(|option| option.label.to_lowercase().contains(&lower))
                .collect()
        });
        let named = self
            .all
            .iter()
            .flatten()
            .any(|option| option.label == query);
        if !query.is_empty() && !named {
            self.shown[BRANCHES].push(FromOption::base(
                query.to_string(),
                Some("ref".into()),
                Base::Ref(query.to_string()),
            ));
        }
    }

    /// The sections with rows, as the list sees them: the list highlights
    /// its first section's first row as a search narrows it, so enter picks
    /// the first match even when nothing among the usual bases is one.
    fn sections(&self) -> impl Iterator<Item = &Vec<FromOption>> {
        self.shown.iter().filter(|section| !section.is_empty())
    }
}

impl SelectDelegate for FromList {
    type Item = FromOption;

    fn sections_count(&self, _: &App) -> usize {
        self.sections().count()
    }

    fn items_count(&self, section: usize) -> usize {
        self.sections().nth(section).map_or(0, Vec::len)
    }

    fn item(&self, ix: IndexPath) -> Option<&Self::Item> {
        self.sections().nth(ix.section)?.get(ix.row)
    }

    fn position<V>(&self, value: &V) -> Option<IndexPath>
    where
        Self::Item: SelectItem<Value = V>,
        V: PartialEq,
    {
        self.sections().enumerate().find_map(|(section, options)| {
            let row = options.iter().position(|option| option.value() == value)?;
            Some(IndexPath::default().section(section).row(row))
        })
    }

    fn perform_search(&mut self, query: &str, _: &mut Window, _: &mut App) -> gpui::Task<()> {
        self.search(query);
        gpui::Task::ready(())
    }

    /// The line between a section and the one above it, as its header.
    /// The list gives every header the height the first one's has, which
    /// is none, so the line is drawn over the edge of the rows, taking no
    /// room.
    fn render_section_header(
        &self,
        section: usize,
        _: &mut Window,
        _: &mut App,
    ) -> Option<AnyElement> {
        (section > 0).then(|| {
            div()
                .h_0()
                .relative()
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h_px()
                        .bg(theme::border()),
                )
                .into_any_element()
        })
    }
}

type FromSelect = SelectState<FromList>;

/// Ten rows of the From box, its search field aside: a row is the small
/// size's line and padding, and the list is padded 4px above and below.
const FROM_MENU_HEIGHT: gpui::Rems = gpui::Rems(10. * 1.6875 + 0.5);

const FROM_MENU_WIDTH: f32 = 320.;

/// What a row of the From box holds, its tick aside: the menu less the
/// row's padding, the tick and the gap before it, and the list's border.
/// The select sizes a row's content to fit it, so a row that is to put
/// something at its end says how wide it is.
const FROM_ROW_WIDTH: f32 = FROM_MENU_WIDTH - 2. * 8. - 12. - 4. - 2. * 4.;

/// Put what `id` draws at `place`: a thread's `card`, or the editor.
fn push(
    annotations: &mut Vec<DiffAnnotation>,
    panel: &mut Vec<SharedString>,
    cards: &mut HashMap<SharedString, Card>,
    id: SharedString,
    place: Place,
    card: Option<Card>,
) {
    match place {
        Place::Line(position) => annotations.push(DiffAnnotation::line(id.clone(), position)),
        Place::File(path) => annotations.push(DiffAnnotation::file(id.clone(), path)),
        Place::Panel => panel.push(id.clone()),
    }
    if let Some(card) = card {
        cards.insert(id, card);
    }
}

trait IdString {
    fn id_string(&self) -> SharedString;
}

impl IdString for DiffAnnotation {
    fn id_string(&self) -> SharedString {
        match self.id() {
            gpui::ElementId::Name(name) => name.clone(),
            other => other.to_string().into(),
        }
    }
}

impl IdString for DiffGutterMarker {
    fn id_string(&self) -> SharedString {
        match self.id() {
            gpui::ElementId::Name(name) => name.clone(),
            other => other.to_string().into(),
        }
    }
}

/// What a revert can take back, as a comparison stands: the marker to draw
/// on each of its changes and what pressing it reverts, and the files that
/// revert whole.
struct Revertible {
    markers: Vec<DiffGutterMarker>,
    /// By the id a marker is given: what it reverts, and the words naming
    /// it in the confirm over the diff.
    targets: HashMap<SharedString, (What, String)>,
    /// The paths a revert of the whole file is offered for.
    whole: HashSet<String>,
}

/// What `revert` could take back in `shown`, marked where the diff named
/// `files` shows it. A rename has nothing to mark, and is not offered whole
/// either: which of its two paths to write, and what becomes of the name it
/// had, is not ours to guess. Nor is a path one side kept no copy of: the
/// comparison does not know what was there.
fn revertible(files: &[DiffFile], shown: &Shown) -> Revertible {
    let mut out = Revertible {
        markers: Vec::new(),
        targets: HashMap::new(),
        whole: HashSet::new(),
    };
    let renamed = |path: &str| {
        shown
            .diff
            .files
            .iter()
            .any(|file| file.renamed_from.is_some() && names_of(file, path))
    };
    for file in &shown.diff.files {
        if !renamed(&file.path) {
            out.whole.insert(file.path.clone());
        }
    }
    for (path, changes) in &shown.diff.changes {
        // The name the diff shows this file by: a rename is skipped, but a
        // file's own path may still be spelled another way by the view.
        let Some(file) = files.iter().find(|file| names(file, path)) else {
            continue;
        };
        if file.original_path().is_some_and(|was| was.as_ref() != path) {
            continue;
        }
        let shown_path = file.path().clone();
        for (number, change) in changes.iter().enumerate() {
            // A change with lines of its own in the code is marked on the
            // first of them; one that only took lines out, on the first of
            // the base's it gives back.
            let (side, line) = match change.to_lines.is_empty() {
                false => (DiffSide::Modified, change.to_start),
                true => (DiffSide::Original, change.from_start),
            };
            let what = What::Change {
                path: path.clone(),
                change: number,
            };
            let words = what.describe(Some(revert::lines_of(change)));
            let id = SharedString::from(format!("revert-{path}-{number}"));
            out.markers.push(
                DiffGutterMarker::new(
                    id.clone(),
                    DiffLinePosition::new(shown_path.clone(), side, line),
                )
                .with_label(words.clone()),
            );
            out.targets.insert(id, (what, words));
        }
    }
    out
}

/// Whether `path` is one of the two names a rename's diff entry goes by.
fn names_of(file: &FileChange, path: &str) -> bool {
    file.path == path || file.renamed_from.as_deref() == Some(path)
}

/// Where a thread anchored at `anchor` is in the code compared: its file
/// there, and its first line when it is on lines. An outdated thread has
/// none: the lines it was written on are not the ones there now.
fn in_comparison(
    files: &[DiffFile],
    anchor: Option<&Anchor>,
) -> Option<(SharedString, Option<DiffLinePosition>)> {
    let (path, line) = match anchor? {
        Anchor::Lines {
            side, path, start, ..
        } => (path, Some((*side, *start))),
        Anchor::File { path } => (path, None),
        Anchor::Overall | Anchor::Outdated { .. } => return None,
    };
    let file = files.iter().find(|file| names(file, path))?.path().clone();
    let line =
        line.map(|(side, line)| DiffLinePosition::new(file.clone(), side_of(side), line as usize));
    Some((file, line))
}

/// Where a comment is, as its card heads it: the file, and the lines in it.
fn location(target: &Target) -> String {
    match target {
        Target::Lines {
            path, start, end, ..
        } if start == end => format!("{path}:{start}"),
        Target::Lines {
            path, start, end, ..
        } => format!("{path}:{start}–{end}"),
        Target::File { path } => path.clone(),
        Target::Overall => "Overall".into(),
    }
}

/// The editor: what is being written, and Add to review (Save, for a draft
/// being edited), Comment now (sent at once) and Cancel.
fn editor(drawn: &Rc<Drawn>) -> AnyElement {
    match &drawn.editor {
        Some(parts) => editor_of(drawn, parts, None),
        None => div().into_any_element(),
    }
}

/// The editor `parts` are of, with `trailing` at the end of its buttons. A
/// reply, always there, has no Cancel, and its Comment now spins while the
/// thread waits for the agent's answer: still to be pressed again.
fn editor_of(drawn: &Rc<Drawn>, parts: &EditorParts, trailing: Option<AnyElement>) -> AnyElement {
    let (what, input) = (&parts.what, &parts.input);
    let which = what.which();
    let key = match which {
        Which::Opened => "editor".to_string(),
        Which::Reply(id) => format!("reply-{}", id.0),
    };
    let id = |name: &str| SharedString::from(format!("{key}-{name}"));
    let waiting = match which {
        Which::Reply(thread) => drawn.asked.get(&thread).is_some_and(|asked| asked.busy()),
        Which::Opened => false,
    };
    let editing = matches!(what, Writing::Edit(..));
    let (ask, comment, cancel) = (drawn.tab.clone(), drawn.tab.clone(), drawn.tab.clone());
    let suggest = drawn.tab.clone();
    let mut buttons = div().flex().items_center().gap_1();
    if let Some(confirming) = parts.confirming {
        // What was written is gone once done: asked first, in place of the
        // buttons.
        let (confirm, keep) = (drawn.tab.clone(), drawn.tab.clone());
        let (question, action) = match confirming {
            Confirm::Discard => ("Discard what you wrote?", "Discard"),
            Confirm::DropSuggestion => ("Drop the code you changed?", "Drop"),
        };
        buttons = buttons
            .child(div().text_sm().child(question))
            .child(
                button(id("confirm"))
                    .debug_selector({
                        let id = id("confirm");
                        move || id.to_string()
                    })
                    .text_color(theme::error())
                    .child(action)
                    .on_click(move |_, window, cx| {
                        confirm
                            .update(cx, |this, cx| match confirming {
                                Confirm::Discard => this.cancel(which, cx),
                                Confirm::DropSuggestion => {
                                    this.toggle_suggestion(which, window, cx)
                                }
                            })
                            .ok();
                    }),
            )
            .child(
                button(id("keep"))
                    .debug_selector({
                        let id = id("keep");
                        move || id.to_string()
                    })
                    .child("Keep writing")
                    .on_click(move |_, _, cx| {
                        keep.update(cx, |this, cx| this.keep_writing(which, cx))
                            .ok();
                    }),
            );
    } else {
        buttons = buttons.child(
            button(id("comment"))
                .debug_selector({
                    let id = id("comment");
                    move || id.to_string()
                })
                .child(if editing { "Save" } else { "Add to review" })
                .on_click(move |_, _, cx| {
                    comment
                        .update(cx, |this, cx| this.save(which, false, cx))
                        .ok();
                }),
        );
        // Sent at once: the agent replies, or makes the change it asks for.
        let comment_now = || {
            div()
                .flex()
                .items_center()
                .gap_1()
                .when(waiting, |label| label.child(thread::spinner()))
                .child("Comment now")
        };
        buttons = buttons
            .child(match drawn.cannot_ask {
                None => button(id("ask"))
                    .debug_selector({
                        let id = id("ask");
                        move || id.to_string()
                    })
                    .child(comment_now())
                    .on_click(move |_, _, cx| {
                        ask.update(cx, |this, cx| this.save(which, true, cx)).ok();
                    }),
                Some(why) => unavailable(ui::control(id("ask")).child(comment_now()), why),
            })
            .when(which == Which::Opened, |buttons| {
                buttons.child(
                    button(id("cancel"))
                        .debug_selector({
                            let id = id("cancel");
                            move || id.to_string()
                        })
                        .child("Cancel")
                        .on_click(move |_, _, cx| {
                            cancel.update(cx, |this, cx| this.cancel(which, cx)).ok();
                        }),
                )
            })
            .when(parts.suggestible || trailing.is_some(), |buttons| {
                buttons.child(div().flex_1())
            })
            .when(parts.suggestible, |buttons| {
                buttons.child(
                    button(id("suggest"))
                        .debug_selector({
                            let id = id("suggest");
                            move || id.to_string()
                        })
                        .child(if parts.suggestion.is_some() {
                            "No suggestion"
                        } else {
                            "Suggest change"
                        })
                        .on_click(move |_, window, cx| {
                            suggest
                                .update(cx, |this, cx| this.toggle_suggestion(which, window, cx))
                                .ok();
                        }),
                )
            });
    }
    buttons = buttons.children(trailing);
    // Room enough around the field for its focus ring to stay inside
    // whatever holds the editor.
    div()
        .debug_selector(|| key)
        .p_1()
        .flex()
        .flex_col()
        .gap_1()
        .child(ui::field(input))
        .when_some(parts.suggestion.as_ref(), |column, code| {
            // As many rows as it has, within reason, and one to spare.
            let rows = parts.suggestion_rows.clamp(1, 24) + 1;
            column
                .child(label("Suggested code, in place of the lines"))
                .child(
                    CodeEditor::new(code)
                        .bordered(true)
                        .h(drawn.row_height * (rows as f32 * 1.25) + gpui::px(8.)),
                )
        })
        .child(buttons)
        .into_any_element()
}

/// What a message of card `card` is held under in [`ReviewTab::texts`].
fn body_id(card: &str, index: usize) -> SharedString {
    SharedString::from(format!("{card}-{index}-body"))
}

/// A thread or the editor, as the diff or the panel shows it.
fn draw(drawn: &Rc<Drawn>, id: impl AsRef<str>, in_diff: bool) -> AnyElement {
    let id = id.as_ref();
    if id == "editor" {
        return editor(drawn);
    }
    let Some(card) = drawn.cards.get(id) else {
        return div().into_any_element();
    };
    thread_card(drawn, id, card, in_diff)
}

/// A thread, the same wherever it is shown: its headline, which folds it,
/// then the messages `card` picks; with what acts on it where it is live.
fn thread_card(drawn: &Rc<Drawn>, id: &str, card: &Card, in_diff: bool) -> AnyElement {
    let thread = card.thread;
    let tab = |drawn: &Rc<Drawn>| drawn.tab.clone();
    let fold = tab(drawn);
    let folded = card.folded;
    let key = SharedString::from(id.to_string());
    let mut heading = thread::heading(
        format!("{id}-fold"),
        card.heading.clone(),
        folded,
        move |_, _, cx| {
            fold.update(cx, |this, cx| {
                this.fold_by_hand(key.clone(), !folded);
                cx.notify();
            })
            .ok();
        },
    );
    heading = heading.child("·");
    heading = if card.goes_to {
        let go = tab(drawn);
        heading.child(
            div()
                .id(SharedString::from(format!("{id}-go")))
                .debug_selector(|| format!("{id}-go"))
                .cursor_pointer()
                .text_color(theme::fg())
                .hover(|s| s.text_color(theme::accent()).underline())
                .child(card.location.clone())
                .on_click(move |_, window, cx| {
                    go.update(cx, |this, cx| this.go_to_thread(thread, window, cx))
                        .ok();
                }),
        )
    } else {
        heading.child(div().text_color(theme::fg()).child(card.location.clone()))
    };
    if card.resolved {
        heading = heading.child("resolved");
    }
    if card.restorable && card.deleted {
        heading = heading.child(div().text_color(theme::error()).child("deleted"));
    }
    if let Some((reason, _)) = &card.outdated {
        heading = heading.child(div().text_color(theme::warn()).child(match reason {
            Outdated::Changed => "outdated: the lines changed",
            Outdated::FileGone => "outdated: the file is gone",
            Outdated::NotComparable => "outdated: the file is not compared",
        }));
    }
    if card.unseen > 0 && card.live {
        let seen = tab(drawn);
        // Under Conversation, where every message is, it goes to them.
        let go = drawn.found.is_some();
        heading = heading.child(
            div()
                .id(SharedString::from(format!("{id}-seen")))
                .debug_selector(|| format!("{id}-seen"))
                .text_color(theme::accent())
                .cursor_pointer()
                .child(format!("{} new", card.unseen))
                .on_click(move |_, _, cx| {
                    seen.update(cx, |this, cx| {
                        if go {
                            this.go_to_unseen(thread, cx);
                        } else {
                            this.review
                                .update(cx, |review, cx| review.mark_seen(thread, cx));
                        }
                    })
                    .ok();
                }),
        );
    }
    // What is under way spins on its reply's Comment now; in the heading
    // while folded, where that is not shown. What is not, is said here.
    if let Some(asked) = drawn.asked.get(&thread).filter(|_| card.live) {
        if let Some(help) = asked.help() {
            heading = heading.child(
                thread::status(asked.label(), theme::error())
                    .id(SharedString::from(format!("{id}-unanswered")))
                    .tooltip(move |window, cx| {
                        gpui_component::tooltip::Tooltip::new(help).build(window, cx)
                    }),
            );
        } else if !asked.busy() {
            heading = heading.child(thread::status(asked.label(), theme::fg_dim()));
        } else if folded {
            heading = heading.child(thread::progress(asked.label()));
        }
    }
    heading = heading.child(div().flex_1());
    // Under the last message, where it was read, beside the reply; in the
    // heading only while the thread is folded to it.
    let answering = {
        let toggle = tab(drawn);
        let resolved = card.resolved;
        let id = id.to_string();
        move |at: &str| {
            let toggle = toggle.clone();
            div().flex().gap_1().child(
                button(SharedString::from(format!("{id}-resolve{at}")))
                    .child(if resolved { "Reopen" } else { "Resolve" })
                    .on_click(move |_, _, cx| {
                        toggle
                            .update(cx, |this, cx| {
                                this.review.update(cx, |review, cx| {
                                    review.mark_seen(thread, cx);
                                    if resolved {
                                        review.reopen(thread, cx);
                                    } else {
                                        review.resolve(thread, cx);
                                    }
                                });
                            })
                            .ok();
                    }),
            )
        }
    };
    // Deleted, or brought back from where it was deleted to.
    if card.restorable && card.deleted {
        let restore = tab(drawn);
        heading = heading.child(
            button(SharedString::from(format!("{id}-restore")))
                .debug_selector(|| format!("{id}-restore"))
                .child("Restore thread")
                .on_click(move |_, _, cx| {
                    restore
                        .update(cx, |this, cx| {
                            this.review
                                .update(cx, |review, cx| review.restore_thread(thread, cx));
                        })
                        .ok();
                }),
        );
    } else if card.deletable {
        let delete = tab(drawn);
        heading = heading.child(
            svg_icon_button(
                SharedString::from(format!("{id}-delete")),
                "Delete thread",
                "icons/trash.svg",
                theme::error(),
            )
            .debug_selector(|| format!("{id}-delete"))
            .on_click(move |_, _, cx| {
                delete
                    .update(cx, |this, cx| {
                        this.review
                            .update(cx, |review, cx| review.delete_thread(thread, cx));
                    })
                    .ok();
            }),
        );
    }
    heading = heading.when(card.live && card.folded, |heading| {
        heading.child(answering(""))
    });
    let drafting = card.messages.iter().any(|(_, message, _)| message.unsent());
    let mark = if drafting && !card.restorable {
        theme::accent()
    } else {
        theme::border()
    };
    let mut card_box = thread::frame(mark, (!in_diff).then_some(drawn.ground))
        .debug_selector(|| id.to_string())
        .child(heading);
    // A folded thread is its heading alone; a resolved one is dimmed.
    if card.folded {
        return card_box
            .when(card.resolved, |card| card.opacity(0.7))
            .into_any_element();
    }
    // The lines it is on come first, above what was said about them.
    if let Some(quote) = &card.quote {
        card_box = card_box.child(small_diff(quote, drawn.row_height));
    }
    if card.outdated.is_some() {
        for (title, snippet) in [
            ("Commented on", &card.quoted),
            ("Changed since", &card.change),
        ] {
            if let Some(snippet) = snippet {
                card_box = card_box
                    .child(label(title))
                    .child(small_diff(snippet, drawn.row_height));
            }
        }
    }
    let editing = drawn.editor.as_ref().map(|parts| parts.what.clone());
    // The last message edited takes the reply's place, and what it ends with.
    let editing_last = card
        .messages
        .last()
        .is_some_and(|(index, ..)| editing == Some(Writing::Edit(thread, *index)));
    // From its oldest new message, gone to, to its end, the thread is held
    // on the page as one: what is new first, then what came before.
    let new_from = drawn
        .found
        .as_ref()
        .and_then(|marks| Some((marks, marks.held?)))
        .filter(|(_, ((at, _), aim))| *at == thread && aim.align == Align::Start)
        .map(|(marks, ((_, index), aim))| (index, aim, marks));
    let mut new: Option<Div> = None;
    let add = |card_box: Div, new: &mut Option<Div>, child: AnyElement| match new.take() {
        Some(tail) => {
            *new = Some(tail.child(child));
            card_box
        }
        None => card_box.child(child),
    };
    for (index, message, dim) in &card.messages {
        let (index, dim) = (*index, *dim);
        if new_from.is_some_and(|(from, ..)| from == index) {
            new = Some(div().flex().flex_col().gap_1());
        }
        if editing == Some(Writing::Edit(thread, index)) {
            let child = match (&drawn.editor, editing_last && card.live) {
                (Some(parts), true) => {
                    editor_of(drawn, parts, Some(answering("").into_any_element()))
                }
                _ => editor(drawn),
            };
            card_box = add(card_box, &mut new, child);
            continue;
        }
        let message_folded = drawn.message_folds.contains(&(thread, index));
        let fold = tab(drawn);
        // Folded by the arrow first, as a thread is by its heading's.
        let mut by = div().flex().items_center().gap_2().text_xs().child(
            div()
                .flex()
                .items_center()
                .gap_0p5()
                .child(
                    svg_icon_button(
                        SharedString::from(format!("{id}-{index}-fold")),
                        if message_folded {
                            "Expand message"
                        } else {
                            "Collapse message"
                        },
                        if message_folded {
                            "icons/chevron-right.svg"
                        } else {
                            "icons/chevron-down.svg"
                        },
                        theme::fg(),
                    )
                    .on_click(move |_, _, cx| {
                        fold.update(cx, |this, cx| {
                            if !this.message_folds.remove(&(thread, index)) {
                                this.message_folds.insert((thread, index));
                            }
                            this.in_conversation
                                .unfolded_message
                                .take_if(|at| *at == (thread, index));
                            cx.notify();
                        })
                        .ok();
                    }),
                )
                .child(thread::author(
                    said_by(message),
                    if message.by == By::Agent {
                        theme::accent()
                    } else {
                        theme::fg_dim()
                    },
                )),
        );
        if card.live && message.unsent() {
            let edit = tab(drawn);
            let body = message.body.clone();
            let suggestion = message.suggestion.clone();
            by = by.child(
                svg_icon_button(
                    SharedString::from(format!("{id}-{index}-edit")),
                    "Edit draft",
                    "icons/pencil.svg",
                    theme::fg(),
                )
                .on_click(move |_, window, cx| {
                    let body = body.clone();
                    let suggestion = suggestion.clone();
                    edit.update(cx, |this, cx| {
                        this.start(
                            Writing::Edit(thread, index),
                            &body,
                            suggestion.as_deref(),
                            window,
                            cx,
                        )
                    })
                    .ok();
                }),
            );
        }
        if card.restorable && message.deleted.is_some() {
            let restore = tab(drawn);
            by = by
                .child(div().text_color(theme::error()).child("deleted"))
                .child(
                    button(SharedString::from(format!("{id}-{index}-restore")))
                        .debug_selector(|| format!("{id}-{index}-restore"))
                        .child("Restore")
                        .on_click(move |_, _, cx| {
                            restore
                                .update(cx, |this, cx| {
                                    this.review.update(cx, |review, cx| {
                                        review.restore_message(thread, index, cx)
                                    });
                                })
                                .ok();
                        }),
                );
        } else if card.deletable {
            let delete = tab(drawn);
            by = by.child(
                svg_icon_button(
                    SharedString::from(format!("{id}-{index}-delete")),
                    "Delete message",
                    "icons/trash.svg",
                    theme::error(),
                )
                .debug_selector(|| format!("{id}-{index}-delete"))
                .on_click(move |_, _, cx| {
                    delete
                        .update(cx, |this, cx| {
                            this.review
                                .update(cx, |review, cx| review.delete_message(thread, index, cx));
                        })
                        .ok();
                }),
            );
        }
        let row = thread::message(
            by,
            (!message_folded).then(|| {
                drawn
                    .texts
                    .markdown(body_id(id, index), message.body.clone())
            }),
            dim,
        )
        .debug_selector(|| format!("{id}-message-{index}"));
        let row = match &drawn.found {
            Some(marks) => mark_found(row, (thread, index), marks),
            None => row,
        };
        card_box = add(card_box, &mut new, row.into_any_element());
        if let Some(snippet) = drawn
            .suggested
            .get(&(thread, index))
            .filter(|_| !message_folded)
        {
            card_box = add(card_box, &mut new, small_diff(snippet, drawn.row_height));
        }
    }
    // Answered last, after all there is to read; by the last message's
    // editor while it is edited.
    if !editing_last {
        if let Some(reply) = drawn
            .replies
            .get(&thread)
            .filter(|_| card.live && !card.resolved)
        {
            let reply = editor_of(drawn, reply, Some(answering("").into_any_element()));
            card_box = add(card_box, &mut new, reply);
        } else if card.live {
            card_box = add(card_box, &mut new, answering("").into_any_element());
        }
    }
    if let (Some(new), Some((_, aim, marks))) = (new, new_from) {
        card_box = card_box.child(held_at(new, aim, marks.tab.clone(), &marks.scroll));
    }
    card_box.into_any_element()
}

/// An editor of `code`, highlighted as `language` is, for code suggested.
fn code_editor(
    code: &str,
    language: &str,
    window: &mut Window,
    cx: &mut Context<ReviewTab>,
) -> Entity<EditorState> {
    let code = code.to_string();
    let language = language.to_string();
    cx.new(|cx| {
        // Its own line numbers would count from 1, not from the lines'.
        let mut state = EditorState::new(window, cx)
            .language(language)
            .line_number(false);
        state.set_value(code, window, cx);
        state
    })
}

/// A small diff of `patch`, for inside a card.
fn snippet(patch: &str, quote: bool, cx: &mut Context<ReviewTab>) -> Snippet {
    let files = DiffFile::parse(patch).unwrap_or_default();
    // A file's rows: its hunks' lines, and the headers between hunks; the
    // first is not drawn.
    let rows = patch
        .lines()
        .skip_while(|line| !line.starts_with("@@"))
        .count()
        .saturating_sub(1);
    let state = cx.new(|cx| DiffState::new(files, cx).with_context_lines(None));
    Snippet { state, rows, quote }
}

fn small_diff(snippet: &Snippet, row_height: gpui::Pixels) -> AnyElement {
    let rows = snippet.rows.clamp(1, 16) as f32;
    div()
        .h(row_height * (rows + 0.5))
        .rounded(theme::CORNER_RADIUS)
        .border_1()
        .border_color(theme::border())
        .overflow_hidden()
        .child({
            let diff = Diff::new(&snippet.state)
                .header_visible(false)
                .sticky_header(false)
                .hunk_separator(DiffHunkSeparator::Simple);
            if snippet.quote {
                diff.change_indicator(DiffChangeIndicator::None)
                    .change_background(false)
            } else {
                diff
            }
        })
        .into_any_element()
}

/// The lines a comment quotes as a diff that adds them, numbered as they
/// were and highlighted as the file's language is: a diff of unchanged
/// lines alone is one the diff view folds away. Drawn without the marks of
/// a change (see [`small_diff`]).
fn quote_patch(target: &Target, code: &[String]) -> Option<String> {
    let Target::Lines { path, start, .. } = target else {
        return None;
    };
    if code.is_empty() {
        return None;
    }
    let count = code.len();
    let mut patch = format!(
        "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -{before},0 +{start},{count} @@\n",
        before = start - 1
    );
    for line in code {
        patch.push('+');
        patch.push_str(line);
        patch.push('\n');
    }
    Some(patch)
}

/// Whether the hunks of `change` have every line `target` is on on their
/// old side: those of the code it was written on.
fn has_lines(change: &str, target: &Target) -> bool {
    let Target::Lines { start, end, .. } = target else {
        return false;
    };
    let shown: Vec<(u32, u32)> = change
        .lines()
        .filter_map(|line| {
            let old = line.strip_prefix("@@ -")?.split(' ').next()?;
            let (first, count) = match old.split_once(',') {
                Some((first, count)) => (first.parse().ok()?, count.parse().ok()?),
                None => (old.parse().ok()?, 1),
            };
            Some((first, first + count))
        })
        .collect();
    (*start..=*end).all(|line| shown.iter().any(|(from, to)| (*from..*to).contains(&line)))
}

/// Whether `file` is the file at `path`, by any of the names it has in the
/// diff: before a rename and after.
fn names(file: &DiffFile, path: &str) -> bool {
    [
        Some(file.path()),
        file.original_path(),
        file.modified_path(),
    ]
    .into_iter()
    .flatten()
    .any(|name| name.as_ref() == path)
}

/// Where a search found its text: a span of a line, and that line's place
/// in the order the diff shows its lines.
#[derive(Clone, Debug, PartialEq)]
struct Found {
    position: DiffLinePosition,
    span: std::ops::Range<usize>,
    /// The file's place, the line's in it and the span's start.
    order: (usize, usize, usize),
}

/// Something a search found, as [`Matches`] keeps it.
trait Hit: Clone {
    type Order: Ord;
    /// Its place in the order what is searched is shown in.
    fn order(&self) -> Self::Order;
    /// Whether it is what `other` was found as, wherever that is now.
    fn same(&self, other: &Self) -> bool;
}

impl Hit for Found {
    type Order = (usize, usize, usize);
    fn order(&self) -> Self::Order {
        self.order
    }
    fn same(&self, other: &Self) -> bool {
        self.position == other.position && self.span == other.span
    }
}

/// What a search found, and which of it was gone to last.
struct Matches<F = Found> {
    /// In the order they are shown in.
    found: Vec<F>,
    ix: Option<usize>,
}

impl<F> Default for Matches<F> {
    fn default() -> Self {
        Self {
            found: Vec::new(),
            ix: None,
        }
    }
}

impl<F: Hit> Matches<F> {
    /// Take in what the search finds now, and the match to go to. With
    /// `go`, the text searched for changed: its first match from the one
    /// gone to before, so a search narrowed by typing stays where it is.
    /// Else what is searched did, and it keeps to the same match if that is
    /// still there.
    fn set(&mut self, found: Vec<F>, go: bool) -> Option<F> {
        let was = self.ix.and_then(|ix| self.found.get(ix)).cloned();
        self.ix = match was {
            _ if found.is_empty() => None,
            Some(was) if go => Some(
                found
                    .partition_point(|f| f.order() < was.order())
                    .min(found.len() - 1),
            ),
            None if go => Some(0),
            Some(was) => found.iter().position(|f| f.same(&was)),
            None => None,
        };
        self.found = found;
        go.then(|| self.current()).flatten()
    }

    /// The next match, or with `forward` false the one before, round from
    /// the last to the first.
    fn step(&mut self, forward: bool) -> Option<F> {
        let count = self.found.len();
        if count == 0 {
            return None;
        }
        self.ix = Some(match (self.ix, forward) {
            (None, true) => 0,
            (None, false) => count - 1,
            (Some(ix), true) => (ix + 1) % count,
            (Some(ix), false) => (ix + count - 1) % count,
        });
        self.current()
    }

    fn current(&self) -> Option<F> {
        self.found.get(self.ix?).cloned()
    }

    /// Where it is among what was found; nothing while nothing is typed.
    fn count(&self, typed: bool) -> String {
        match (self.found.len(), self.ix) {
            _ if !typed => String::new(),
            (0, _) => "No matches".into(),
            (n, Some(ix)) => format!("{} of {n}", ix + 1),
            (n, None) => format!("{n} found"),
        }
    }
}

impl Matches {
    /// Each match marked, the one gone to more strongly; split, on both
    /// sides of an unchanged line, by its `twins`.
    fn highlights<'a>(
        &'a self,
        twins: Option<&'a HashMap<SharedString, HashMap<usize, usize>>>,
    ) -> impl Iterator<Item = DiffSpanHighlight> + 'a {
        self.found.iter().enumerate().flat_map(move |(ix, found)| {
            let fill = if Some(ix) == self.ix {
                theme::accent().alpha(0.55)
            } else {
                theme::warn().alpha(0.3)
            };
            let position = &found.position;
            let twin = twins
                .and_then(|twins| twins.get(position.path())?.get(&position.line()))
                .filter(|_| position.side() == DiffSide::Modified)
                .map(|line| {
                    DiffLinePosition::new(position.path().clone(), DiffSide::Original, *line)
                });
            std::iter::once(position.clone())
                .chain(twin)
                .map(move |position| {
                    DiffSpanHighlight::new(position, found.span.clone()).with_background(fill)
                })
        })
    }
}

/// The search in a file's title.
struct FileSearch {
    input: Entity<InputState>,
    /// The title shows the field, in place of its Find button and threads.
    open: bool,
    matches: Matches,
    _subscription: Subscription,
}

/// A button that goes to a match, greyed out while there is none.
fn step_button(
    id: SharedString,
    glyph: &'static str,
    what: &'static str,
    none: bool,
) -> Stateful<Div> {
    let button = ui::control(id).px_2().child(glyph);
    if none {
        return unavailable(button, what);
    }
    button
        .border_color(theme::border())
        .bg(theme::raised())
        .text_color(theme::fg())
        .hover(|s| s.bg(theme::hover_bg()))
        .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(what).build(window, cx))
}

/// A search's steps to the match before and the next, greyed out while
/// there is none, `tips` saying what each does. A click tells `step`
/// whether it goes forward.
fn find_steps(
    id: &str,
    tips: [&'static str; 2],
    none: bool,
    step: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> Div {
    let step = Rc::new(step);
    let button = |forward: bool| {
        let (glyph, name, tip) = match forward {
            false => ("↑", "previous", tips[0]),
            true => ("↓", "next", tips[1]),
        };
        let step = step.clone();
        step_button(format!("{id}-{name}").into(), glyph, tip, none)
            .on_click(move |_, window, cx| step(&forward, window, cx))
    };
    div()
        .flex()
        .gap_1()
        .child(button(false))
        .child(button(true))
}

/// The steps' tooltips of a search over all that is shown.
const STEP_TIPS: [&str; 2] = ["Previous match (shift-enter)", "Next match (enter)"];

/// The chip that turns a search's match case on and off.
fn match_case_chip(
    id: &str,
    picked: bool,
    toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    chip(SharedString::from(id.to_string()), picked)
        .child("Aa")
        .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("Match case").build(window, cx))
        .on_click(toggle)
}

/// "2 of 5", in red when nothing was found.
fn found_count(count: String, nothing: bool) -> Div {
    div()
        .min_w_20()
        .text_color(if nothing {
            theme::error()
        } else {
            theme::fg_dim()
        })
        .child(count)
}

/// At most this many are found: past it, a search would only be slow.
const MOST_FOUND: usize = 10_000;

/// Every place `query` is in the lines of `files`, in the order they are
/// shown: an unchanged line once, where the new code has it.
fn find_in(files: &[DiffFile], query: &str, match_case: bool) -> Vec<Found> {
    let mut found = Vec::new();
    if query.is_empty() {
        return found;
    }
    for (file_ix, file) in files.iter().enumerate() {
        for (line_ix, (position, text)) in file.source_lines().enumerate() {
            for span in occurrences(text, query, match_case) {
                if found.len() == MOST_FOUND {
                    return found;
                }
                found.push(Found {
                    order: (file_ix, line_ix, span.start),
                    position: position.clone(),
                    span,
                });
            }
        }
    }
    found
}

/// For each file of `patch`, by its path among `files` parsed from it, the
/// old line each unchanged line of the new code is. Nothing for a patch
/// whose files cannot be told apart by their `diff --git` lines.
fn twins(patch: &str, files: &[DiffFile]) -> HashMap<SharedString, HashMap<usize, usize>> {
    let mut by_file: Vec<HashMap<usize, usize>> = Vec::new();
    // The next line on each side, inside a hunk.
    let mut at: Option<(usize, usize)> = None;
    for line in patch.lines() {
        if line.starts_with("diff --git ") {
            by_file.push(HashMap::new());
            at = None;
            continue;
        }
        if let Some(header) = line.strip_prefix("@@ -") {
            let start = |range: &str| range.split(',').next()?.parse::<usize>().ok();
            let mut ranges = header.split(' ');
            let old = ranges.next().and_then(start);
            let new = ranges
                .next()
                .and_then(|r| r.strip_prefix('+'))
                .and_then(start);
            at = old.zip(new);
            continue;
        }
        let (Some((old, new)), Some(lines)) = (at.as_mut(), by_file.last_mut()) else {
            continue;
        };
        match line.as_bytes().first() {
            Some(b'-') => *old += 1,
            Some(b'+') => *new += 1,
            Some(b'\\') => {}
            _ => {
                lines.insert(*new, *old);
                *old += 1;
                *new += 1;
            }
        }
    }
    let patched: Vec<_> = files
        .iter()
        .filter(|file| file.status() != DiffFileStatus::Unchanged)
        .collect();
    if patched.len() != by_file.len() {
        return HashMap::new();
    }
    patched
        .into_iter()
        .map(|file| file.path().clone())
        .zip(by_file)
        .collect()
}

/// A line of each fold a file can have, given the old line each unchanged
/// new line is: the first, the last and the first past the context of each
/// run of unchanged lines, as a fold is in one run and takes in one of these.
fn fold_lines(twins: &HashMap<usize, usize>) -> impl Iterator<Item = usize> + '_ {
    let mut unchanged: Vec<usize> = twins.keys().copied().collect();
    unchanged.sort_unstable();
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for new in unchanged {
        match runs.last_mut() {
            // Next on both sides: no line added or taken out between.
            Some((_, last)) if *last + 1 == new && twins[&*last] + 1 == twins[&new] => {
                *last = new;
            }
            _ => runs.push((new, new)),
        }
    }
    let past = super::diff::CONTEXT as usize;
    runs.into_iter()
        .flat_map(move |(first, last)| [first, (first + past).min(last), last])
}

/// Whether `file` is one the filter `lower`, in lower case, lets through:
/// its path, or the one it had before a rename, has it in it.
pub fn passes(file: &DiffFile, lower: &str) -> bool {
    [
        Some(file.path()),
        file.original_path(),
        file.modified_path(),
    ]
    .into_iter()
    .flatten()
    .any(|path| path.to_lowercase().contains(lower))
}

/// Whether a comment placed at `place` is shown in this comparison. One
/// sent about code the comparison does not have is left out: it is shown
/// where its code is. A draft always is, because it waits on the user, and
/// so is a comment on the whole change.
pub fn shown_here(place: &Place, target: &Target, sent: bool) -> bool {
    !sent || *place != Place::Panel || *target == Target::Overall
}

/// Where a comment goes in the tab: under its line or file when the diff
/// has them, else in the panel above it.
pub fn place(
    anchor: &Anchor,
    target: &Target,
    files: &[DiffFile],
    has_line: &dyn Fn(&DiffLinePosition) -> bool,
) -> Place {
    let file = |path: &str| -> Option<SharedString> {
        files
            .iter()
            .find(|file| names(file, path))
            .map(|file| file.path().clone())
    };
    let line = |side: Side, path: &str, line: u32| -> Place {
        let Some(found) = file(path) else {
            return Place::Panel;
        };
        let position = DiffLinePosition::new(found.clone(), side_of(side), line as usize);
        if has_line(&position) {
            Place::Line(position)
        } else {
            Place::File(found)
        }
    };
    let written = match target {
        Target::Lines { path, .. } | Target::File { path } => Some(path.as_str()),
        Target::Overall => None,
    };
    match anchor {
        Anchor::Overall => Place::Panel,
        Anchor::File { path } => file(path).map_or(Place::Panel, Place::File),
        Anchor::Lines {
            side, path, end, ..
        } => line(*side, path, *end),
        Anchor::Outdated {
            near: Some(near), ..
        } => line(near.side, &near.path, near.line),
        Anchor::Outdated { near: None, .. } => {
            written.and_then(file).map_or(Place::Panel, Place::File)
        }
    }
}

fn side_of(side: Side) -> DiffSide {
    match side {
        Side::Old => DiffSide::Original,
        Side::New => DiffSide::Modified,
    }
}

/// What a comment on lines picked in the diff is on: the state shown on
/// the side its lines are on, and the path that side has. Picked across
/// sides, as the unified diff lets, it is on the new lines among them, with
/// the ones taken out as [`Removed`]: code suggested is in place of the new.
pub fn target_of(
    range: &DiffLineRange,
    files: &[DiffFile],
    shown: &Shown,
) -> Option<(Target, Place)> {
    let file = files.iter().find(|file| file.path() == range.path())?;
    let original_path = || file.original_path().unwrap_or(file.path()).to_string();
    let (side, start, end, removed) = if range.side() == range.end_side() {
        let (start, end) = (
            range.start().min(range.end()),
            range.start().max(range.end()),
        );
        (range.side(), start, end, None)
    } else {
        let (new, old) = picked_across(range, file);
        let (first, last) = (*new.first()?, *new.last()?);
        let removed = match (old.first(), old.last()) {
            (Some(&start), Some(&end)) => Some(Removed {
                state: shown.from,
                path: original_path(),
                start: u32::try_from(start).ok()?,
                end: u32::try_from(end).ok()?,
            }),
            _ => None,
        };
        (DiffSide::Modified, first, last, removed)
    };
    let (state, ours, path) = match side {
        DiffSide::Modified => (
            shown.to,
            Side::New,
            file.modified_path().unwrap_or(file.path()).to_string(),
        ),
        DiffSide::Original => (shown.from, Side::Old, original_path()),
    };
    let position = DiffLinePosition::new(range.path().clone(), side, end);
    Some((
        Target::Lines {
            state,
            side: ours,
            path,
            start: u32::try_from(start.max(1)).ok()?,
            end: u32::try_from(end.max(1)).ok()?,
            removed,
        },
        Place::Line(position),
    ))
}

/// Whether `mark`, a single-sided range of more than one line, holds every
/// line of `picked`: the + pressed says the file, the mark the lines.
fn holds(mark: &DiffLineRange, picked: &DiffLineRange) -> bool {
    if mark.path() != picked.path()
        || mark.side() != mark.end_side()
        || mark.side() != picked.side()
    {
        return false;
    }
    let (first, last) = (mark.start().min(mark.end()), mark.start().max(mark.end()));
    first != last
        && (first..=last).contains(&picked.start())
        && (first..=last).contains(&picked.end())
}

/// The new lines and the lines taken out of a pick across the sides of
/// `file`, in patch order between its ends, either of which may come first.
fn picked_across(range: &DiffLineRange, file: &DiffFile) -> (Vec<usize>, Vec<usize>) {
    let ends = [
        (range.side(), range.start()),
        (range.end_side(), range.end()),
    ];
    let (mut new, mut old) = (Vec::new(), Vec::new());
    let mut inside = false;
    for (position, _) in file.source_lines() {
        let line = (position.side(), position.line());
        let at_end = ends.contains(&line);
        if at_end || inside {
            match line.0 {
                DiffSide::Modified => new.push(line.1),
                DiffSide::Original => old.push(line.1),
            }
        }
        if at_end {
            if inside || ends[0] == ends[1] {
                break;
            }
            inside = true;
        }
    }
    (new, old)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::anchor::Near;
    use crate::review::diff::Diff as Patch;
    use crate::review::state::StateId;

    const PATCH: &str = "diff --git a/old.rs b/new.rs\nrename from old.rs\nrename to new.rs\n--- a/old.rs\n+++ b/new.rs\n@@ -1,3 +1,3 @@\n one\n-two\n+TWO\n three\ndiff --git a/lib.rs b/lib.rs\n--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1 @@\n-a\n+b\n";

    fn files() -> Vec<DiffFile> {
        DiffFile::parse(PATCH).unwrap()
    }

    fn shown() -> Shown {
        Shown {
            from: StateId(1),
            to: StateId(2),
            diff: Patch::default(),
            anchors: Vec::new(),
            quotes: HashMap::new(),
            picked: HashMap::new(),
            taken: 0,
            paths: Vec::new().into(),
            in_full: Vec::new(),
        }
    }

    #[test]
    fn a_search_finds_each_line_once_in_the_order_shown() {
        let found = find_in(&files(), "two", false);
        let at: Vec<_> = found
            .iter()
            .map(|f| {
                (
                    f.position.path().to_string(),
                    f.position.side(),
                    f.position.line(),
                )
            })
            .collect();
        // The line taken out, then the one put in.
        assert_eq!(
            at,
            [
                ("new.rs".to_string(), DiffSide::Original, 2),
                ("new.rs".to_string(), DiffSide::Modified, 2),
            ]
        );
        assert_eq!(find_in(&files(), "two", true).len(), 1);
        // An unchanged line, once.
        assert_eq!(find_in(&files(), "three", false).len(), 1);
        assert!(find_in(&files(), "", false).is_empty());
    }

    #[test]
    fn a_line_of_every_fold_is_unfolded() {
        // New lines 1–20 unchanged, then 21 added, then 22–40 unchanged,
        // with an old line taken out between 30 and 31.
        let twins: HashMap<usize, usize> = (1..=20)
            .map(|n| (n, n))
            .chain((22..=30).map(|n| (n, n - 1)))
            .chain((31..=40).map(|n| (n, n)))
            .collect();
        let mut lines: Vec<usize> = fold_lines(&twins).collect();
        lines.sort_unstable();
        assert_eq!(lines, [1, 4, 20, 22, 25, 30, 31, 34, 40]);
    }

    #[test]
    fn an_unchanged_line_is_paired_with_its_old_line() {
        let patch = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,4 +1,3 @@\n one\n-two\n-three\n+2\n four\n@@ -10,2 +9,3 @@\n ten\n+new\n eleven\n";
        let files = DiffFile::parse(patch).unwrap();
        let twins = twins(patch, &files);
        let mut pairs: Vec<_> = twins["a.rs"].iter().map(|(n, o)| (*n, *o)).collect();
        pairs.sort();
        assert_eq!(pairs, [(1, 1), (3, 4), (9, 10), (11, 11)]);
    }

    #[test]
    fn a_search_without_case_spans_the_characters_of_the_line_itself() {
        assert_eq!(occurrences("aXbx", "x", false), [1..2, 3..4]);
        assert_eq!(occurrences("aXbx", "x", true), [3..4]);
        // `İ` is two bytes, and three in lower case.
        assert_eq!(occurrences("İi x", "x", false), [4..5]);
        assert_eq!(occurrences("aİb", "i̇b", false), [1..4]);
        assert_eq!(occurrences("ÄÖ", "äö", false), [0..4]);
    }

    fn on(path: &str) -> Target {
        Target::Lines {
            state: StateId(2),
            side: Side::New,
            path: path.into(),
            start: 1,
            end: 1,
            removed: None,
        }
    }

    #[test]
    fn comments_go_under_their_line_their_file_or_the_panel() {
        let files = files();
        let all = |_: &DiffLinePosition| true;
        let none = |_: &DiffLinePosition| false;
        let lines = Anchor::Lines {
            side: Side::New,
            path: "new.rs".into(),
            start: 2,
            end: 2,
        };
        assert_eq!(
            place(&lines, &on("new.rs"), &files, &all),
            Place::Line(DiffLinePosition::new("new.rs", DiffSide::Modified, 2))
        );
        assert_eq!(
            place(&lines, &on("new.rs"), &files, &none),
            Place::File("new.rs".into()),
            "a line the diff does not show"
        );
        let removed = Anchor::Lines {
            side: Side::Old,
            path: "old.rs".into(),
            start: 2,
            end: 2,
        };
        assert_eq!(
            place(&removed, &on("old.rs"), &files, &all),
            Place::Line(DiffLinePosition::new("new.rs", DiffSide::Original, 2)),
            "the file by its name before the rename"
        );
        assert_eq!(
            place(
                &Anchor::File {
                    path: "lib.rs".into()
                },
                &on("lib.rs"),
                &files,
                &all
            ),
            Place::File("lib.rs".into())
        );
        assert_eq!(
            place(
                &Anchor::File {
                    path: "gone.rs".into()
                },
                &on("gone.rs"),
                &files,
                &all
            ),
            Place::Panel
        );
        assert_eq!(
            place(&Anchor::Overall, &Target::Overall, &files, &all),
            Place::Panel
        );
        let near = Anchor::Outdated {
            reason: Outdated::Changed,
            near: Some(Near {
                side: Side::New,
                path: "lib.rs".into(),
                line: 1,
            }),
            change: String::new(),
        };
        assert_eq!(
            place(&near, &on("lib.rs"), &files, &all),
            Place::Line(DiffLinePosition::new("lib.rs", DiffSide::Modified, 1))
        );
        let gone = Anchor::Outdated {
            reason: Outdated::FileGone,
            near: None,
            change: String::new(),
        };
        assert_eq!(
            place(&gone, &on("lib.rs"), &files, &all),
            Place::File("lib.rs".into())
        );
        assert_eq!(place(&gone, &on("other.rs"), &files, &all), Place::Panel);
    }

    #[test]
    fn the_lines_commented_on_are_left_to_a_change_that_has_them_all() {
        let lines = |start, end| Target::Lines {
            state: StateId(2),
            side: Side::New,
            path: "a.rs".into(),
            start,
            end,
            removed: None,
        };
        let change = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n\
                      @@ -2,7 +2,7 @@\n line 2\n@@ -20 +20 @@\n-x\n+y\n";
        assert!(has_lines(change, &lines(2, 8)));
        assert!(has_lines(change, &lines(20, 20)));
        assert!(!has_lines(change, &lines(8, 9)), "9 is not in it");
        assert!(!has_lines(change, &lines(1, 1)));
        assert!(!has_lines("", &lines(2, 2)));
    }

    #[test]
    fn a_quote_is_drawn_as_its_lines_numbered_as_they_were() {
        let target = Target::Lines {
            state: StateId(1),
            side: Side::New,
            path: "src/lib.rs".into(),
            start: 40,
            end: 41,
            removed: None,
        };
        let code = vec!["let a = 1;".to_string(), "let b = 2;".to_string()];
        let patch = quote_patch(&target, &code).unwrap();
        let files = DiffFile::parse(&patch).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path().as_ref(), "src/lib.rs");
        let lines: Vec<(usize, String)> = files[0]
            .source_lines()
            .map(|(position, text)| (position.line(), text.to_string()))
            .collect();
        assert_eq!(
            lines,
            [(40, "let a = 1;".into()), (41, "let b = 2;".into())]
        );
        assert_eq!(quote_patch(&Target::Overall, &code), None);
        assert_eq!(quote_patch(&target, &[]), None);
    }

    fn reviewed(sent: u32) -> Review {
        let mut review = Review::default();
        for id in 1..=sent {
            review.reviews.push(crate::review::store::SentReview {
                id: ReviewId(id),
                sent: 0,
                from: StateId(1),
                to: StateId(id + 1),
                base_label: "main".into(),
                reviewer: "T".into(),
                verdict: None,
                summary: String::new(),
                sending: Vec::new(),
            });
        }
        review
    }

    fn titles(options: &[PointOption]) -> Vec<String> {
        options
            .iter()
            .map(|option| option.label.to_string())
            .collect()
    }

    #[test]
    fn to_offers_only_what_comes_after_from() {
        let mut review = reviewed(3);
        assert_eq!(
            titles(&to_points(&review)),
            ["Current", "Review 3", "Review 2", "Review 1"]
        );
        review.view.from = Point::Review(ReviewId(2));
        assert_eq!(titles(&to_points(&review)), ["Current", "Review 3"]);
        review.view.from = Point::LastReview;
        assert_eq!(
            titles(&to_points(&review)),
            ["Current"],
            "after the newest review"
        );
        review.view.to = Point::Ref("v2".into());
        assert_eq!(titles(&to_points(&review))[..2], ["Current", "Ref v2"]);
    }

    fn from_titles(list: &FromList) -> [Vec<String>; 3] {
        list.shown
            .clone()
            .map(|section| section.iter().map(|o| o.label.to_string()).collect())
    }

    fn branches(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn from_offers_the_usual_bases_then_the_reviews_then_each_other_branch_once() {
        let review = reviewed(2);
        let all = branches(&["feature", "main", "origin/feature", "origin/main", "x"]);
        let list = FromList::new(
            &review,
            Some("main"),
            Some("origin/main"),
            Some("main"),
            &all,
        );
        assert_eq!(
            from_titles(&list),
            [
                vec!["PR base", "main", "origin/main", "HEAD"],
                vec!["Last review (Review 2)", "Review 2", "Review 1"],
                vec!["feature", "origin/feature", "x"]
            ]
        );
        // Without a main here, the default branch is origin's; without a
        // pull request, no PR base.
        let review = Review::default();
        let list = FromList::new(
            &review,
            Some("main"),
            None,
            None,
            &branches(&["feature", "origin/main"]),
        );
        assert_eq!(
            from_titles(&list),
            [vec!["main", "HEAD"], vec![], vec!["feature"]]
        );
        // The PR base it is set to is the default branch then, and shown so.
        assert_eq!(review.base.base, Base::PullRequest);
        let picked = start_of(&review, false);
        assert_eq!(picked, Start::Base(Base::DefaultBranch));
        assert!(list.position(&picked).is_some());
    }

    #[test]
    fn the_pr_base_says_which_copy_of_its_branch_it_is() {
        let mut review = reviewed(0);
        let hint = |review: &Review| {
            let list = FromList::new(review, Some("main"), None, Some("main"), &[]);
            list.all[0][0].hint.clone().map(|hint| hint.to_string())
        };
        // Not found yet: the branch the pull request goes into.
        assert_eq!(hint(&review).as_deref(), Some("main"));
        review.base.resolved = Some(crate::review::store::ResolvedBase {
            state: StateId(1),
            label: "origin/main".into(),
            note: None,
        });
        assert_eq!(hint(&review).as_deref(), Some("origin/main"));
        // Another base's label is not the PR base's.
        review.base.base = Base::DefaultBranch;
        assert_eq!(hint(&review).as_deref(), Some("main"));
    }

    #[test]
    fn branches_can_be_measured_from_the_latest_common_commit_head_and_reviews_not() {
        let mut review = reviewed(1);
        review.base.base = Base::Ref("v1.2".into());
        let all = branches(&["feature", "main", "origin/main"]);
        let list = FromList::new(
            &review,
            Some("main"),
            Some("origin/main"),
            Some("main"),
            &all,
        );
        let common: Vec<(String, Option<bool>)> = list
            .all
            .iter()
            .flatten()
            .map(|option| (option.label.to_string(), option.common))
            .collect();
        let expected = [
            ("PR base", Some(true)),
            ("main", Some(true)),
            ("origin/main", Some(false)),
            ("HEAD", None),
            ("Last review (Review 1)", None),
            ("Review 1", None),
            // Typed, so taken as it is.
            ("v1.2", None),
            ("feature", Some(false)),
        ];
        let expected: Vec<(String, Option<bool>)> = expected
            .into_iter()
            .map(|(label, common)| (label.to_string(), common))
            .collect();
        assert_eq!(common, expected);

        // As picked, when it is the base.
        review.set_base(Base::DefaultBranch, false);
        let list = FromList::new(&review, Some("main"), None, None, &all);
        assert_eq!(list.all[0][0].common, Some(false));
        review.set_base(Base::Ref("feature".into()), true);
        let list = FromList::new(&review, Some("main"), None, None, &all);
        let feature = list.all[BRANCHES].iter().find(|o| o.label == "feature");
        assert_eq!(feature.unwrap().common, Some(true));
    }

    #[test]
    fn from_starts_with_the_first_match_where_a_search_highlights() {
        let review = reviewed(1);
        let mut list = FromList::new(
            &review,
            Some("main"),
            None,
            Some("main"),
            &branches(&["feature", "main"]),
        );
        let first = |list: &FromList| {
            list.item(IndexPath::default())
                .map(|option| option.label.to_string())
        };
        assert_eq!(first(&list).as_deref(), Some("PR base"));
        list.search("fea");
        assert_eq!(first(&list).as_deref(), Some("feature"));
        list.search("review");
        assert_eq!(first(&list).as_deref(), Some("Last review (Review 1)"));
        let picked = Start::Base(Base::Ref("review".into()));
        assert_eq!(
            list.position(&picked),
            Some(IndexPath::default().section(1).row(0)),
            "sections counted as shown"
        );
    }

    #[test]
    fn from_shows_the_base_compared_from_and_otherwise_the_point() {
        let mut review = reviewed(1);
        review.base.base = Base::Upstream;
        assert_eq!(start_of(&review, true), Start::Base(Base::Upstream));
        review.view.from = Point::Review(ReviewId(1));
        assert_eq!(
            start_of(&review, true),
            Start::Point(Point::Review(ReviewId(1)))
        );
    }

    #[test]
    fn from_keeps_a_picked_ref_and_offers_what_is_typed() {
        let mut review = reviewed(1);
        review.base.base = Base::Ref("v1.2".into());
        let mut list = FromList::new(
            &review,
            Some("main"),
            None,
            Some("main"),
            &branches(&["feature", "main"]),
        );
        assert_eq!(from_titles(&list)[BRANCHES], ["v1.2", "feature"]);
        let picked = start_of(&review, true);
        assert_eq!(list.position(&picked).map(|ix| ix.section), Some(BRANCHES));

        list.search("fea");
        assert_eq!(from_titles(&list), [vec![], vec![], vec!["feature", "fea"]]);
        assert_eq!(
            list.shown[BRANCHES][1].start,
            Start::Base(Base::Ref("fea".into()))
        );
        // A branch by that very name is not offered twice.
        list.search("feature");
        assert_eq!(from_titles(&list), [vec![], vec![], vec!["feature"]]);
        list.search("review");
        assert_eq!(
            from_titles(&list),
            [
                vec![],
                vec!["Last review (Review 1)", "Review 1"],
                vec!["review"]
            ]
        );
    }

    #[test]
    fn what_is_typed_in_the_to_box_is_offered_as_a_ref_first() {
        let review = reviewed(2);
        let all = to_points(&review);
        assert_eq!(titles(&matching(&all, "")), titles(&all));
        assert_eq!(
            titles(&matching(&all, "review 2")),
            ["Ref review 2", "Review 2"]
        );
        let typed = matching(&all, " origin/main ");
        assert_eq!(typed[0].point, Point::Ref("origin/main".into()));
        assert_eq!(typed.len(), 1);
    }

    #[test]
    fn sent_comments_on_code_not_compared_are_left_out() {
        let file = Target::File {
            path: "gone.rs".into(),
        };
        assert!(
            !shown_here(&Place::Panel, &file, true),
            "sent, nowhere to go"
        );
        assert!(
            shown_here(&Place::Panel, &file, false),
            "a draft waits on the user"
        );
        assert!(
            shown_here(&Place::Panel, &Target::Overall, true),
            "on the whole change"
        );
        assert!(shown_here(&Place::File("gone.rs".into()), &file, true));
    }

    #[test]
    fn the_live_mark_beats_a_single_line_press() {
        let mark = DiffLineRange::new("a.rs", DiffSide::Modified, 2, 3);
        assert!(holds(
            &mark,
            &DiffLineRange::new("a.rs", DiffSide::Modified, 3, 3)
        ));
        assert!(holds(
            &mark,
            &DiffLineRange::new("a.rs", DiffSide::Modified, 2, 2)
        ));
        assert!(
            !holds(&mark, &DiffLineRange::new("a.rs", DiffSide::Modified, 4, 4)),
            "a press past the mark comments the line pressed"
        );
        assert!(
            !holds(&mark, &DiffLineRange::new("b.rs", DiffSide::Modified, 2, 2)),
            "another file"
        );
        assert!(
            !holds(&mark, &DiffLineRange::new("a.rs", DiffSide::Original, 2, 2)),
            "the other side's line 2 is another line"
        );
        let one = DiffLineRange::new("a.rs", DiffSide::Modified, 2, 2);
        assert!(!holds(&one, &one), "a one-line mark holds nothing to add");
    }

    #[test]
    fn lines_picked_are_on_the_state_shown_on_their_side() {
        let files = files();
        let after = DiffLineRange::new("new.rs", DiffSide::Modified, 3, 2);
        let (target, place) = target_of(&after, &files, &shown()).unwrap();
        assert_eq!(
            target,
            Target::Lines {
                state: StateId(2),
                side: Side::New,
                path: "new.rs".into(),
                start: 2,
                end: 3,
                removed: None,
            }
        );
        assert_eq!(
            place,
            Place::Line(DiffLinePosition::new("new.rs", DiffSide::Modified, 3)),
            "under the last line picked"
        );
        let before = DiffLineRange::new("new.rs", DiffSide::Original, 2, 2);
        let (target, _) = target_of(&before, &files, &shown()).unwrap();
        assert_eq!(
            target,
            Target::Lines {
                state: StateId(1),
                side: Side::Old,
                path: "old.rs".into(),
                start: 2,
                end: 2,
                removed: None,
            },
            "the file as the state before names it"
        );
        // From `-two` down to `three`: the new lines among them, with
        // `two` taken out.
        let across = DiffLineRange::new("new.rs", DiffSide::Original, 2, 3)
            .with_end_side(DiffSide::Modified);
        let taken_out = Some(Removed {
            state: StateId(1),
            path: "old.rs".into(),
            start: 2,
            end: 2,
        });
        let (target, _) = target_of(&across, &files, &shown()).unwrap();
        assert_eq!(
            target,
            Target::Lines {
                state: StateId(2),
                side: Side::New,
                path: "new.rs".into(),
                start: 2,
                end: 3,
                removed: taken_out.clone(),
            }
        );
        // From `one` down to `-two`: `one`, with `two` taken out.
        let down = DiffLineRange::new("new.rs", DiffSide::Modified, 1, 2)
            .with_end_side(DiffSide::Original);
        let (target, place) = target_of(&down, &files, &shown()).unwrap();
        assert_eq!(
            target,
            Target::Lines {
                state: StateId(2),
                side: Side::New,
                path: "new.rs".into(),
                start: 1,
                end: 1,
                removed: taken_out,
            }
        );
        assert_eq!(
            place,
            Place::Line(DiffLinePosition::new("new.rs", DiffSide::Modified, 1))
        );
        assert!(target_of(
            &DiffLineRange::new("nowhere.rs", DiffSide::Modified, 1, 1),
            &files,
            &shown()
        )
        .is_none());
    }

    #[test]
    fn the_tab_counts_drafts_in_its_badge() {
        assert_eq!(super::super::label(0, 0).badge, None);
        assert_eq!(super::super::label(3, 0).badge, Some(3));
        assert_eq!(super::super::label(3, 0).title.as_ref(), "Review");
        assert!(!super::super::label(3, 0).attention);
        assert!(super::super::label(0, 1).attention, "an answer not seen");
    }

    /// The Conversation page keeps where it is scrolled to while another
    /// page is shown, long messages and all, and moves a screen at a time
    /// on Page Up and Down: with the keyboard where harmonium puts it as it
    /// shows the tab, and in the find field.
    #[gpui::test]
    fn enter_in_the_from_search_picks_the_first_match(cx: &mut gpui::TestAppContext) {
        struct Page(Entity<FromSelect>);
        impl Render for Page {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(
                    div()
                        .w(px(300.))
                        .debug_selector(|| "from".into())
                        .child(Select::new(&self.0).menu_max_h(FROM_MENU_HEIGHT)),
                )
            }
        }
        cx.update(gpui_component::init);
        let review = reviewed(1);
        let list = FromList::new(
            &review,
            Some("main"),
            None,
            Some("main"),
            &branches(&["flaky", "json-output", "main"]),
        );
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let select = cx.new(|cx| {
                FromSelect::new(list, Some(IndexPath::default()), window, cx).searchable(true)
            });
            *keep.borrow_mut() = Some(select.clone());
            let page = cx.new(|_| Page(select));
            gpui_component::Root::new(page, window, cx)
        });
        let select = holder.borrow_mut().take().unwrap();
        cx.run_until_parked();
        let at = cx.debug_bounds("from").unwrap().center();
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();
        cx.simulate_input("json");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let picked = select.read_with(cx, |select, _| select.selected_value().cloned());
        assert_eq!(
            picked,
            Some(Start::Base(Base::Ref("json-output".into()))),
            "no usual base matches, the branch is first"
        );
    }

    #[gpui::test]
    fn the_conversation_scrolls_by_page_and_stays_where_it_was(cx: &mut gpui::TestAppContext) {
        use crate::review::repo::tests::write;
        use crate::review::store::{Side, Target};

        let (fixture, cx) = super::super::tests::fixture(cx);
        let lines: String = (1..=60).map(|n| format!("line {n}\n")).collect();
        write(&fixture.repos.clone, "lib.rs", &lines);
        let review = super::super::tests::open(&fixture, "a", cx);
        let to = review.read_with(cx, |review, _| review.shown.as_ref().unwrap().to);
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                for line in 1..=60 {
                    let target = Target::Lines {
                        state: to,
                        side: Side::New,
                        path: "lib.rs".into(),
                        start: line,
                        end: line,
                        removed: None,
                    };
                    // Longer than TextView parses while it is drawn.
                    let text = format!("Comment {line}: {}", "word ".repeat(1000));
                    review.comment(target, text, None, cx);
                }
            })
        });
        cx.run_until_parked();

        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        let show = |page: Page, cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                tab.update(cx, |tab, cx| {
                    tab.page = page;
                    window.focus(&tab.focus, cx);
                    cx.notify();
                })
            });
            cx.run_until_parked();
        };
        let at = |cx: &mut gpui::VisualTestContext| {
            tab.read_with(cx, |tab, _| {
                let scroll = &tab.conversation_scroll;
                (
                    -scroll.offset().y,
                    scroll.bounds().size.height,
                    scroll.max_offset().y,
                )
            })
        };

        show(Page::Conversation, cx);
        let (top, screen, max) = at(cx);
        assert_eq!(top, px(0.));
        assert!(max > screen * 2., "{max:?} to scroll in {screen:?}");

        cx.simulate_keystrokes("pagedown");
        cx.run_until_parked();
        assert_eq!(at(cx).0, screen, "a screen down");
        cx.simulate_keystrokes("pagedown pageup");
        cx.run_until_parked();
        assert_eq!(at(cx).0, screen, "down and up again");

        // A field of one line has no use for the keys.
        cx.update(|window, cx| {
            let find = tab.read(cx).in_conversation.input.focus_handle(cx);
            window.focus(&find, cx)
        });
        cx.simulate_keystrokes("pagedown");
        cx.run_until_parked();
        assert_eq!(at(cx).0, screen * 2., "a screen down from the find field");
        cx.simulate_keystrokes("pageup");
        cx.run_until_parked();
        assert_eq!(at(cx).0, screen, "and up again");

        show(Page::Compare, cx);
        show(Page::Conversation, cx);
        assert_eq!(at(cx).0, screen, "where it was before the comparison");

        for _ in 0..100 {
            cx.simulate_keystrokes("pagedown");
        }
        cx.run_until_parked();
        assert_eq!(at(cx).0, max, "no further than the end");

        // Shown again, the messages are as tall as they were: read anew,
        // they would be laid out short, and the page cut back to that.
        show(Page::Compare, cx);
        show(Page::Conversation, cx);
        assert_eq!(at(cx).0, max, "still at the end");
    }

    /// Finding in the conversation goes to each message that has the text,
    /// unfolding a resolved thread to show it and folding it again when the
    /// next match is in another; a thread that was open stays open.
    #[gpui::test]
    fn the_conversation_is_searched_unfolding_what_it_goes_to(cx: &mut gpui::TestAppContext) {
        use crate::review::repo::tests::write;
        use crate::review::store::{Side, Target};

        let (fixture, cx) = super::super::tests::fixture(cx);
        let lines: String = (1..=4).map(|n| format!("line {n}\n")).collect();
        write(&fixture.repos.clone, "lib.rs", &lines);
        let review = super::super::tests::open(&fixture, "a", cx);
        let to = review.read_with(cx, |review, _| review.shown.as_ref().unwrap().to);
        // Long, so the last thread is well below the first screen.
        let long = "paragraph\n\n".repeat(100);
        let texts = [
            format!("An apple, open. {long}"),
            "An apple, resolved.".to_string(),
            format!("A banana, resolved. {long}"),
            "Another APPLE, resolved.".to_string(),
        ];
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                for (line, text) in texts.iter().enumerate() {
                    let target = Target::Lines {
                        state: to,
                        side: Side::New,
                        path: "lib.rs".into(),
                        start: line as u32 + 1,
                        end: line as u32 + 1,
                        removed: None,
                    };
                    review.comment(target, text.clone(), None, cx);
                }
            })
        });
        cx.run_until_parked();
        let ids: Vec<ThreadId> = review.read_with(cx, |review, _| {
            let threads = &review.review.as_ref().unwrap().threads;
            threads.iter().map(|thread| thread.id).collect()
        });
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                for id in &ids[1..] {
                    review.resolve(*id, cx);
                }
            })
        });
        cx.run_until_parked();

        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        cx.update(|window, cx| {
            tab.update(cx, |tab, cx| {
                tab.page = Page::Conversation;
                window.focus(&tab.page_focus, cx);
                cx.notify();
            })
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            cx.bind_keys([gpui::KeyBinding::new(
                crate::platform::keys::FIND,
                FindInConversation,
                Some(CONVERSATION_CONTEXT),
            )])
        });

        // Which match is gone to, which threads are unfolded, and how far
        // down the page is.
        let state = |cx: &mut gpui::VisualTestContext| {
            tab.read_with(cx, |tab, cx| {
                let review = tab.review.read(cx).review.clone().unwrap();
                let unfolded: Vec<usize> = conversation_order(&review, "")
                    .iter()
                    .filter(|thread| !tab.folded_thread(&conversation_card(thread.id), thread))
                    .map(|thread| ids.iter().position(|id| *id == thread.id).unwrap())
                    .collect();
                let at = tab
                    .in_conversation
                    .matches
                    .current()
                    .map(|found| ids.iter().position(|id| *id == found.at.0).unwrap());
                (at, unfolded, -tab.conversation_scroll.offset().y)
            })
        };
        assert_eq!(state(cx), (None, vec![0], px(0.)), "the open thread open");

        cx.simulate_keystrokes(crate::platform::keys::FIND);
        cx.simulate_input("apple");
        cx.run_until_parked();
        let (at, unfolded, _) = state(cx);
        assert_eq!(
            (at, unfolded),
            (Some(0), vec![0]),
            "found where it was open"
        );

        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let (at, unfolded, _) = state(cx);
        assert_eq!((at, unfolded), (Some(1), vec![0, 1]), "resolved, unfolded");

        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let (at, unfolded, down) = state(cx);
        assert_eq!(
            (at, unfolded),
            (Some(3), vec![0, 3]),
            "the one before folded again, the open one left open"
        );
        assert!(down > px(0.), "scrolled down to it");

        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let (at, unfolded, _) = state(cx);
        assert_eq!((at, unfolded), (Some(0), vec![0]), "round to the first");

        // Folded by hand while gone to, a thread is the user's: going on
        // does not unfold it again behind their back, nor fold it.
        cx.simulate_keystrokes("shift-enter");
        cx.run_until_parked();
        assert_eq!(state(cx).1, vec![0, 3]);
        cx.update(|_, cx| {
            tab.update(cx, |tab, _| {
                tab.fold_by_hand(conversation_card(ids[3]), false)
            })
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(state(cx).1, vec![0, 3], "kept open, as the user left it");

        // From the keyboard harmonium gives the tab as it shows it, the
        // search key goes to this page's field, not the comparison's.
        let focus = tab.read_with(cx, |tab, _| tab.focus.clone());
        cx.update(|window, cx| window.focus(&focus, cx));
        cx.update(|_, cx| tab.update(cx, |_, cx| cx.notify()));
        cx.run_until_parked();
        cx.dispatch_action(crate::SearchTerminal);
        cx.run_until_parked();
        let focused = cx.update(|window, cx| {
            let input = tab.read(cx).in_conversation.input.focus_handle(cx);
            input.is_focused(window)
        });
        assert!(
            focused,
            "the Conversation page's find, from the tab's focus"
        );
    }

    /// A file's threads under Conversation, filtered by the sidebar beside
    /// it: its own filter, not the diff's, and what the page finds in.
    #[gpui::test]
    fn the_conversation_is_filtered_to_a_file(cx: &mut gpui::TestAppContext) {
        use crate::review::repo::tests::write;
        use crate::review::store::{Side, Target};

        let (fixture, cx) = super::super::tests::fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "line\n");
        write(&fixture.repos.clone, "src/main.rs", "line\nline\n");
        let review = super::super::tests::open(&fixture, "a", cx);
        let to = review.read_with(cx, |review, _| review.shown.as_ref().unwrap().to);
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                for (path, line, text) in [
                    ("lib.rs", 1, "Apple in lib."),
                    ("src/main.rs", 1, "Apple in main."),
                    ("src/main.rs", 2, "Another apple in main."),
                ] {
                    let target = Target::Lines {
                        state: to,
                        side: Side::New,
                        path: path.into(),
                        start: line,
                        end: line,
                        removed: None,
                    };
                    review.comment(target, text.into(), None, cx);
                }
                review.comment(Target::Overall, "Apple overall.".into(), None, cx);
            })
        });
        cx.run_until_parked();

        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        cx.run_until_parked();
        let listed = |cx: &mut gpui::VisualTestContext| {
            tab.read_with(cx, |tab, _| tab.conversation_files.source.0.clone())
        };
        assert_eq!(
            listed(cx),
            ["lib.rs", "src/main.rs"],
            "the files commented on"
        );

        cx.update(|window, cx| {
            tab.update(cx, |tab, cx| {
                tab.in_conversation
                    .input
                    .update(cx, |input, cx| input.set_value("apple", window, cx));
                tab.conversation_of("src/main.rs", window, cx);
            })
        });
        cx.run_until_parked();
        let (page, compare, shown, found) = tab.read_with(cx, |tab, cx| {
            let review = tab.review.read(cx).review.clone().unwrap();
            let filter = tab.conversation_files.filter_text(cx);
            let shown: Vec<String> = conversation_order(&review, &filter)
                .iter()
                .map(|thread| thread.messages[0].body.clone())
                .collect();
            (
                tab.page,
                tab.compare_files.filter_text(cx),
                shown,
                tab.in_conversation.matches.found.len(),
            )
        });
        assert_eq!(page, Page::Conversation);
        assert_eq!(compare, "", "the diff's filter left be");
        assert_eq!(shown, ["Apple in main.", "Another apple in main."]);
        assert_eq!(found, 2, "found in the threads shown only");

        // Hidden, the sidebar filters nothing.
        cx.update(|_, cx| {
            tab.update(cx, |tab, cx| {
                tab.conversation_files.shown = false;
                tab.filtered(Beside::Conversation, cx);
            })
        });
        let found = tab.read_with(cx, |tab, _| tab.in_conversation.matches.found.len());
        assert_eq!(found, 4);
    }

    /// A thread or a message deleted under Conversation leaves it for a
    /// Deleted section, folded until unfolded, where it is restored.
    #[gpui::test]
    fn deleted_threads_and_messages_are_restored_from_their_section(cx: &mut gpui::TestAppContext) {
        use crate::review::store::Target;

        let (fixture, cx) = super::super::tests::fixture(cx);
        let review = super::super::tests::open(&fixture, "a", cx);
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                review.comment(Target::Overall, "Keep me.".into(), None, cx);
                review.comment(
                    Target::File {
                        path: "lib.rs".into(),
                    },
                    "Delete me.".into(),
                    None,
                    cx,
                );
            })
        });
        cx.run_until_parked();
        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        cx.update(|_, cx| {
            tab.update(cx, |tab, cx| {
                tab.page = Page::Conversation;
                cx.notify();
            })
        });
        cx.run_until_parked();
        let click = |selector: &'static str, cx: &mut gpui::VisualTestContext| {
            let at = cx.debug_bounds(selector).expect(selector).center();
            cx.simulate_click(at, gpui::Modifiers::none());
            cx.run_until_parked();
        };
        assert!(cx.debug_bounds("conversation-2").is_some(), "drawn");
        assert!(cx.debug_bounds("deleted-fold").is_none(), "nothing deleted");

        click("conversation-2-delete", cx);
        click("conversation-1-0-delete", cx);
        assert!(
            cx.debug_bounds("conversation-1").is_none(),
            "nothing left of it"
        );
        assert!(cx.debug_bounds("conversation-2").is_none());
        assert!(
            cx.debug_bounds("conversation-deleted-2").is_none(),
            "folded"
        );
        let drafts = tab.read_with(cx, |tab, cx| {
            tab.review
                .read(cx)
                .review
                .as_ref()
                .unwrap()
                .drafts()
                .count()
        });
        assert_eq!(drafts, 0, "nothing deleted is sent");

        click("deleted-fold", cx);
        click("conversation-deleted-2-restore", cx);
        click("conversation-deleted-1-0-restore", cx);
        assert!(cx.debug_bounds("conversation-1").is_some());
        assert!(cx.debug_bounds("conversation-2").is_some());
        assert!(cx.debug_bounds("deleted-fold").is_none(), "nothing deleted");
    }

    /// On the comparison, Page Up and Down from anywhere in the tab give
    /// the diff the keyboard, which it pages through itself.
    #[gpui::test]
    fn the_comparison_hands_page_keys_to_the_diff(cx: &mut gpui::TestAppContext) {
        use crate::review::repo::tests::write;

        let (fixture, cx) = super::super::tests::fixture(cx);
        let lines: String = (1..=300).map(|n| format!("line {n}\n")).collect();
        write(&fixture.repos.clone, "lib.rs", &lines);
        let review = super::super::tests::open(&fixture, "a", cx);
        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        cx.run_until_parked();
        let (focus, diff) = tab.read_with(cx, |tab, cx| {
            (tab.focus.clone(), tab.diff.read(cx).focus_handle(cx))
        });
        cx.update(|window, cx| window.focus(&focus, cx));
        cx.simulate_keystrokes("pagedown");
        cx.run_until_parked();
        assert!(
            cx.update(|window, _| diff.is_focused(window)),
            "the diff was not given the keyboard"
        );
    }

    /// A reply written in a thread on the comparison shows, the next time
    /// the Conversation page is, with the thread's end at the page's bottom,
    /// wherever the page was scrolled to; one written under Conversation
    /// moves nothing.
    #[gpui::test]
    fn a_reply_on_the_comparison_ends_the_conversation(cx: &mut gpui::TestAppContext) {
        use crate::review::repo::tests::write;
        use crate::review::store::{Side, Target};

        let (fixture, cx) = super::super::tests::fixture(cx);
        let lines: String = (1..=30).map(|n| format!("line {n}\n")).collect();
        write(&fixture.repos.clone, "lib.rs", &lines);
        let review = super::super::tests::open(&fixture, "a", cx);
        let to = review.read_with(cx, |review, _| review.shown.as_ref().unwrap().to);
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                for line in 1..=30 {
                    let target = Target::Lines {
                        state: to,
                        side: Side::New,
                        path: "lib.rs".into(),
                        start: line,
                        end: line,
                        removed: None,
                    };
                    // Over 4 KiB, parsed in the background: laid out short at first.
                    let text = format!("Comment {line}: {}", "word ".repeat(1000));
                    review.comment(target, text, None, cx);
                }
            })
        });
        cx.run_until_parked();
        let threads: Vec<ThreadId> = review.read_with(cx, |review, _| {
            (review.review.as_ref().unwrap().threads.iter())
                .map(|thread| thread.id)
                .collect()
        });

        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        let show = |page: Page, cx: &mut gpui::VisualTestContext| {
            tab.update(cx, |tab, cx| {
                tab.page = page;
                cx.notify();
            });
            cx.run_until_parked();
        };
        let reply = |thread: ThreadId, cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                tab.update(cx, |tab, cx| {
                    // Long, and Markdown: laid out short until it is parsed.
                    let text = format!("# Reply\n\n{}\n\n- a\n- b\n", "word ".repeat(1200));
                    let editor = tab.new_editor(Writing::Reply(thread), &text, None, window, cx);
                    tab.replies.insert(thread, editor);
                    tab.save(Which::Reply(thread), false, cx);
                })
            });
            cx.run_until_parked();
        };
        let scroll = |cx: &mut gpui::VisualTestContext| {
            tab.read_with(cx, |tab, _| {
                let scroll = &tab.conversation_scroll;
                (scroll.offset().y, scroll.bounds(), scroll.max_offset().y)
            })
        };
        let card_bottom = |thread: ThreadId, cx: &mut gpui::VisualTestContext| {
            let card: &'static str = conversation_card(thread).to_string().leak();
            cx.debug_bounds(card).expect("the thread drawn").bottom()
        };

        // Down the page from the top, the threads above never drawn before:
        // their messages are laid out short until parsed.
        reply(threads[20], cx);
        show(Page::Conversation, cx);
        let (offset, view, max) = scroll(cx);
        assert!(max > view.size.height * 4., "{max:?} to scroll");
        assert!(offset < px(0.), "scrolled down");
        let bottom = card_bottom(threads[20], cx);
        assert!(
            (bottom - view.bottom()).abs() < px(1.),
            "{bottom:?} at {view:?}"
        );

        // Up the page from its end.
        tab.update(cx, |tab, cx| {
            let max = tab.conversation_scroll.max_offset().y;
            tab.conversation_scroll.set_offset(point(px(0.), -max));
            cx.notify();
        });
        cx.run_until_parked();
        show(Page::Compare, cx);
        reply(threads[5], cx);
        show(Page::Conversation, cx);
        let (offset, view, max) = scroll(cx);
        assert!(offset > -max, "scrolled up");
        let bottom = card_bottom(threads[5], cx);
        assert!(
            (bottom - view.bottom()).abs() < px(1.),
            "{bottom:?} at {view:?}"
        );

        // Only until the user scrolls: the page stays where it is scrolled
        // to after.
        tab.update(cx, |tab, cx| {
            tab.conversation_scroll.set_offset(point(px(0.), px(0.)));
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(scroll(cx).0, px(0.), "scrolled away by the user");
        show(Page::Compare, cx);
        show(Page::Conversation, cx);
        assert_eq!(scroll(cx).0, px(0.), "where it was left");

        // Written under Conversation, the reply is where it is read.
        reply(threads[20], cx);
        show(Page::Compare, cx);
        show(Page::Conversation, cx);
        assert_eq!(scroll(cx).0, px(0.), "not moved");
    }

    /// A thread's location, clicked under Conversation, goes to its lines
    /// in the comparison, past a filter that hid them, resolved or not; an
    /// outdated one's is not a link.
    #[gpui::test]
    fn a_thread_clicked_goes_to_its_lines(cx: &mut gpui::TestAppContext) {
        use crate::review::repo::tests::write;
        use crate::review::store::{Side, Target};

        let (fixture, cx) = super::super::tests::fixture(cx);
        let lines: String = (1..=200).map(|n| format!("line {n}\n")).collect();
        write(&fixture.repos.clone, "lib.rs", &lines);
        write(&fixture.repos.clone, "other.rs", "other\n");
        let review = super::super::tests::open(&fixture, "a", cx);
        let to = review.read_with(cx, |review, _| review.shown.as_ref().unwrap().to);
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                for line in [150, 151, 180] {
                    let target = Target::Lines {
                        state: to,
                        side: Side::New,
                        path: "lib.rs".into(),
                        start: line,
                        end: line,
                        removed: None,
                    };
                    review.comment(target, format!("On {line}."), None, cx);
                }
            })
        });
        cx.run_until_parked();
        let (resolved, next, outdated) = review.read_with(cx, |review, _| {
            let threads = &review.review.as_ref().unwrap().threads;
            (threads[0].id, threads[1].id, threads[2].id)
        });
        cx.update(|_, cx| review.update(cx, |review, cx| review.resolve(resolved, cx)));
        write(
            &fixture.repos.clone,
            "lib.rs",
            &lines.replace("line 180\n", "changed\n"),
        );
        cx.update(|_, cx| review.update(cx, |review, cx| review.refresh(cx)));
        cx.run_until_parked();

        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        cx.run_until_parked();
        // The diff draws no resolved thread: the open one on the next line
        // shows where it is.
        let in_diff: &'static str = format!("thread-{}", next.0).leak();
        assert!(cx.debug_bounds(in_diff).is_none(), "far down the diff");

        cx.update(|window, cx| {
            tab.update(cx, |tab, cx| {
                tab.compare_files
                    .filter
                    .update(cx, |input, cx| input.set_value("other", window, cx));
                tab.filtered(Beside::Compare, cx);
                tab.page = Page::Conversation;
                cx.notify();
            })
        });
        cx.run_until_parked();
        let link = |thread: ThreadId| -> &'static str {
            format!("{}-go", conversation_card(thread)).leak()
        };
        assert!(cx.debug_bounds(link(outdated)).is_none(), "outdated");
        let at = cx.debug_bounds(link(resolved)).expect("a link").center();
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();

        let (page, filter) =
            tab.read_with(cx, |tab, cx| (tab.page, tab.compare_files.filter_text(cx)));
        assert_eq!(page, Page::Compare);
        assert_eq!(filter, "", "the filter hid the file");
        assert!(cx.debug_bounds(in_diff).is_some(), "scrolled to its lines");
    }

    /// A thread's reply is not shown while its last message, a draft, is
    /// edited in its place; it is while an earlier draft is.
    #[gpui::test]
    fn editing_the_last_draft_hides_the_reply(cx: &mut gpui::TestAppContext) {
        use crate::review::repo::tests::write;
        use crate::review::store::{Side, Target};

        let (fixture, cx) = super::super::tests::fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "one\ntwo\n");
        let review = super::super::tests::open(&fixture, "a", cx);
        let to = review.read_with(cx, |review, _| review.shown.as_ref().unwrap().to);
        cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                for body in ["First.", "Second."] {
                    let target = Target::Lines {
                        state: to,
                        side: Side::New,
                        path: "lib.rs".into(),
                        start: 1,
                        end: 1,
                        removed: None,
                    };
                    review.comment(target, body.into(), None, cx);
                }
            })
        });
        cx.run_until_parked();
        let thread = review.read_with(cx, |review, _| {
            let threads = &review.review.as_ref().unwrap().threads;
            assert_eq!(threads.len(), 1);
            assert_eq!(threads[0].messages.len(), 2);
            threads[0].id
        });

        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        cx.run_until_parked();
        let reply: &'static str = format!("reply-{}", thread.0).leak();
        assert!(cx.debug_bounds(reply).is_some(), "no reply to begin with");

        let edit = |index: usize, cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                tab.update(cx, |tab, cx| {
                    tab.start(Writing::Edit(thread, index), "", None, window, cx)
                })
            });
            cx.run_until_parked();
        };
        edit(1, cx);
        assert!(
            cx.debug_bounds("editor").is_some(),
            "the draft is not edited"
        );
        assert!(cx.debug_bounds(reply).is_none(), "the reply is still shown");
        edit(0, cx);
        assert!(
            cx.debug_bounds("editor").is_some(),
            "the draft is not edited"
        );
        assert!(cx.debug_bounds(reply).is_some(), "the reply is gone");
    }

    /// A thread whose new messages, `new`, the agent wrote after a long
    /// answer the user has read, under Conversation; its "N new" clicked,
    /// then `check`ed with the tab and the thread.
    fn click_new(
        cx: &mut gpui::TestAppContext,
        new: &[&str],
        check: impl FnOnce(&mut gpui::VisualTestContext, &Entity<ReviewTab>, ThreadId),
    ) {
        use crate::review::repo::tests::write;
        use crate::review::store::{Asking, Side, Target};

        let (fixture, cx) = super::super::tests::fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "line\n");
        let review = super::super::tests::open(&fixture, "a", cx);
        let to = review.read_with(cx, |review, _| review.shown.as_ref().unwrap().to);
        // Long, so the new messages are well below the first screen.
        let long = "paragraph\n\n".repeat(100);
        let thread = cx.update(|_, cx| {
            review.update(cx, |review, cx| {
                let target = Target::Lines {
                    state: to,
                    side: Side::New,
                    path: "lib.rs".into(),
                    start: 1,
                    end: 1,
                    removed: None,
                };
                let ours = review.review.as_mut().unwrap();
                let id = ours.ask_in(Asking::Target(target), &long, None).unwrap();
                ours.asked(id, &long, None, 1).unwrap();
                ours.agent_reply(id, long.clone(), 2).unwrap();
                ours.mark_seen(id).unwrap();
                for (now, text) in new.iter().enumerate() {
                    ours.agent_reply(id, text.to_string(), 3 + now as u64)
                        .unwrap();
                }
                cx.notify();
                id
            })
        });
        cx.run_until_parked();

        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        cx.update(|_, cx| {
            tab.update(cx, |tab, cx| {
                tab.page = Page::Conversation;
                cx.notify();
            })
        });
        cx.run_until_parked();
        let card = conversation_card(thread);
        let first_new: &'static str = format!("{card}-message-2").leak();
        let view = tab.read_with(cx, |tab, _| tab.conversation_scroll.bounds());
        let below = cx
            .debug_bounds(first_new)
            .is_none_or(|at| at.top() >= view.bottom());
        assert!(below, "below the first screen");

        let seen: &'static str = format!("{card}-seen").leak();
        let at = cx.debug_bounds(seen).expect("its new messages").center();
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();
        let unseen = tab.read_with(cx, |tab, cx| {
            let review = tab.review.read(cx).review.clone().unwrap();
            review.unseen()
        });
        assert_eq!(unseen, 0, "seen");
        assert!(cx.debug_bounds(seen).is_none());
        check(cx, &tab, thread);
    }

    /// Past what is parsed at once: laid out short until its parse, in the
    /// background, comes in.
    fn over_4_kib() -> String {
        let text = "word ".repeat(1000);
        assert!(text.len() > 4096);
        text
    }

    /// New messages that fit on the page, clicked, show whole, the thread's
    /// end at the page's bottom, what came before above; until the user
    /// scrolls.
    #[gpui::test]
    fn new_messages_clicked_end_their_thread_at_the_bottom(cx: &mut gpui::TestAppContext) {
        let first = over_4_kib();
        click_new(cx, &[&first, "The last."], |cx, tab, thread| {
            let view = tab.read_with(cx, |tab, _| tab.conversation_scroll.bounds());
            let card = conversation_card(thread);
            let first_new: &'static str = format!("{card}-message-2").leak();
            let at = cx
                .debug_bounds(first_new)
                .expect("the oldest new message drawn");
            assert!(at.top() >= view.top(), "{at:?} starts in {view:?}");
            let reply: &'static str = format!("reply-{}", thread.0).leak();
            let end = cx.debug_bounds(reply).expect("the thread's end drawn");
            assert!(
                (view.bottom() - end.bottom()).abs() < px(1.),
                "{end:?} ends at the bottom of {view:?}"
            );

            cx.update(|_, cx| {
                tab.update(cx, |tab, _| tab.conversation_scroll.page(false));
                tab.update(cx, |_, cx| cx.notify());
            });
            cx.run_until_parked();
            assert!(
                tab.read_with(cx, |tab, _| tab.aim.is_none()),
                "held after a scroll"
            );
            let end = cx.debug_bounds(reply);
            assert!(
                end.is_none_or(|end| end.bottom() > view.bottom() + px(1.)),
                "moved back to it"
            );
        });
    }

    /// New messages taller than the page, clicked, start at the oldest of
    /// them, at the page's top.
    #[gpui::test]
    fn new_messages_clicked_start_at_the_oldest_if_too_tall(cx: &mut gpui::TestAppContext) {
        let first = over_4_kib();
        let long = "paragraph\n\n".repeat(100);
        click_new(cx, &[&first, &long, "The last."], |cx, tab, thread| {
            let view = tab.read_with(cx, |tab, _| tab.conversation_scroll.bounds());
            let first_new: &'static str = format!("{}-message-2", conversation_card(thread)).leak();
            let at = cx
                .debug_bounds(first_new)
                .expect("the oldest new message drawn");
            assert!(
                (at.top() - view.top()).abs() < px(1.),
                "{at:?} starts at the top of {view:?}"
            );
        });
    }

    /// The search bar opens on the app's find chord, finds as it is typed
    /// into, steps through what it found and closes on Escape.
    #[gpui::test]
    fn the_diff_is_searched_from_a_bar_over_it(cx: &mut gpui::TestAppContext) {
        use crate::review::repo::tests::write;

        let (fixture, cx) = super::super::tests::fixture(cx);
        let lines: String = (1..=60).map(|n| format!("line {n}\n")).collect();
        write(&fixture.repos.clone, "lib.rs", &lines);
        let review = super::super::tests::open(&fixture, "a", cx);
        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        cx.run_until_parked();
        cx.update(|window, cx| window.focus(&tab.read(cx).diff.focus_handle(cx), cx));
        cx.run_until_parked();
        let found = |cx: &mut gpui::VisualTestContext| {
            tab.read_with(cx, |tab, _| {
                (tab.searching, tab.matches.found.len(), tab.matches.ix)
            })
        };

        cx.update(|_, cx| {
            cx.bind_keys([gpui::KeyBinding::new(
                crate::platform::keys::FIND,
                FindInDiff,
                Some(COMPARE_CONTEXT),
            )])
        });
        cx.simulate_keystrokes(crate::platform::keys::FIND);
        cx.run_until_parked();
        assert_eq!(found(cx), (true, 0, None), "open, nothing typed");

        // Line 5 and lines 50 to 59, whatever their case.
        cx.simulate_input("LINE 5");
        cx.run_until_parked();
        assert_eq!(found(cx), (true, 11, Some(0)));
        cx.simulate_keystrokes("enter enter");
        cx.run_until_parked();
        assert_eq!(found(cx).2, Some(2));
        cx.simulate_keystrokes("shift-enter shift-enter shift-enter");
        cx.run_until_parked();
        assert_eq!(found(cx).2, Some(10), "round from the first to the last");

        cx.update(|_, cx| {
            tab.update(cx, |tab, cx| {
                tab.match_case = true;
                tab.find(true, cx);
            })
        });
        assert_eq!(found(cx), (true, 0, None), "no LINE in upper case");
        cx.update(|_, cx| {
            tab.update(cx, |tab, cx| {
                tab.match_case = false;
                tab.find(true, cx);
            })
        });
        assert_eq!(found(cx).1, 11);

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(found(cx), (false, 0, None), "closed, and nothing marked");
        // Open again, it searches for what it held.
        cx.dispatch_action(crate::SearchTerminal);
        cx.run_until_parked();
        assert_eq!(found(cx).1, 11);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();

        // The file's own search, in its title once its Find is clicked.
        cx.update(|window, cx| {
            tab.update(cx, |tab, cx| {
                tab.open_file_search(&"lib.rs".into(), window, cx)
            })
        });
        cx.run_until_parked();
        cx.simulate_input("line 1");
        cx.run_until_parked();
        let in_file = |cx: &mut gpui::VisualTestContext| {
            tab.read_with(cx, |tab, _| {
                let matches = &tab.in_file["lib.rs"].matches;
                (matches.found.len(), matches.ix)
            })
        };
        assert_eq!(in_file(cx), (11, Some(0)), "line 1 and 10 to 19");
        cx.simulate_keystrokes("shift-enter");
        cx.run_until_parked();
        assert_eq!(in_file(cx), (11, Some(10)));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(in_file(cx), (0, None), "emptied");
        let open = tab.read_with(cx, |tab, _| tab.in_file["lib.rs"].open);
        assert!(!open, "closed, its Find shown again");
        assert_eq!(found(cx), (false, 0, None), "the bar stays closed");

        // From the keyboard harmonium gives the tab as it shows it, with
        // nothing in the comparison focused yet.
        let focus = tab.read_with(cx, |tab, _| tab.focus.clone());
        cx.update(|window, cx| window.focus(&focus, cx));
        cx.dispatch_action(crate::SearchTerminal);
        cx.run_until_parked();
        assert_eq!(found(cx).0, true, "opened from the tab's own focus");
    }

    /// Ctrl-enter submits the review, from its message as from anywhere on
    /// the page, an approval with nothing said included.
    #[gpui::test]
    fn ctrl_enter_submits_the_review(cx: &mut gpui::TestAppContext) {
        use crate::mcp::protocol::AppMessage;
        use crate::review::repo::tests::write;

        let (fixture, cx) = super::super::tests::fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "one\nTWO\nthree\n");
        let review = super::super::tests::open(&fixture, "a", cx);
        let agent = fixture.server.connect(1, "a", "t-a", cx);
        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        cx.update(|_, cx| {
            cx.bind_keys([gpui::KeyBinding::new(
                crate::platform::keys::SUBMIT,
                crate::extension::Submit,
                Some(crate::extension::FORM_CONTEXT),
            )])
        });
        let submit = |verdict: Verdict, in_summary: bool, cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                tab.update(cx, |tab, cx| {
                    tab.page = Page::Submit;
                    tab.verdict = verdict;
                    let focus = if in_summary {
                        tab.summary.focus_handle(cx)
                    } else {
                        tab.page_focus.clone()
                    };
                    window.focus(&focus, cx);
                    cx.notify();
                })
            });
            cx.run_until_parked();
            cx.simulate_keystrokes("ctrl-enter");
            cx.run_until_parked();
        };

        submit(Verdict::Approve, true, cx);
        let Ok(AppMessage::Message(message)) = agent.try_recv() else {
            panic!("no approval sent from the message");
        };
        assert!(message.text.contains("**Approved.**"), "{}", message.text);
        assert_eq!(tab.read_with(cx, |tab, _| tab.page), Page::Compare);

        submit(Verdict::Approve, false, cx);
        assert!(
            matches!(agent.try_recv(), Ok(AppMessage::Message(_))),
            "approved from the page"
        );

        // Nothing said and not approving: not sent, as the button says.
        submit(Verdict::RequestChanges, true, cx);
        assert!(agent.try_recv().is_err(), "nothing to send");
        assert_eq!(tab.read_with(cx, |tab, _| tab.page), Page::Submit);
    }

    /// A comparison of two files, one of them a rename, with two changes in
    /// the other: what a revert can take back, and where it is marked.
    #[test]
    fn a_marker_stands_beside_each_change_and_a_rename_has_none() {
        use crate::review::diff::Change;

        let mut shown = shown();
        shown.diff.files = vec![
            FileChange {
                path: "new.rs".into(),
                renamed_from: Some("old.rs".into()),
                added: 1,
                removed: 1,
            },
            FileChange {
                path: "lib.rs".into(),
                renamed_from: None,
                added: 1,
                removed: 0,
            },
        ];
        let lines = |text: &str| vec![text.as_bytes().to_vec()];
        shown.diff.changes = [
            (
                "lib.rs".to_string(),
                vec![
                    // Puts a line in, taking none out.
                    Change {
                        from_start: 0,
                        to_start: 1,
                        from_lines: Vec::new(),
                        to_lines: lines("a\n"),
                        before: Vec::new(),
                        after: Vec::new(),
                    },
                    // Takes a line out, putting none in.
                    Change {
                        from_start: 3,
                        to_start: 3,
                        from_lines: lines("b\n"),
                        to_lines: Vec::new(),
                        before: Vec::new(),
                        after: Vec::new(),
                    },
                ],
            ),
            (
                "new.rs".to_string(),
                vec![Change {
                    from_start: 2,
                    to_start: 2,
                    from_lines: lines("two\n"),
                    to_lines: lines("TWO\n"),
                    before: Vec::new(),
                    after: Vec::new(),
                }],
            ),
        ]
        .into_iter()
        .collect();

        let can = revertible(&files(), &shown);
        let marked: Vec<(String, DiffSide, usize)> = can
            .markers
            .iter()
            .map(|marker| {
                (
                    marker.id_string().to_string(),
                    marker.position().side(),
                    marker.position().line(),
                )
            })
            .collect();
        assert_eq!(
            marked,
            [
                ("revert-lib.rs-0".to_string(), DiffSide::Modified, 1),
                ("revert-lib.rs-1".to_string(), DiffSide::Original, 3),
            ],
            "the rename is left unmarked, and the words name the lines"
        );
        let mut words: Vec<&str> = can
            .targets
            .values()
            .map(|(_, words)| words.as_str())
            .collect();
        words.sort();
        assert_eq!(
            words,
            [
                "the change at lib.rs:1, back to the base",
                "the change at lib.rs:3, back to the base"
            ]
        );
        assert_eq!(
            can.whole.into_iter().collect::<Vec<_>>(),
            ["lib.rs"],
            "a file renamed is not offered whole"
        );
    }

    /// What a drag marks in the diff is copied with the copy key from
    /// anywhere on the comparison, not only while the diff holds the keyboard.
    #[gpui::test]
    fn marked_code_is_copied_from_anywhere_on_the_comparison(cx: &mut gpui::TestAppContext) {
        use crate::review::repo::tests::write;

        let (fixture, cx) = super::super::tests::fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "one\nTWO\nthree\n");
        let review = super::super::tests::open(&fixture, "a", cx);
        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        cx.run_until_parked();
        let path = tab.read_with(cx, |tab, cx| tab.diff.read(cx).files()[0].path().clone());
        cx.update(|_, cx| {
            tab.update(cx, |tab, cx| {
                tab.diff.update(cx, |diff, cx| {
                    diff.set_selected_lines(
                        Some(DiffLineRange::new(path, DiffSide::Modified, 2, 2)),
                        cx,
                    )
                })
            })
        });
        // The keyboard on the tab itself, as it is after a click on a thread
        // card or in the file filter: the copy key still copies the marking.
        let focus = tab.read_with(cx, |tab, _| tab.focus.clone());
        cx.update(|window, cx| window.focus(&focus, cx));
        cx.dispatch_action(CopyMarked);
        cx.run_until_parked();
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(
            copied.as_deref(),
            Some("TWO\n"),
            "the marked line, as the code has it"
        );
    }

    /// Mark two lines, press +, write what they are: the comment reaches
    /// the thread whole, as it was written.
    #[gpui::test]
    fn a_comment_written_on_marked_lines_reaches_the_thread(cx: &mut gpui::TestAppContext) {
        use crate::review::repo::tests::write;

        let (fixture, cx) = super::super::tests::fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "one\nTWO\nthree\n");
        let review = super::super::tests::open(&fixture, "a", cx);
        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        cx.run_until_parked();
        let path = tab.read_with(cx, |tab, cx| tab.diff.read(cx).files()[0].path().clone());
        // What a drag over two lines and a press of + gives the tab.
        let range = DiffLineRange::new(path, DiffSide::Modified, 2, 3);
        cx.update(|window, cx| tab.update(cx, |tab, cx| tab.on_lines(&range, window, cx)));
        cx.run_until_parked();
        let input = tab.read_with(cx, |tab, _| {
            tab.editor.as_ref().expect("the editor opens").input.clone()
        });
        cx.update(|window, cx| {
            input.update(cx, |input, cx| input.set_value("Why caps?", window, cx))
        });
        let at = cx
            .debug_bounds("editor-comment")
            .expect("Add to review")
            .center();
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();
        let drafts = tab.read_with(cx, |tab, cx| {
            tab.review
                .read(cx)
                .review
                .as_ref()
                .unwrap()
                .drafts()
                .map(|(_, _, m)| m.body.clone())
                .collect::<Vec<_>>()
        });
        assert_eq!(drafts, ["Why caps?"], "the comment as it was written");
    }

    /// The two marked lines are a change: one taken out, one put in, so
    /// the pick crosses the sides. The comment holds, and says what it is
    /// on, when sent.
    #[gpui::test]
    fn a_comment_on_a_pick_across_the_sides_holds(cx: &mut gpui::TestAppContext) {
        use crate::mcp::protocol::AppMessage;
        use crate::review::repo::tests::write;

        let (fixture, cx) = super::super::tests::fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "one\nTWO\nthree\n");
        let review = super::super::tests::open(&fixture, "a", cx);
        let agent = fixture.server.connect(1, "a", "t-a", cx);
        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        cx.run_until_parked();
        let path = tab.read_with(cx, |tab, cx| tab.diff.read(cx).files()[0].path().clone());
        // The gesture over "-two" and "+TWO": from the old line to the new.
        let range =
            DiffLineRange::new(path, DiffSide::Original, 2, 2).with_end_side(DiffSide::Modified);
        let opened = tab.read_with(cx, |tab, _| tab.editor.is_some());
        assert!(!opened, "no editor before the press");
        cx.update(|window, cx| tab.update(cx, |tab, cx| tab.on_lines(&range, window, cx)));
        cx.run_until_parked();
        let input = tab.read_with(cx, |tab, _| {
            tab.editor.as_ref().expect("the editor opens").input.clone()
        });
        cx.update(|window, cx| {
            input.update(cx, |input, cx| input.set_value("Why caps?", window, cx))
        });
        let at = cx.debug_bounds("editor-ask").expect("Comment now").center();
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();
        let Ok(AppMessage::Message(message)) = agent.try_recv() else {
            panic!("no comment delivered");
        };
        assert!(message.text.contains("Why caps?"), "{}", message.text);
    }

    /// The same, sent at once: what the agent is given holds the lines it
    /// is on and the words written about them.
    #[gpui::test]
    fn a_comment_sent_at_once_from_the_editor_reaches_the_agent(cx: &mut gpui::TestAppContext) {
        use crate::mcp::protocol::AppMessage;
        use crate::review::repo::tests::write;

        let (fixture, cx) = super::super::tests::fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "one\nTWO\nthree\n");
        let review = super::super::tests::open(&fixture, "a", cx);
        let agent = fixture.server.connect(1, "a", "t-a", cx);
        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        cx.run_until_parked();
        let path = tab.read_with(cx, |tab, cx| tab.diff.read(cx).files()[0].path().clone());
        let range = DiffLineRange::new(path, DiffSide::Modified, 2, 3);
        cx.update(|window, cx| tab.update(cx, |tab, cx| tab.on_lines(&range, window, cx)));
        cx.run_until_parked();
        let input = tab.read_with(cx, |tab, _| {
            tab.editor.as_ref().expect("the editor opens").input.clone()
        });
        cx.update(|window, cx| {
            input.update(cx, |input, cx| input.set_value("Why caps?", window, cx))
        });
        let at = cx.debug_bounds("editor-ask").expect("Comment now").center();
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();
        let Ok(AppMessage::Message(message)) = agent.try_recv() else {
            panic!("no comment delivered");
        };
        assert!(
            message.text.contains("```rust\nTWO\nthree\n```") && message.text.contains("Why caps?"),
            "{}",
            message.text
        );
    }

    /// The whole gesture on the code: drag two line numbers in the gutter,
    /// press the + it shows, write, and send at once. Every step is the
    /// real one — mouse and keys — and the agent is given both the lines
    /// and the words.
    #[gpui::test]
    fn marking_lines_in_the_gutter_and_pressing_plus_comments_them(cx: &mut gpui::TestAppContext) {
        use crate::mcp::protocol::AppMessage;
        use crate::review::repo::tests::write;
        use gpui::{Modifiers, MouseButton};

        let (fixture, cx) = super::super::tests::fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "one\nTWO\nthree\n");
        let review = super::super::tests::open(&fixture, "a", cx);
        let agent = fixture.server.connect(1, "a", "t-a", cx);
        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        cx.run_until_parked();

        // The revert marker stands on the row of the change's first line,
        // Modified line 2: the row of line 3 is one down.
        let marker = cx.debug_bounds("revert-lib.rs-0-button").expect("a marker");
        let y2 = marker.center().y;
        let y3 = y2 + cx.update(|window, _| window.line_height());

        // Find the column of line numbers by pressing along the row.
        let mut number = None;
        for x in (4..600).step_by(6) {
            let at = gpui::point(gpui::px(x as f32), y2);
            cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
            cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
            cx.run_until_parked();
            let seen = tab.read_with(cx, |tab, cx| tab.diff.read(cx).selected_lines());
            if seen.is_some() {
                number = Some(gpui::px(x as f32));
                break;
            }
        }
        let x = number.expect("a press on a line number selects that line");
        // Drag to the number below: two lines marked.
        let down = gpui::point(x, y2);
        let up = gpui::point(x, y3);
        cx.simulate_mouse_down(down, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(up, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(up, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            tab.read_with(cx, |tab, cx| tab.diff.read(cx).selected_lines())
                .map(|r| (r.side(), r.start(), r.end())),
            Some((DiffSide::Modified, 2, 3)),
            "the drag over two line numbers marks both lines"
        );

        // The + stands by the mark's end: find it by pressing along the row
        // until the editor opens. A press on the code disturbs the mark, so
        // the real test is the second press, over a mark freshly drawn.
        let mut plus = None;
        'find: for dx in (40..240).step_by(6) {
            let at = gpui::point(x + gpui::px(dx as f32), y3);
            cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
            cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
            cx.run_until_parked();
            if tab.read_with(cx, |tab, _| tab.editor.is_some()) {
                plus = Some(at);
                let at = cx.debug_bounds("editor-cancel").expect("Cancel").center();
                cx.simulate_click(at, Modifiers::none());
                cx.run_until_parked();
                break 'find;
            }
        }
        let plus = plus.expect("a press at the mark's end opens the editor");
        // Mark again, and press that +: what opens must be on both lines.
        cx.simulate_mouse_down(down, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(up, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(up, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        cx.simulate_mouse_down(plus, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(plus, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        let target = tab.read_with(cx, |tab, _| {
            match tab.editor.as_ref().map(|e| e.what.clone()) {
                Some(Writing::New { target, .. }) => Some(target),
                _ => None,
            }
        });
        assert!(
            matches!(
                target,
                Some(Target::Lines {
                    start: 2,
                    end: 3,
                    ..
                })
            ),
            "the + over a mark of two lines comments on both: {target:?}"
        );
        // Write, and send at once.
        cx.simulate_input("Why caps?");
        cx.run_until_parked();
        let at = cx.debug_bounds("editor-ask").expect("Comment now").center();
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();
        let Ok(AppMessage::Message(message)) = agent.try_recv() else {
            panic!("no comment delivered");
        };
        assert!(
            message.text.contains("Why caps?"),
            "the words: {}",
            message.text
        );
        assert!(
            message.text.contains("TWO\nthree"),
            "the marked lines are passed with it: {}",
            message.text
        );
    }

    /// Marking a line, pressing +, and writing: the field the tab opens
    /// takes the keyboard, and what is typed is what is kept.
    #[gpui::test]
    fn typing_in_the_comment_field_opened_on_a_line_reaches_it(cx: &mut gpui::TestAppContext) {
        use crate::review::repo::tests::write;
        use gpui::{Focusable as _, Modifiers, MouseButton};

        let (fixture, cx) = super::super::tests::fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "one\nTWO\nthree\n");
        let review = super::super::tests::open(&fixture, "a", cx);
        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        cx.run_until_parked();
        // Mark two lines by dragging their numbers, as the user does: the
        // diff holds the keyboard after it.
        let path = tab.read_with(cx, |tab, cx| tab.diff.read(cx).files()[0].path().clone());
        let range = DiffLineRange::new(path.clone(), DiffSide::Modified, 2, 3);
        cx.run_until_parked();
        let at = cx
            .debug_bounds("revert-lib.rs-0-button")
            .expect("a marker")
            .center();
        let down = gpui::point(at.x, at.y);
        let up = gpui::point(at.x, at.y + cx.update(|window, _| window.line_height()));
        cx.simulate_mouse_down(down, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(up, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(up, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        // Then the + at the end of the mark, pressed where it is drawn.
        let rows = cx.update(|window, _| window.line_height());
        let y3 = at.y + rows;
        let mut opened = false;
        for dx in (0..160).step_by(4) {
            let p = gpui::point(at.x + gpui::px(dx as f32) + gpui::px(20.), y3);
            cx.simulate_mouse_down(p, MouseButton::Left, Modifiers::none());
            cx.simulate_mouse_up(p, MouseButton::Left, Modifiers::none());
            cx.run_until_parked();
            if tab.read_with(cx, |tab, _| tab.editor.is_some()) {
                opened = true;
                break;
            }
            cx.update(|_, cx| {
                tab.update(cx, |tab, cx| {
                    tab.drop_editor(Which::Opened);
                    tab.diff.update(cx, |diff, cx| {
                        diff.set_selected_lines(Some(range.clone()), cx)
                    });
                })
            });
            cx.run_until_parked();
        }
        assert!(
            opened,
            "a press on the + at the end of the mark opens the field"
        );
        let input = tab.read_with(cx, |tab, _| {
            tab.editor.as_ref().expect("the editor opens").input.clone()
        });
        let focused = cx.update(|window, cx| {
            window
                .focused(cx)
                .is_some_and(|f| f == input.read(cx).focus_handle(cx))
        });
        assert!(focused, "the field holds the keyboard when it opens");
        cx.simulate_input("Why caps?");
        cx.run_until_parked();
        let value = input.read_with(cx, |input, _| input.value().to_string());
        assert_eq!(value, "Why caps?", "the field takes what is typed");
        // Add it to the review, as the buttons say.
        let at = cx
            .debug_bounds("editor-comment")
            .expect("Add to review")
            .center();
        cx.simulate_click(at, gpui::Modifiers::none());
        let drafts = tab.read_with(cx, |tab, cx| {
            tab.review
                .read(cx)
                .review
                .as_ref()
                .unwrap()
                .drafts()
                .map(|(_, _, m)| m.body.clone())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            drafts,
            ["Why caps?"],
            "the field written with the keyboard keeps its text"
        );
    }

    #[gpui::test]
    fn a_change_is_reverted_after_the_ask_and_undone_after(cx: &mut gpui::TestAppContext) {
        use crate::mcp::protocol::AppMessage;
        use crate::review::repo::tests::write;

        let (fixture, cx) = super::super::tests::fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "one\nTWO\nthree\n");
        let review = super::super::tests::open(&fixture, "a", cx);
        let agent = fixture.server.connect(1, "a", "t-a", cx);
        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        cx.run_until_parked();
        let held = || std::fs::read_to_string(fixture.repos.clone.join("lib.rs")).unwrap();

        let at = cx
            .debug_bounds("revert-lib.rs-0-button")
            .expect("a marker beside the change")
            .center();
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("revert-now").is_some(), "asked first");
        assert_eq!(held(), "one\nTWO\nthree\n", "nothing written yet");
        assert_eq!(
            tab.read_with(cx, |tab, _| tab
                .reverting
                .as_ref()
                .map(|(_, words)| words.clone())),
            Some("the change at lib.rs:2, back to the base".to_string()),
            "the ask names what it reaches"
        );

        let at = cx.debug_bounds("revert-now").expect("the ask").center();
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(held(), "one\ntwo\nthree\n", "the base's line came back");
        assert!(
            cx.debug_bounds("revert-lib.rs-0-button").is_none(),
            "the change is gone from the comparison, and its marker with it"
        );
        let Ok(AppMessage::Message(told)) = agent.try_recv() else {
            panic!("the agent was not told its code was reverted");
        };
        assert!(
            told.text.contains("reverted the change at lib.rs:2"),
            "{}",
            told.text
        );
        assert!(told.text.contains("Read it again"), "{}", told.text);

        let at = cx.debug_bounds("revert-undo").expect("the undo").center();
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            held(),
            "one\nTWO\nthree\n",
            "the undo put the agent's line back"
        );
        let Ok(AppMessage::Message(told)) = agent.try_recv() else {
            panic!("the agent was not told of the undo");
        };
        assert!(told.text.contains("undid a revert"), "{}", told.text);
        assert!(
            cx.debug_bounds("revert-lib.rs-0-button").is_some(),
            "and the change is there to revert again"
        );
    }

    /// The whole file, reverted from its header: what the base has there,
    /// the agent's changes to it gone.
    #[gpui::test]
    fn a_whole_file_is_reverted_from_its_header(cx: &mut gpui::TestAppContext) {
        use crate::review::repo::tests::write;

        let (fixture, cx) = super::super::tests::fixture(cx);
        write(&fixture.repos.clone, "lib.rs", "one\nTWO\nthree\nextra\n");
        let review = super::super::tests::open(&fixture, "a", cx);
        let mcp = cx.update(|_, cx| fixture.reviews.read(cx).shared.mcp.clone());
        let holder = Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let tab = cx.new(|cx| ReviewTab::new(review, mcp, window, cx));
            *keep.borrow_mut() = Some(tab.clone());
            gpui_component::Root::new(tab, window, cx)
        });
        let tab = holder.borrow_mut().take().unwrap();
        cx.run_until_parked();
        let held = || std::fs::read_to_string(fixture.repos.clone.join("lib.rs")).unwrap();

        let at = cx
            .debug_bounds("Revert-file-lib.rs")
            .expect("a Revert in the header")
            .center();
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            tab.read_with(cx, |tab, _| tab
                .reverting
                .as_ref()
                .map(|(_, words)| words.clone())),
            Some("all of lib.rs, back to the base".to_string()),
            "the ask names the whole file"
        );
        let at = cx.debug_bounds("revert-now").expect("the ask").center();
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(held(), "one\ntwo\nthree\n", "the file as the base has it");

        // The undo of a whole file compares a git mode against the file's own
        // permissions, which are the same thing written two ways: it refused
        // every time.
        let at = cx.debug_bounds("revert-undo").expect("the undo").center();
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            held(),
            "one\nTWO\nthree\nextra\n",
            "the undo of a whole file puts it back"
        );
    }
}
