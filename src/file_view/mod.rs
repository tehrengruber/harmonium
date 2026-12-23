//! An agent showing the user a file, in a tab of its own.
//!
//! # Showing a file must stay safe
//!
//! Whatever is added here — more kinds of file, more ways to show them —
//! keeps to these rules. They are why this is safe to give every agent,
//! sandboxed or not:
//!
//! - **Harmonium never opens a path an agent names.** It runs outside the
//!   agent's sandbox with the user's full access, so a path would reach files
//!   the sandbox hides. `show_file` lists `path` in
//!   [`file_params`](crate::mcp::protocol::Tool::file_params):
//!   `harmonium-mcp`, inside the sandbox, reads the file and sends its
//!   contents, so only what the agent could read anyway arrives here. See
//!   [`FileArg`].
//! - **The contents are untrusted.** An agent can send any bytes it likes,
//!   so they are checked by what they are, and anything not known to be
//!   inert is refused. The name must agree with them ([`Kind`]), but only
//!   ever refuses: it never makes bytes pass for something they are not.
//! - **Only what is inert is shown**: the plain image formats in [`check`];
//!   PDFs, which [`pdf`] has rendered to pixels in a process of their own,
//!   so that nothing of the document but its look reaches the app, and
//!   nothing it does to the renderer reaches it either; and text, as
//!   Markdown. Nothing that can run, load other files or reach the network —
//!   no SVG, HTML.
//! - **Markdown is parsed in the app**, as every message an agent sends
//!   already is: by the same renderer, kept as inert ([`crate::thread::markdown`]:
//!   no image loaded, only web and mail links clickable), raw HTML shown as
//!   its text, and bounded by [`MAX_TEXT_BYTES`]. The one markup the viewer
//!   reads is the two ways of folding a block ([`crate::fold`]: an HTML
//!   `<details>` and a `> [!type]-` callout), which are asked for by name and
//!   are otherwise text like any other tag; nothing else about them runs, loads
//!   or links. Unlike pixels it can be selected and copied: an agent can put a
//!   secret the user then pastes somewhere, which it can do in a message just
//!   the same. It is shown for that: a draft the user takes from. A new kind of
//!   file needs an argument like these.
//! - **Bounded**: an image's size and dimensions are capped before it is
//!   decoded. A PDF's renderer runs under limits on its memory and CPU time,
//!   and the pixels it sends back are capped a page.
//!   Known gap: the cap is per frame, and gpui decodes every frame of an
//!   animated GIF or WebP up front, so one with many large frames can still
//!   take a lot of memory. Closing it means decoding here with a pixel
//!   budget and handing gpui the result.
//!
//! What is shown is the bytes that were checked; later changes to the file
//! reach the tab only when the agent shows it again or the user reloads it.
//!
//! # Searching what is shown
//!
//! Every tab with text has a find bar, and the app's search shortcut reaches
//! whichever one is on screen ([`crate::workspace`]): a terminal's
//! scrollback, a review's diff, or a file's words. Text and Markdown search
//! in the app, which has their text already; a PDF cannot, because nothing
//! that parses a document runs here, so its text is read out and matched in
//! the renderer, and only the box of each match crosses back
//! ([`pdf`] and [`pdf_protocol`]). An image has nothing to search.
//!
//! # Opening and editing files
//!
//! The user can open any of an agent's files ([`Host::open_file`], from the
//! review), edit text and Markdown in its tab and save it. Opening is not
//! an exception to the first rule: the path is the user's pick, and is read
//! like every other, by the agent's `harmonium-mcp`. Only what [`opened`]
//! lets through is shown: what `show_file` shows, and other text. Saving goes
//! through it too ([`Mcp::file`]), which reads and
//! writes the file in the agent's sandbox: the app still opens no path, and
//! can write nothing the agent could not. A save replaces the file only if
//! it still holds what the user started from; otherwise the user picks
//! between their text and the file's. A reread file is as untrusted as a
//! shown one, and checked the same way ([`text_file`]).
//!
//! The agent's `harmonium-mcp` watches the files of its text tabs and says
//! when one changes on disk ([`Mcp::watch`]): a tab without edits shows it
//! at once, one with edits puts the choice to the user then, not only at
//! the next save. An agent's hooks get a note naming the files with
//! unsaved edits as every turn starts ([`UNSAVED_NOTICE`]): on disk they are
//! not what the user sees. And they ask before its edit tools write a file
//! ([`BEFORE_EDIT`]): with edits of it not saved, the user picks in
//! its tab whether the agent goes ahead, waits for a save, or stops. A
//! shell command writing the file asks nothing; the watch catches it.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::rc::Rc;
use std::sync::Arc;

use base64::Engine as _;
use gpui::{
    AnyWindowHandle, App, AppContext as _, Entity, Focusable, Image, ImageFormat, Render,
    WeakEntity, Window,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::extension::{
    AgentInfo, Extension, FileOpener, Host, OpenDone, Searchable, TabEdits, TabSearch, TabView,
    WorkspaceEvent,
};
use crate::mcp::protocol::{FileArg, FileOp, FileOutcome, Tool, MAX_FILE_BYTES};
use crate::mcp::{self, Call, FileDone, Mcp};
use crate::state::AgentId;

mod image_view;
mod pdf;
mod pdf_protocol;
mod text_file;

use image_view::ImageView;
use pdf::PdfView;
use text_file::TextFileView;

/// Reads and writes the file a tab shows, in its agent's sandbox: the
/// agent's [`Mcp::file`], or a stand-in in tests.
type Files = Rc<dyn Fn(FileOp, FileDone, &mut App)>;

const INSTRUCTIONS: &str = "\
show_file opens an image (PNG, JPEG, GIF, WebP, BMP), a PDF or a Markdown file in a harmonium \
tab beside your session, for what is better seen than described: a screenshot, a plot. \
Pass the tab id it answers with as tab to update that tab instead of opening another.\n\n\
Draft text that needs the user's input in a Markdown file and show it, rather than in your \
reply: a commit message, a pull request or issue, an email, a plan, a document. The user reads \
it rendered, selects and copies from it, and answers you; revise the file and show it again \
in the same tab. The user can also open your files in harmonium, edit and save them: read a \
file again before you change it yourself. When an edit of yours is refused because the user has \
unsaved edits of the file, do not change it some other way: ask the user.";

/// Larger text is refused: it is parsed and laid out in the app.
const MAX_TEXT_BYTES: usize = 1024 * 1024;

/// Larger images are refused: decoded, they would take a lot of memory, and
/// may exceed what the GPU takes as one texture.
const MAX_SIDE: u32 = 8192;

pub fn install(host: &Host, mcp: &Mcp, cx: &mut App) {
    text_file::init(cx);
    pdf::init(cx);
    let owned = Rc::new(RefCell::new(HashSet::new()));
    let texts = Rc::new(RefCell::new(HashMap::new()));
    let (forgets, forgets_texts) = (owned.clone(), texts.clone());
    host.subscribe(cx, move |event, _| {
        if let WorkspaceEvent::AgentRemoved { agent } = event {
            forgets
                .borrow_mut()
                .retain(|(owner, _): &(AgentId, String)| owner != agent);
            forgets_texts
                .borrow_mut()
                .retain(|(owner, _): &(AgentId, String), _| owner != agent);
        }
    })
    .detach();
    let tools = FileTools {
        host: host.clone(),
        mcp: mcp.clone(),
        owned,
        texts,
        window: Rc::default(),
    };
    let opens = tools.clone_handles();
    // A file open for the user changed on disk: shown as it is now, or,
    // with the user's edits, the choice between the two.
    let changes = tools.clone_handles();
    mcp.on_file_changed(
        move |agent, path, cx| {
            let Some(window) = *changes.window.borrow() else {
                return;
            };
            for (_, view) in changes.views_of(agent, path, cx) {
                window
                    .update(cx, |_, window, cx| {
                        view.update(cx, |view, cx| view.changed_on_disk(window, cx))
                    })
                    .ok();
            }
        },
        cx,
    );
    let asks = BeforeEdit {
        tools: tools.clone_handles(),
    };
    mcp.register_internal(BEFORE_EDIT, Rc::new(asks), cx);
    let notices = UnsavedNotice {
        tools: tools.clone_handles(),
    };
    mcp.register_internal(UNSAVED_NOTICE, Rc::new(notices), cx);
    mcp.register(Rc::new(tools), cx);
    host.register_extension(
        FileView {
            opener: Rc::new(move |agent, path, done, window, cx| {
                opens.open(agent, path, done, window, cx)
            }),
        },
        cx,
    );
}

/// The text views opened, by agent and tab id.
type TextTabs = HashMap<(AgentId, String), WeakEntity<TextFileView>>;

/// The tabs the tool opens, and the files the user opens.
struct FileView {
    opener: FileOpener,
}

impl Extension for FileView {
    fn file_opener(&self) -> Option<FileOpener> {
        Some(self.opener.clone())
    }
}

struct FileTools {
    host: Host,
    mcp: Mcp,
    /// The tabs `show_file` opened, by agent and tab id: the only ones it
    /// replaces. Some may have been closed since.
    owned: Rc<RefCell<HashSet<(AgentId, String)>>>,
    /// Those of them showing text, which the user may be editing: the same
    /// file shown or opened again goes into the view, rather than
    /// replacing it. The agent's `harmonium-mcp` watches their files.
    texts: Rc<RefCell<TextTabs>>,
    /// The window the tabs are in, as last shown in: where a change on
    /// disk is shown from outside any update.
    window: Rc<RefCell<Option<AnyWindowHandle>>>,
}

/// What `harmonium-mcp --before-edit` asks, from an agent's hook, before its
/// edit tool writes a file: see [`BeforeEdit`].
const BEFORE_EDIT: &str = "before_edit";

/// Answers [`BEFORE_EDIT`]: at once, to go ahead, unless the user has edits
/// of the file not saved yet, who is then asked in its tab.
struct BeforeEdit {
    tools: FileTools,
}

/// What `harmonium-mcp --unsaved-notice` asks, from an agent's hook, as a
/// turn starts: see [`UnsavedNotice`].
const UNSAVED_NOTICE: &str = "unsaved_notice";

/// Answers [`UNSAVED_NOTICE`] with a note for the agent naming its files the
/// user has edits of, not saved yet, or none: what is on disk is then not
/// what the user sees and talks about, and the agent cannot tell.
struct UnsavedNotice {
    tools: FileTools,
}

impl mcp::Tools for UnsavedNotice {
    fn instructions(&self) -> String {
        String::new()
    }

    fn tools(&self) -> Vec<Tool> {
        Vec::new()
    }

    fn call(&self, call: Call, _window: &mut Window, cx: &mut App) {
        let mut paths: Vec<String> = (self.tools.texts.borrow().iter())
            .filter(|((owner, _), _)| *owner == call.caller.id)
            .filter_map(|(_, view)| view.upgrade())
            .filter(|view| view.read(cx).unsaved())
            .map(|view| view.read(cx).path().to_string())
            .collect();
        paths.sort();
        paths.dedup();
        let notice = unsaved_notice(&paths, &call.caller.workdir);
        self.tools
            .mcp
            .answer(call.reply, Ok(json!({ "notice": notice })), cx);
    }
}

/// The note on the files at `paths`, named from `workdir` where they are
/// in it; `None` for none.
fn unsaved_notice(paths: &[String], workdir: &std::path::Path) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let listed: String = paths
        .iter()
        .map(|path| {
            let shown = std::path::Path::new(path)
                .strip_prefix(workdir)
                .map_or_else(|_| path.clone(), |relative| relative.display().to_string());
            format!("\n- {shown}")
        })
        .collect();
    Some(format!(
        "[harmonium] The user has unsaved edits of these files, open in harmonium:{listed}\n\
         What is on disk is not what the user sees and talks about. Before you read or change \
         them, ask the user to save them."
    ))
}

#[derive(Deserialize)]
struct BeforeEditParams {
    /// Absolute and resolved, as the agent's sandbox names it.
    path: String,
}

impl mcp::Tools for BeforeEdit {
    fn instructions(&self) -> String {
        String::new()
    }

    fn tools(&self) -> Vec<Tool> {
        Vec::new()
    }

    fn call(&self, call: Call, window: &mut Window, cx: &mut App) {
        let mcp = self.tools.mcp.clone();
        let Ok(params) = serde_json::from_value::<BeforeEditParams>(call.params) else {
            return mcp.answer(call.reply, Ok(json!({ "allow": true })), cx);
        };
        let agent = call.caller.id.clone();
        let unsaved = (self.tools.views_of(&agent, &params.path, cx).into_iter())
            .find(|(_, view)| view.read(cx).unsaved());
        let Some((tab, view)) = unsaved else {
            return mcp.answer(call.reply, Ok(json!({ "allow": true })), cx);
        };
        let reply = call.reply;
        let answer: text_file::EditAnswer = Box::new(move |allow, reason, cx| {
            mcp.answer(reply, Ok(json!({ "allow": allow, "reason": reason })), cx)
        });
        view.update(cx, |view, cx| {
            view.ask_edit(call.caller.name.clone(), answer, cx)
        });
        // In front of the user, who is to answer.
        let title = view.read(cx).title();
        let shown = editable(view, cx);
        self.tools
            .host
            .replace_tab(&agent, &tab, title.into(), shown, window, cx);
    }
}

#[derive(Deserialize)]
struct ShowFileParams {
    /// Read by `harmonium-mcp`, not by the app; see the module docs.
    path: FileArg,
    /// A tab an earlier call opened, to show this file in instead of a new
    /// one.
    #[serde(default)]
    tab: Option<String>,
}

#[derive(Serialize)]
struct ShowFileResult {
    /// The tab it is shown in; what `tab` takes to replace it.
    tab: String,
    /// The file shown, as the agent's sandbox names it.
    shown: String,
    format: &'static str,
    #[serde(flatten)]
    extent: Extent,
}

/// How much of it there is, in what its format counts.
#[derive(Serialize)]
#[serde(untagged)]
enum Extent {
    /// An image's, in pixels.
    Image {
        width: u32,
        height: u32,
    },
    Pdf {
        pages: usize,
    },
    Markdown {
        lines: usize,
    },
}

impl mcp::Tools for FileTools {
    fn instructions(&self) -> String {
        INSTRUCTIONS.into()
    }

    fn tools(&self) -> Vec<Tool> {
        tools()
    }

    fn call(&self, call: Call, window: &mut Window, cx: &mut App) {
        let Call {
            caller,
            tool,
            params,
            reply,
        } = call;
        let params: ShowFileParams = match serde_json::from_value(params) {
            Ok(params) => params,
            Err(error) => {
                let error = format!("invalid arguments for {tool}: {error}");
                return self.mcp.answer::<()>(reply, Err(error), cx);
            }
        };
        let tab = params.tab;
        if let Some(tab) = &tab {
            if !self
                .owned
                .borrow()
                .contains(&(caller.id.clone(), tab.clone()))
            {
                return self.mcp.answer::<()>(reply, Err(not_yours(tab)), cx);
            }
        }
        let tools = self.clone_handles();
        // Off the UI thread: an image is checked whole, and a PDF's renderer
        // started on it.
        let checked = cx.background_spawn(async move { load(params.path) });
        window
            .spawn(cx, async move |cx| {
                let result = match checked.await {
                    Ok(shown) => cx
                        .update(|window, cx| tools.show(shown, tab, &caller.id, window, cx))
                        .unwrap_or_else(|_| Err("harmonium is closing".into())),
                    Err(error) => Err(error),
                };
                cx.update(|_, cx| tools.mcp.answer(reply, result, cx)).ok();
            })
            .detach();
    }
}

fn not_yours(tab: &str) -> String {
    format!(
        "there is no tab {tab} of yours from show_file: the user may have closed it. \
         Leave out tab to open a new one."
    )
}

impl FileTools {
    fn clone_handles(&self) -> Self {
        Self {
            host: self.host.clone(),
            mcp: self.mcp.clone(),
            owned: self.owned.clone(),
            texts: self.texts.clone(),
            window: self.window.clone(),
        }
    }

    /// The agent's text tabs showing the file at `path`, with their views.
    fn views_of(
        &self,
        agent: &AgentId,
        path: &str,
        cx: &App,
    ) -> Vec<(String, Entity<TextFileView>)> {
        let texts = self.texts.borrow();
        let views = texts
            .iter()
            .filter(|((owner, _), _)| owner == agent)
            .filter_map(|((_, tab), view)| Some((tab.clone(), view.upgrade()?)));
        views
            .filter(|(_, view)| view.read(cx).path() == path)
            .collect()
    }

    /// Have the agent's `harmonium-mcp` watch the files of its text tabs,
    /// as they are now.
    fn rewatch(&self, agent: &AgentId, cx: &mut App) {
        let mut paths: Vec<String> = (self.texts.borrow().iter())
            .filter(|((owner, _), _)| owner == agent)
            .filter_map(|(_, view)| Some(view.upgrade()?.read(cx).path().to_string()))
            .collect();
        paths.sort();
        paths.dedup();
        self.mcp.watch(agent, paths, cx);
    }

    /// Open the agent's file at `path`, relative to its working directory,
    /// for the user: read in its sandbox, and shown as [`opened`] can, in
    /// the tab already showing it if there is one.
    fn open(
        &self,
        agent: &AgentInfo,
        path: String,
        done: OpenDone,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(absolute) = agent.workdir.join(&path).to_str().map(String::from) else {
            return done(Err(format!("{path}: only UTF-8 paths are supported")), cx);
        };
        let agent = agent.id.clone();
        let (sender, read) = futures::channel::oneshot::channel();
        let op = FileOp::Read {
            path: absolute.clone(),
        };
        self.mcp.file(
            &agent,
            op,
            Box::new(move |outcome, _| {
                let _ = sender.send(outcome);
            }),
            cx,
        );
        let tools = self.clone_handles();
        window
            .spawn(cx, async move |cx| {
                let outcome = (read.await).unwrap_or_else(|_| Err("harmonium is closing".into()));
                let loaded = match outcome {
                    Ok(FileOutcome::Read { file }) => {
                        // Off the UI thread, as for show_file.
                        cx.background_spawn(async move { opened(file) }).await
                    }
                    Ok(FileOutcome::Failed { error }) | Err(error) => Err(error),
                    Ok(_) => Err("the agent's session answered a read with a write".into()),
                };
                let shown = cx
                    .update(|window, cx| {
                        let loaded = loaded?;
                        // Where it is shown already, in place.
                        let tab = (tools.texts.borrow().iter())
                            .filter(|((owner, _), _)| *owner == agent)
                            .find(|(_, view)| {
                                view.upgrade()
                                    .is_some_and(|view| view.read(cx).path() == absolute)
                            })
                            .map(|((_, tab), _)| tab.clone());
                        tools.show(loaded, tab, &agent, window, cx).map(|_| ())
                    })
                    .unwrap_or_else(|_| Err("harmonium is closing".into()));
                cx.update(|_, cx| done(shown, cx)).ok();
            })
            .detach();
    }

    /// Put `shown` in front of the user: in `tab`, or a new tab.
    fn show(
        &self,
        shown: Loaded,
        tab: Option<String>,
        agent: &AgentId,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<ShowFileResult, String> {
        let title = shown
            .path
            .rsplit('/')
            .find(|part| !part.is_empty())
            .unwrap_or(&shown.path)
            .to_string();
        let path = shown.path.clone();
        let key = tab.as_ref().map(|tab| (agent.clone(), tab.clone()));
        let editing = key
            .as_ref()
            .and_then(|key| self.texts.borrow().get(key).and_then(WeakEntity::upgrade));
        let mut text_file = None;
        let markdown = matches!(shown.content, Content::Markdown(_));
        let format = if markdown { "markdown" } else { "text" };
        let (format, extent, view) = match (shown.content, editing) {
            // The same file again: into the view, which keeps the user's
            // place, and their edits if they have any.
            (Content::Markdown(text) | Content::Code(text), Some(view))
                if view.read(cx).path() == path =>
            {
                let lines = text.text.lines().count();
                view.update(cx, |view, cx| view.shown_again(text, window, cx));
                text_file = Some(view.downgrade());
                (format, Extent::Markdown { lines }, editable(view, cx))
            }
            (_, Some(view)) if view.read(cx).unsaved() => {
                return Err(format!(
                    "the user has unsaved edits of {} in tab {}: leave out tab to show \
                     this file in a new one",
                    view.read(cx).path(),
                    tab.unwrap_or_default()
                ));
            }
            (
                Content::Image {
                    image,
                    width,
                    height,
                },
                _,
            ) => {
                let format = image.format.extension();
                let size = (width, height);
                let view = cx.new(|_| ImageView::new(path, image, size));
                (format, Extent::Image { width, height }, view.into())
            }
            (Content::Pdf(document), _) => {
                let pages = document.pages();
                let view = cx.new(|cx| PdfView::new(path, document, window, cx));
                ("pdf", Extent::Pdf { pages }, searchable(view, cx))
            }
            (Content::Markdown(text) | Content::Code(text), _) => {
                let lines = text.text.lines().count();
                let files: Files = {
                    let (mcp, agent) = (self.mcp.clone(), agent.clone());
                    Rc::new(move |op, done, cx| mcp.file(&agent, op, done, cx))
                };
                let view = cx.new(|cx| TextFileView::new(path, text, markdown, files, cx));
                // Closed: its file no longer watched. After the release,
                // when the view is gone from the tabs counted.
                let (tools, owner) = (self.clone_handles(), agent.clone());
                cx.observe_release(&view, move |_, cx| {
                    cx.defer(move |cx| tools.rewatch(&owner, cx))
                })
                .detach();
                text_file = Some(view.downgrade());
                (format, Extent::Markdown { lines }, editable(view, cx))
            }
        };
        let tab = match tab {
            Some(tab) => {
                if !self
                    .host
                    .replace_tab(agent, &tab, title.into(), view, window, cx)
                {
                    // Closed by the user: gone for good.
                    let key = (agent.clone(), tab.clone());
                    self.owned.borrow_mut().remove(&key);
                    self.texts.borrow_mut().remove(&key);
                    return Err(not_yours(&tab));
                }
                tab
            }
            None => {
                let tab = self
                    .host
                    .open_tab(agent, title.into(), view, window, cx)
                    .ok_or_else(|| "harmonium no longer has you as an agent".to_string())?;
                self.owned.borrow_mut().insert((agent.clone(), tab.clone()));
                tab
            }
        };
        let key = (agent.clone(), tab.clone());
        match text_file {
            Some(view) => self.texts.borrow_mut().insert(key, view),
            None => self.texts.borrow_mut().remove(&key),
        };
        *self.window.borrow_mut() = Some(window.window_handle());
        self.rewatch(agent, cx);
        Ok(ShowFileResult {
            tab,
            shown: shown.path,
            format,
            extent,
        })
    }
}

/// `show_file`, the one tool.
/// `view`, given the keyboard while its tab is shown: it pages on Page Up
/// and Page Down.
fn focused<V: Render + Focusable>(view: Entity<V>, cx: &App) -> TabView {
    TabView {
        focus: Some(view.focus_handle(cx)),
        view: view.into(),
        edits: None,
        search: None,
    }
}

/// [`focused`], for a view whose text the user can search: the app's search
/// shortcut reaches its find bar while the tab is on screen.
fn searchable<V: Render + Focusable + Searchable>(view: Entity<V>, cx: &App) -> TabView {
    let search = TabSearch::of(&view);
    TabView {
        search: Some(search),
        ..focused(view, cx)
    }
}

/// [`searchable`], for a view the user edits: its tab is marked while it has
/// unsaved edits, and closing it asks first.
fn editable(view: Entity<TextFileView>, cx: &App) -> TabView {
    TabView {
        edits: Some(TabEdits::of(&view)),
        ..searchable(view, cx)
    }
}

fn tools() -> Vec<Tool> {
    vec![Tool {
        name: "show_file".into(),
        description: format!(
            "Show the user a file in a new tab of yours in harmonium, or in place of what \
             a tab it opened before shows, and switch your session's view to it. Images \
             (PNG, JPEG, GIF, WebP or BMP), PDFs and Markdown are allowed, named {SHOWN}, \
             and refused unless the content is what the name says; at most {} MiB, images \
             at most {MAX_SIDE} pixels a side, PDFs at most {} pages, not \
             password-protected, Markdown UTF-8 and at most {} KiB. Markdown is rendered, \
             selectable and copied as its source, without images, raw HTML shown as \
             written except that two blocks fold to a bar the user clicks to open: an \
             HTML <details> with its <summary>, and an Obsidian callout whose marker \
             carries a sign (`> [!note]- Title` collapsed, `+` open), each tag and marker \
             at the left margin with a blank line between it and the body (a bare `>` \
             line under a callout's marker). Use them for what the user should not \
             have to scroll past. \
             Anything else is refused, and the answer says why.",
            MAX_FILE_BYTES / 1024 / 1024,
            pdf::MAX_PAGES,
            MAX_TEXT_BYTES / 1024,
        ),
        input_schema: json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "The file, absolute or relative to your working directory."
                },
                "tab": {
                    "type": "string",
                    "description": "The tab an earlier show_file answered with, to show this file there in place of what it shows. Leave out for a new tab."
                }
            },
            "required": ["path"]
        }),
        waits_on_user: false,
        file_params: vec!["path".into()],
    }]
}

/// A file that passed [`check`], or a PDF its renderer has read.
struct Loaded {
    path: String,
    content: Content,
}

enum Content {
    Image {
        image: Arc<Image>,
        width: u32,
        height: u32,
    },
    Pdf(pdf::Document),
    Markdown(TextFile),
    /// Any other text, opened by the user: edited, highlighted as its
    /// language.
    Code(TextFile),
}

/// A Markdown file as [`text_file`] checked it.
#[derive(Clone, Debug, PartialEq)]
struct TextFile {
    text: String,
    /// The bytes as they were sent, base64: what a save expects to find.
    raw: String,
    /// Began with a byte order mark, which `text` leaves out and a save
    /// puts back.
    bom: bool,
}

/// The bytes of a [`FileArg`]'s `content`, if they are not too many.
fn decode(path: &str, content: &str) -> Result<Vec<u8>, String> {
    // Checked here too: the sender is the agent's, and need not have.
    if content.len() as u64 > MAX_FILE_BYTES.div_ceil(3) * 4 {
        return Err(format!(
            "{path} is larger than {} MiB",
            MAX_FILE_BYTES / 1024 / 1024
        ));
    }
    base64::engine::general_purpose::STANDARD
        .decode(content)
        .map_err(|error| format!("{path}: the content is not base64: {error}"))
}

/// `file` as Markdown, if its content is [`text`]: for a file read again,
/// whose name was checked when it was first shown.
fn text_file(file: &FileArg) -> Result<TextFile, String> {
    let path = &file.path;
    let bytes = decode(path, &file.content)?;
    let found = kind(&bytes).map_err(|error| format!("{path}: {error}"))?;
    if found != Kind::Markdown {
        return Err(format!("{path}: the content is {}", found.label()));
    }
    checked_text(path, bytes, file.content.clone())
}

/// `bytes`, which [`kind`] found could be text, sent as `raw`.
fn checked_text(path: &str, bytes: Vec<u8>, raw: String) -> Result<TextFile, String> {
    let bom = bytes.starts_with("\u{feff}".as_bytes());
    let text = text(bytes).map_err(|error| format!("{path}: {error}"))?;
    Ok(TextFile { text, raw, bom })
}

/// What a file is shown as. Its name says which, and its content must
/// agree: the name alone decides nothing.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Image(ImageFormat),
    Pdf,
    Markdown,
}

impl Kind {
    /// What a file named `path` must hold.
    fn named(path: &str) -> Result<Self, String> {
        let name = path.rsplit('/').next().unwrap_or(path);
        let extension = name
            .rsplit_once('.')
            .map(|(_, extension)| extension.to_ascii_lowercase())
            .unwrap_or_default();
        Ok(match extension.as_str() {
            "png" => Self::Image(ImageFormat::Png),
            "jpg" | "jpeg" => Self::Image(ImageFormat::Jpeg),
            "gif" => Self::Image(ImageFormat::Gif),
            "webp" => Self::Image(ImageFormat::Webp),
            "bmp" => Self::Image(ImageFormat::Bmp),
            "pdf" => Self::Pdf,
            "md" | "markdown" => Self::Markdown,
            _ => return Err(format!("only {SHOWN} files are shown")),
        })
    }

    fn label(self) -> &'static str {
        match self {
            Self::Image(format) => format.extension(),
            Self::Pdf => "pdf",
            Self::Markdown => "markdown",
        }
    }
}

/// The names [`Kind::named`] takes.
const SHOWN: &str = ".png, .jpg, .jpeg, .gif, .webp, .bmp, .pdf, .md and .markdown";

/// What `bytes` are by their first bytes, before anything reads further:
/// an image format [`check`] knows, a PDF, or otherwise only possibly text,
/// which [`text`] decides.
fn kind(bytes: &[u8]) -> Result<Kind, String> {
    if pdf::is_pdf(bytes) {
        return Ok(Kind::Pdf);
    }
    match image::guess_format(bytes) {
        Ok(guessed) => shown_format(guessed).map(Kind::Image),
        Err(_) => Ok(Kind::Markdown),
    }
}

/// What `file` holds, ready to show, if its name and content agree on an
/// image [`check`] lets through, a PDF [`pdf::open`] can read, or [`text`].
fn load(file: FileArg) -> Result<Loaded, String> {
    let FileArg { path, content } = file;
    let named = Kind::named(&path).map_err(|error| format!("{path}: {error}"))?;
    let bytes = decode(&path, &content)?;
    let found = kind(&bytes).map_err(|error| format!("{path}: {error}"))?;
    if found != named {
        return Err(format!(
            "{path}: the name says {}, the content is {}",
            named.label(),
            found.label()
        ));
    }
    if found == Kind::Markdown {
        let markdown = checked_text(&path, bytes, content)?;
        return Ok(Loaded {
            path,
            content: Content::Markdown(markdown),
        });
    }
    if found == Kind::Pdf {
        let document = pdf::open(bytes).map_err(|error| format!("{path}: {error}"))?;
        return Ok(Loaded {
            path,
            content: Content::Pdf(document),
        });
    }
    let (format, width, height) = check(&bytes).map_err(|error| format!("{path}: {error}"))?;
    let image = Arc::new(Image::from_bytes(format, bytes));
    Ok(Loaded {
        path,
        content: Content::Image {
            image,
            width,
            height,
        },
    })
}

/// What a file the user opened is shown as: what [`load`] shows, by its
/// name, and any other text in the editor. Otherwise why it is not shown.
fn opened(file: FileArg) -> Result<Loaded, String> {
    if Kind::named(&file.path).is_ok() {
        return load(file);
    }
    let path = file.path.clone();
    let cannot = |why: &str| format!("{path} cannot be opened: {why}");
    let bytes = decode(&path, &file.content)?;
    match kind(&bytes) {
        Ok(Kind::Markdown) => {}
        Ok(found) => return Err(cannot(&format!("it is {}", found.label()))),
        Err(error) => return Err(cannot(&error)),
    }
    let text = checked_text(&path, bytes, file.content).map_err(|error| {
        // Said without the path, which `cannot` puts first.
        cannot(error.strip_prefix(&format!("{path}: ")).unwrap_or(&error))
    })?;
    Ok(Loaded {
        path,
        content: Content::Code(text),
    })
}

/// `bytes` as text, if they are: UTF-8, without control characters but
/// whitespace, and not too long.
fn text(bytes: Vec<u8>) -> Result<String, String> {
    let not_text = || "the content is not text".to_string();
    let mut text = String::from_utf8(bytes).map_err(|_| not_text())?;
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r' | '\x0c'))
    {
        return Err(not_text());
    }
    if text.len() > MAX_TEXT_BYTES {
        return Err(format!("text is larger than {} KiB", MAX_TEXT_BYTES / 1024));
    }
    if text.starts_with('\u{feff}') {
        text.drain(..'\u{feff}'.len_utf8());
    }
    Ok(text)
}

/// `guessed` as gpui takes it, if it is a format that is shown.
fn shown_format(guessed: image::ImageFormat) -> Result<ImageFormat, String> {
    Ok(match guessed {
        image::ImageFormat::Png => ImageFormat::Png,
        image::ImageFormat::Jpeg => ImageFormat::Jpeg,
        image::ImageFormat::Gif => ImageFormat::Gif,
        image::ImageFormat::WebP => ImageFormat::Webp,
        image::ImageFormat::Bmp => ImageFormat::Bmp,
        other => {
            return Err(format!(
                "{} images are not shown; only PNG, JPEG, GIF, WebP and BMP",
                other.extensions_str().first().unwrap_or(&"these")
            ))
        }
    })
}

/// What `bytes` are, if they are an image safe to show: its format and size.
fn check(bytes: &[u8]) -> Result<(ImageFormat, u32, u32), String> {
    let guessed = image::guess_format(bytes).map_err(|_| "not an image".to_string())?;
    let format = shown_format(guessed)?;
    let (width, height) = image::ImageReader::with_format(Cursor::new(bytes), guessed)
        .into_dimensions()
        .map_err(|error| format!("not a readable {}: {error}", format.extension()))?;
    if width == 0 || height == 0 {
        return Err("the image is empty".into());
    }
    if width > MAX_SIDE || height > MAX_SIDE {
        return Err(format!(
            "{width}×{height} is too large; at most {MAX_SIDE} pixels a side are shown"
        ));
    }
    Ok((format, width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1×1 PNG.
    const PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8,
        0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    /// [`PNG`] with its header claiming `width`×`height` instead.
    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = PNG[..16].to_vec();
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes.extend(&PNG[24..29]);
        // The chunk's CRC covers its type and data.
        let crc = !bytes[12..].iter().fold(!0u32, |crc, &byte| {
            (0..8).fold(crc ^ u32::from(byte), |crc, _| {
                (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg())
            })
        });
        bytes.extend(crc.to_be_bytes());
        bytes.extend(&PNG[33..]);
        bytes
    }

    fn file(path: &str, bytes: &[u8]) -> FileArg {
        FileArg {
            path: path.into(),
            content: base64::engine::general_purpose::STANDARD.encode(bytes),
        }
    }

    #[test]
    fn a_file_is_shown_only_as_what_both_name_and_content_say() {
        let loaded = load(file("/work/plot.PNG", PNG)).unwrap();
        let Content::Image {
            image,
            width,
            height,
        } = loaded.content
        else {
            panic!("not an image")
        };
        assert_eq!((image.format, width, height), (ImageFormat::Png, 1, 1));
        let loaded = load(file("/work/draft.md", b"\xef\xbb\xbf# Draft\n")).unwrap();
        let Content::Markdown(markdown) = loaded.content else {
            panic!("not text")
        };
        assert_eq!(
            markdown.text, "# Draft\n",
            "the byte order mark is left out"
        );
        assert!(markdown.bom, "and put back on a save");
        // Named like an image, but text: refused, without showing it.
        let error = load(file("/work/secret.png", b"password=hunter2\n"))
            .err()
            .unwrap();
        assert!(error.contains("the content is markdown"), "{error}");
        assert!(
            !error.contains("hunter2"),
            "the answer leaked the file: {error}"
        );
        // Named like text, but an image, or a JPEG named like a PNG.
        let error = load(file("/work/notes.md", PNG)).err().unwrap();
        assert!(error.contains("the name says markdown"), "{error}");
        let jpeg = [0xff, 0xd8, 0xff, 0xe0, 0, 0x10, b'J', b'F', b'I', b'F', 0];
        let error = load(file("/work/plot.png", &jpeg)).err().unwrap();
        assert!(error.contains("the content is jpg"), "{error}");
        // Named like text, but binary.
        let error = load(file("/work/notes.md", b"a\0b")).err().unwrap();
        assert!(error.contains("not text"), "{error}");
    }

    #[test]
    fn other_names_are_refused_before_the_content_is_looked_at() {
        for path in [
            "/work/notes.txt",
            "/work/Makefile",
            "/work/a.svg",
            "/work/.md/x",
        ] {
            let error = load(file(path, PNG)).err().unwrap();
            assert!(error.contains("only .png"), "{path}: {error}");
        }
    }

    #[test]
    fn only_text_short_enough_is_shown() {
        assert!(text(b"tabs\tand\r\nnew lines".to_vec()).is_ok());
        assert!(text(vec![0xff, 0xfe, b'a', 0]).is_err(), "not UTF-8");
        assert!(text(b"\x1b[31mred".to_vec()).is_err(), "an escape");
        let long = "a".repeat(MAX_TEXT_BYTES + 1);
        let error = text(long.into_bytes()).unwrap_err();
        assert!(error.contains("larger than"), "{error}");
    }

    #[test]
    fn content_that_is_not_base64_or_too_large_is_refused() {
        let broken = FileArg {
            path: "a.png".into(),
            content: "not base64!".into(),
        };
        assert!(load(broken).err().unwrap().contains("not base64"));
        let huge = FileArg {
            path: "a.png".into(),
            content: "A".repeat(usize::try_from(MAX_FILE_BYTES).unwrap() * 2),
        };
        assert!(load(huge).err().unwrap().contains("larger than"));
    }

    #[test]
    fn svg_and_other_formats_are_refused() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg"><image href="/etc/passwd"/></svg>"#;
        assert!(check(svg).is_err());
        let tiff = [0x49, 0x49, 0x2a, 0x00, 0x08, 0x00, 0x00, 0x00];
        let error = check(&tiff).unwrap_err();
        assert!(error.contains("not shown"), "{error}");
    }

    #[test]
    fn huge_or_empty_images_are_refused() {
        let error = check(&png_header(MAX_SIDE + 1, 1)).unwrap_err();
        assert!(error.contains("too large"), "{error}");
        assert!(check(&png_header(MAX_SIDE, MAX_SIDE)).is_ok());
        assert!(check(&png_header(0, 1)).is_err());
    }

    #[test]
    fn the_answer_gives_only_its_formats_extent() {
        let answer = |format, extent| {
            serde_json::to_value(ShowFileResult {
                tab: "t1".into(),
                shown: "/work/a".into(),
                format,
                extent,
            })
            .unwrap()
        };
        let image = answer(
            "png",
            Extent::Image {
                width: 3,
                height: 2,
            },
        );
        assert_eq!(
            image,
            json!({"tab": "t1", "shown": "/work/a", "format": "png", "width": 3, "height": 2})
        );
        let text = answer("markdown", Extent::Markdown { lines: 7 });
        assert_eq!(
            text,
            json!({"tab": "t1", "shown": "/work/a", "format": "markdown", "lines": 7})
        );
    }

    #[test]
    fn the_unsaved_notice_names_the_files_from_the_agents_directory() {
        let work = std::path::Path::new("/work");
        assert_eq!(unsaved_notice(&[], work), None);
        let notice = unsaved_notice(&["/work/doc/a.md".into(), "/elsewhere/b.md".into()], work)
            .expect("a notice");
        assert!(
            notice.contains("\n- doc/a.md\n- /elsewhere/b.md\n"),
            "{notice}"
        );
        assert!(notice.contains("ask the user to save them"), "{notice}");
    }

    #[test]
    fn the_tool_asks_for_its_file_to_be_read_in_the_sandbox() {
        let tools = tools();
        assert_eq!(tools[0].file_params, ["path"]);
    }
}
