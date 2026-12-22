//! PDFs, shown as a column of pages rendered as they come into view.
//!
//! hayro does the rendering, in a `harmonium-pdf` process of the tab's own
//! (see [`renderer`]), never in the app: a document can exhaust what hayro
//! takes — memory, stack, time — and that must end the renderer, not
//! harmonium and every agent in it. What reaches the app is pixels, through
//! shared memory, and page sizes it checks.
//!
//! hayro interprets only the page contents: no scripts, forms, links,
//! attachments or other files, and it reads nothing but the bytes it is
//! handed. Fonts a document does not embed come from those built into it.
//!
//! Pages are rendered at the size they are shown, on the screen's pixels, so
//! they stay sharp at any zoom; those well out of view are let go.
//!
//! # Searching
//!
//! The same rule holds for a search ([`crate::text::occurrences`] is what the
//! app does over text it already has; here it cannot): the document's text is
//! read out, matched and thrown away in the renderer, which sends back the box
//! of each match and nothing else — no words, no lengths of anything the app
//! has to trust. [`protocol::read_hits`] bounds every box to the page it is on
//! before it reaches here.
//!
//! One job at a time goes to the renderer, so a search waits behind the page
//! being rendered, and typing while a search is running asks nothing until the
//! answer comes back: the tab re-searches only when it has nothing in flight.
//! What the renderer found is shown as boxes over the pages and stepped
//! through; it keeps each page's text, so the second query is a scan rather
//! than another read of the document.

mod renderer;

use std::sync::{mpsc, Arc};

use futures::StreamExt as _;
use gpui::{
    actions, div, img, point, prelude::FluentBuilder as _, px, relative, size, App,
    AppContext as _, ClickEvent, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, KeyBinding, KeyDownEvent, ParentElement as _, Point, Render, RenderImage,
    ScrollHandle, SharedString, Size, StatefulInteractiveElement as _, Styled as _, Subscription,
    Task, Window,
};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::scroll::{Scrollbar, ScrollbarAxis, ScrollbarMode};

use super::pdf_protocol::{self as protocol, Hit, Request};
use crate::extension::Searchable;
use crate::{paging, theme, ui};
use renderer::{RenderError, Renderer};

pub use protocol::MAX_PAGES;

actions!(pdf_view, [Find]);

/// The view's key context, where [`Find`] is bound.
const CONTEXT: &str = "PdfView";

/// At most this many matches are drawn as well as stepped to: past it the
/// boxes cost more to lay out than they are worth.
const MOST_DRAWN: usize = 200;

pub fn init(cx: &mut App) {
    cx.bind_keys([KeyBinding::new(
        crate::platform::keys::FIND,
        Find,
        Some(CONTEXT),
    )]);
}

/// Whether `bytes` claim to be a PDF. Readers also take one with the header
/// further in, but then anything mentioning it, like this file, would be
/// taken for a PDF and refused as a broken one.
pub fn is_pdf(bytes: &[u8]) -> bool {
    bytes.starts_with(b"%PDF-")
}

/// A PDF its renderer has read: ready for a tab.
pub struct Document {
    renderer: Renderer,
    /// The pages' sizes, in points.
    sizes: Vec<Size<f32>>,
}

impl Document {
    pub fn pages(&self) -> usize {
        self.sizes.len()
    }
}

/// Starts a renderer on `bytes`. Blocks while it reads them.
pub fn open(bytes: Vec<u8>) -> Result<Document, String> {
    let (renderer, sizes) = Renderer::open(bytes)?;
    let sizes = sizes
        .into_iter()
        .map(|(width, height)| size(width, height))
        .collect();
    Ok(Document { renderer, sizes })
}

/// Scales the view may be zoomed to, in screen pixels per point.
const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 8.;

/// What one step of the buttons multiplies the zoom by.
const STEP: f32 = 1.25;

/// Room around and between pages.
const GAP: f32 = 12.;

#[derive(Clone, Copy, PartialEq)]
enum Zoom {
    /// The widest page as wide as the tab: until the user zooms, and again
    /// after "Fit".
    FitWidth,
    /// Screen pixels per point.
    Scale(f32),
}

struct Page {
    /// In points.
    size: Size<f32>,
    image: Option<Arc<RenderImage>>,
    /// The renderer could not render it: not asked again.
    failed: bool,
}

/// A match's box, in the page's points, and whether the tab is on it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Mark {
    rect: [f32; 4],
    current: bool,
}

/// A search of the document's text: the field, where what was found is, and
/// which of those the tab is on.
struct Found {
    input: Entity<InputState>,
    /// Every match, in reading order.
    hits: Vec<Hit>,
    /// There were more matches than the renderer reports.
    more: bool,
    current: usize,
    /// The search could not be run: the renderer was given up on, or the
    /// document has no text a search could read.
    failed: bool,
    /// A search is in flight, so nothing is asked until it answers.
    waiting: bool,
    /// What the search in flight, or the last answer, was for.
    asked: SharedString,
    _input: Subscription,
}

pub struct PdfView {
    path: String,
    pages: Vec<Page>,
    /// The widest page's width, in points.
    widest: f32,
    zoom: Zoom,
    scroll: ScrollHandle,
    /// Held while the tab is shown, for Page Up and Page Down.
    focus: FocusHandle,
    /// The page number: the page in view, or one typed to go to.
    page_input: Entity<InputState>,
    /// The page the field last showed, to update it only when that changes,
    /// and never under the user's typing.
    shown_page: usize,
    /// To the thread that drives the renderer.
    requests: mpsc::Sender<Ask>,
    /// The page being rendered: one at a time, so a fast scroll does not
    /// queue pages long out of view.
    in_flight: Option<usize>,
    /// The renderer is given up on: no more pages come.
    stopped: bool,
    /// A search of the text, while the bar is open.
    found: Option<Found>,
    /// The matches' boxes, by page, for drawing.
    marks: Vec<Vec<Mark>>,
    _subscription: Subscription,
    _results: Task<()>,
}

impl PdfView {
    pub fn new(
        path: String,
        document: Document,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let Document { renderer, sizes } = document;
        let stopper = renderer.stopper();
        let (requests, results, started) = drive(renderer);
        // Ends the renderer with the tab, and gpui keeps an image it drew in
        // the GPU atlas until told it is gone.
        cx.on_release_in(window, move |this, window, cx| {
            stopper.stop();
            for page in &mut this.pages {
                if let Some(image) = page.image.take() {
                    cx.drop_image(image, Some(window));
                }
            }
        })
        .detach();
        let results = cx.spawn(async move |this, cx| {
            let mut results = results;
            while let Some(reply) = results.next().await {
                if this
                    .update(cx, |this, cx| this.answered(reply, cx))
                    .is_err()
                {
                    return;
                }
            }
            // The thread driving the renderer is gone: no answer is coming
            // for anything it was asked, and a search would wait forever.
            let _ = this.update(cx, |this, cx| this.given_up(cx));
        });

        let widest = sizes.iter().map(|size| size.width).fold(0., f32::max);
        let page_input = cx.new(|cx| InputState::new(window, cx).default_value("1"));
        let subscription =
            cx.subscribe_in(&page_input, window, |this, input, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let typed = input.read(cx).value().trim().parse::<usize>().ok();
                    let page = typed
                        .unwrap_or(this.shown_page + 1)
                        .clamp(1, this.pages.len())
                        - 1;
                    this.go_to(page);
                    this.shown_page = page;
                    input.update(cx, |input, cx| {
                        input.set_value((page + 1).to_string(), window, cx)
                    });
                    cx.notify();
                }
            });
        Self {
            path,
            pages: sizes
                .into_iter()
                .map(|size| Page {
                    size,
                    image: None,
                    failed: false,
                })
                .collect(),
            widest,
            zoom: Zoom::FitWidth,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            page_input,
            shown_page: 0,
            requests,
            in_flight: None,
            stopped: !started,
            found: None,
            marks: Vec::new(),
            _subscription: subscription,
            _results: results,
        }
    }

    fn answered(&mut self, reply: Reply, cx: &mut Context<Self>) {
        match reply {
            Reply::Page(request, result) => self.rendered(request, result, cx),
            Reply::Found(answer) => self.searched(answer, cx),
        }
    }

    /// The renderer is done answering, however that came about: no page will
    /// be drawn, and no search will report.
    fn given_up(&mut self, cx: &mut Context<Self>) {
        self.stopped = true;
        self.in_flight = None;
        if let Some(found) = self.found.as_mut() {
            found.waiting = false;
            found.failed = true;
        }
        cx.notify();
    }

    fn rendered(
        &mut self,
        request: Request,
        result: Result<Arc<RenderImage>, RenderError>,
        cx: &mut Context<Self>,
    ) {
        self.in_flight = None;
        let Some(page) = self.pages.get_mut(request.page as usize) else {
            return;
        };
        match result {
            Ok(image) => {
                if let Some(old) = page.image.replace(image) {
                    cx.drop_image(old, None);
                }
            }
            Err(RenderError::Page) => page.failed = true,
            Err(RenderError::Stopped) => self.stopped = true,
        }
        cx.notify();
    }

    /// Lets go of pages well out of view, and asks for the nearest page in
    /// view that is missing or rendered at a size far from the one it is
    /// shown at.
    fn render_pages(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let viewport = self.scroll.bounds().size.height.as_f32();
        if viewport <= 0. {
            // Not laid out yet: nothing to tell what is in view by.
            cx.on_next_frame(window, |_, _, cx| cx.notify());
            return;
        }
        let scale = self.scale();
        let heights = self.heights();
        let tops = page_tops(&heights, scale);
        let scrolled = -self.scroll.offset().y.as_f32();
        let kept = pages_between(
            &tops,
            &heights,
            scale,
            scrolled - 2. * viewport,
            scrolled + 3. * viewport,
        );
        for (index, page) in self.pages.iter_mut().enumerate() {
            if !kept.contains(&index) {
                if let Some(image) = page.image.take() {
                    cx.drop_image(image, Some(window));
                }
            }
        }
        if self.in_flight.is_some() || self.stopped {
            return;
        }
        let mut wanted = pages_between(
            &tops,
            &heights,
            scale,
            scrolled - viewport / 2.,
            scrolled + 1.5 * viewport,
        );
        let centre = scrolled + viewport / 2.;
        let distance =
            |&index: &usize| ((tops[index] + heights[index] * scale / 2. - centre).abs()) as i64;
        wanted.sort_by_key(distance);
        let pixels_per_point = scale * window.scale_factor();
        for index in wanted {
            let page = &self.pages[index];
            if page.failed {
                continue;
            }
            let (width, height) = pixel_size(page.size, pixels_per_point);
            let stale = page.image.as_ref().is_none_or(|image| {
                let have = image.size(0).width.0 as f32;
                have < width as f32 * 0.9 || have > width as f32 * 2.
            });
            if stale {
                let request = Request {
                    page: index as u32,
                    width,
                    height,
                };
                if self.requests.send(Ask::Render(request)).is_err() {
                    self.stopped = true;
                } else {
                    self.in_flight = Some(index);
                }
                return;
            }
        }
    }

    /// Where each page's top edge is in the scrolled column, in pixels.
    fn page_tops(&self) -> Vec<f32> {
        page_tops(&self.heights(), self.scale())
    }

    /// The pages' heights, in points.
    fn heights(&self) -> Vec<f32> {
        self.pages.iter().map(|page| page.size.height).collect()
    }

    /// Scrolled so that `page` starts at the top of the tab.
    fn go_to(&self, page: usize) {
        let Some(&top) = self.page_tops().get(page) else {
            return;
        };
        let x = self.scroll.offset().x;
        let y = (top - GAP).min(self.scroll.max_offset().y.as_f32());
        self.scroll.set_offset(point(x, px(-y)));
    }

    /// Screen pixels per point the pages are shown at.
    fn scale(&self) -> f32 {
        match self.zoom {
            Zoom::Scale(scale) => scale,
            Zoom::FitWidth => {
                let width = self.scroll.bounds().size.width.as_f32() - 2. * GAP;
                if width <= 0. || self.widest <= 0. {
                    1.
                } else {
                    width / self.widest
                }
            }
        }
    }

    fn zoom_by(&mut self, factor: f32, cx: &mut Context<Self>) {
        self.set_zoom(
            Zoom::Scale((self.scale() * factor).clamp(MIN_ZOOM, MAX_ZOOM)),
            cx,
        );
    }

    /// Zoomed to `zoom`, keeping what is at the centre of the tab there.
    fn set_zoom(&mut self, zoom: Zoom, cx: &mut Context<Self>) {
        let from = self.scale();
        self.zoom = zoom;
        let to = self.scale();
        let offset = self.scroll.offset();
        let viewport = self.scroll.bounds().size;
        let scrolled = keep_centre(
            &self.heights(),
            self.widest,
            (from, to),
            point(-offset.x.as_f32(), -offset.y.as_f32()),
            size(viewport.width.as_f32(), viewport.height.as_f32()),
        );
        self.scroll
            .set_offset(point(px(-scrolled.x), px(-scrolled.y)));
        cx.notify();
    }

    fn button(
        id: &'static str,
        label: &'static str,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .px_1p5()
            .rounded_sm()
            .cursor_pointer()
            .text_color(theme::fg_dim())
            .hover(|s| s.bg(theme::hover_bg()).text_color(theme::fg()))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| action(this, cx)))
            .child(label)
    }

    // ---- Searching ----

    fn open_find(&mut self, _: &Find, window: &mut Window, cx: &mut Context<Self>) {
        self.find_in_tab(window, cx);
    }

    /// Show the find bar, or hand the keyboard back to the one already open.
    fn find_in_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(found) = &self.found {
            let focus = found.input.focus_handle(cx);
            window.focus(&focus, cx);
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find in the document"));
        let subscription =
            cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, _, cx| match event {
                    InputEvent::Change => this.search(cx),
                    InputEvent::PressEnter { shift, .. } => this.step(!shift, cx),
                    _ => {}
                },
            );
        window.focus(&input.focus_handle(cx), cx);
        self.found = Some(Found {
            input,
            hits: Vec::new(),
            more: false,
            current: 0,
            failed: false,
            waiting: false,
            asked: SharedString::default(),
            _input: subscription,
        });
        cx.notify();
    }

    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.found = None;
        self.marks = Vec::new();
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Ask the renderer for what the bar holds, unless a search is in flight:
    /// one job at a time reaches the process, and a queue of queries typed
    /// and forgotten would hold the pages behind it.
    fn search(&mut self, cx: &mut Context<Self>) {
        let Some(found) = self.found.as_mut() else {
            return;
        };
        if found.waiting {
            return;
        }
        let query = ui::text(&found.input, cx).trim().to_string();
        found.asked = query.clone().into();
        found.current = 0;
        found.hits = Vec::new();
        found.more = false;
        found.failed = false;
        let ask = if query.is_empty() {
            // Nothing to look for: nothing to say, and no reason to bother
            // the renderer.
            None
        } else if self.stopped {
            found.failed = true;
            None
        } else {
            found.waiting = true;
            Some(query)
        };
        if let Some(query) = ask {
            if self.requests.send(Ask::Search { query }).is_err() {
                self.stopped = true;
                found.waiting = false;
                found.failed = true;
            }
        }
        self.set_marks(cx);
    }

    /// What a search came back with: the matches, or that there are none.
    fn searched(&mut self, answer: Result<(Vec<Hit>, bool), RenderError>, cx: &mut Context<Self>) {
        let typed = match self.found.as_mut() {
            None => return,
            Some(found) => {
                found.waiting = false;
                match answer {
                    Ok((hits, more)) => {
                        found.hits = hits;
                        found.more = more;
                        found.failed = false;
                    }
                    Err(_) => {
                        found.hits = Vec::new();
                        found.more = false;
                        found.failed = true;
                    }
                }
                found.current = 0;
                ui::text(&found.input, cx).trim() != found.asked.as_str()
            }
        };
        if typed {
            // Typed with one running: ask what the bar says now.
            self.set_marks(cx);
            self.search(cx);
            return;
        }
        self.set_marks(cx);
        self.reveal_current();
    }

    /// On to the next match, or back to the previous one.
    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        if let Some(found) = self.found.as_mut() {
            let count = found.hits.len();
            if count == 0 {
                return;
            }
            found.current = if forward {
                (found.current + 1) % count
            } else {
                (found.current + count - 1) % count
            };
        }
        self.set_marks(cx);
        self.reveal_current();
    }

    /// Scrolled so the match the bar is on sits in the upper third of the tab.
    fn reveal_current(&mut self) {
        let Some(hit) = self
            .found
            .as_ref()
            .and_then(|found| found.hits.get(found.current))
            .copied()
        else {
            return;
        };
        let Some(&top) = self.page_tops().get(hit.page as usize) else {
            return;
        };
        let scale = self.scale();
        let above = self.scroll.bounds().size.height.as_f32() / 3.;
        let y = (top + hit.rect[1] * scale - above).clamp(0., self.scroll.max_offset().y.as_f32());
        let x = self.scroll.offset().x;
        self.scroll.set_offset(point(x, px(-y)));
    }

    /// The boxes to draw over the pages, from what a search found.
    fn set_marks(&mut self, cx: &mut Context<Self>) {
        let found = match &self.found {
            Some(found) => found,
            None => {
                self.marks = Vec::new();
                cx.notify();
                return;
            }
        };
        self.marks = marks_of(&found.hits, found.current, self.pages.len());
        cx.notify();
    }

    fn find_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let found = self.found.as_ref()?;
        let typed = !ui::text(&found.input, cx).is_empty();
        let count = if found.waiting {
            "Searching…".into()
        } else if found.failed {
            "This document cannot be searched.".into()
        } else if !typed {
            String::new()
        } else if found.hits.is_empty() {
            "No matches".into()
        } else if found.more {
            format!("{} of {}+", found.current + 1, found.hits.len())
        } else {
            format!("{} of {}", found.current + 1, found.hits.len())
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
                .child(div().w_48().min_w_24().child(ui::field(&found.input)))
                .child(step("find-previous", "\u{2191}", false))
                .child(step("find-next", "\u{2193}", true))
                .child(
                    div()
                        .min_w_20()
                        .text_color(if found.failed || (typed && found.hits.is_empty()) {
                            theme::error()
                        } else {
                            theme::fg_dim()
                        })
                        .child(count),
                )
                .child(
                    ui::button("find-close")
                        .debug_selector(move || "find-close".into())
                        .text_xs()
                        .child("\u{d7}")
                        .on_click(cx.listener(|this, _, window, cx| this.close_find(window, cx))),
                ),
        )
    }
}

/// What the tab asks its renderer for, one at a time.
enum Ask {
    Render(Request),
    Search { query: String },
}

/// What a renderer answered.
enum Reply {
    Page(Request, Result<Arc<RenderImage>, RenderError>),
    Found(Result<(Vec<Hit>, bool), RenderError>),
}

/// Runs `renderer` on a thread of its own, since its calls block: jobs in,
/// rendered pages and search answers out. The flag is whether the thread
/// started.
fn drive(
    mut renderer: Renderer,
) -> (
    mpsc::Sender<Ask>,
    futures::channel::mpsc::UnboundedReceiver<Reply>,
    bool,
) {
    let (requests, incoming) = mpsc::channel::<Ask>();
    let (results, outgoing) = futures::channel::mpsc::unbounded();
    let started = std::thread::Builder::new()
        .name("harmonium-pdf".into())
        .spawn(move || {
            // Ends, and the renderer with it, once the tab lets go of
            // `requests`.
            for ask in incoming {
                let reply = match ask {
                    Ask::Render(request) => Reply::Page(
                        request,
                        renderer.render(request).map(|bgra| {
                            let buffer =
                                image::RgbaImage::from_raw(request.width, request.height, bgra)
                                    .expect("four bytes a pixel");
                            Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]))
                        }),
                    ),
                    Ask::Search { query } => Reply::Found(renderer.search(&query)),
                };
                if results.unbounded_send(reply).is_err() {
                    break;
                }
            }
        })
        .is_ok();
    (requests, outgoing, started)
}

impl Focusable for PdfView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Searchable for PdfView {
    fn find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find_in_tab(window, cx);
    }
}

impl Render for PdfView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_pages(window, cx);
        let in_view = page_in_view(
            &self.page_tops(),
            -self.scroll.offset().y.as_f32(),
            self.scroll.max_offset().y.as_f32(),
            self.scroll.bounds().size.height.as_f32(),
        );
        // Being typed in: focused, and changed from what it showed.
        let input = self.page_input.read(cx);
        let typing = input.focus_handle(cx).is_focused(window)
            && input.value().trim() != (self.shown_page + 1).to_string();
        if in_view != self.shown_page && !typing {
            self.shown_page = in_view;
            self.page_input.update(cx, |input, cx| {
                input.set_value((in_view + 1).to_string(), window, cx)
            });
        }
        let count = format!("/ {}", self.pages.len());
        // Fitting is not measured until painted: no figure for it.
        let percent = match self.zoom {
            Zoom::FitWidth => String::new(),
            Zoom::Scale(scale) => format!("{:.0}%", scale * 100.),
        };
        let header = div()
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
            .child(
                Input::new(&self.page_input)
                    .w(px(44.))
                    .px_1p5()
                    .py_0p5()
                    .h_auto(),
            )
            .child(div().text_color(theme::fg_dim()).mr_2().child(count))
            .child(div().text_color(theme::fg_dim()).child(percent))
            .child(Self::button("zoom-out", "−", cx, |this, cx| {
                this.zoom_by(1. / STEP, cx)
            }))
            .child(Self::button("zoom-in", "+", cx, |this, cx| {
                this.zoom_by(STEP, cx)
            }))
            .child(Self::button("zoom-fit", "Fit", cx, |this, cx| {
                this.set_zoom(Zoom::FitWidth, cx)
            }))
            .child(Self::button("zoom-actual", "1:1", cx, |this, cx| {
                this.set_zoom(Zoom::Scale(1.), cx)
            }))
            .child(
                ui::button("pdf-find")
                    .debug_selector(move || "pdf-find".into())
                    .text_xs()
                    .child("Find")
                    .on_click(cx.listener(|this, _, window, cx| this.open_find(&Find, window, cx))),
            );

        let fit = self.zoom == Zoom::FitWidth;
        let scale = self.scale();
        let stopped = self.stopped;
        let pages = self.pages.iter().enumerate().map(|(index, page)| {
            let notice = |text: &'static str| {
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_sm()
                    .text_color(theme::error())
                    .child(ui::selectable("notice", text))
            };
            // What a search found here, at the size the page is shown. The
            // page is as wide as `size.width * scale` in either zoom mode: in
            // `fit` the column and its padding work out at the same figure
            // `scale` was made from.
            let none: Vec<Mark> = Vec::new();
            let marks = self.marks.get(index).unwrap_or(&none).iter().map(|mark| {
                let [x0, y0, x1, y1] = mark.rect;
                div()
                    .absolute()
                    .left(px(x0 * scale))
                    .top(px(y0 * scale))
                    .w(px((x1 - x0) * scale))
                    .h(px((y1 - y0) * scale))
                    .bg(if mark.current {
                        theme::accent().alpha(0.45)
                    } else {
                        theme::warn().alpha(0.3)
                    })
            });
            // The image would take its pixel size as its own: a box around
            // it sets the size instead.
            let frame = div()
                .flex_none()
                .relative()
                .bg(gpui::white())
                .map(|frame| match &page.image {
                    Some(image) => frame.child(img(image.clone()).size_full()),
                    None if page.failed => frame.child(notice("This page could not be rendered.")),
                    None if stopped => frame.child(notice("Rendering stopped.")),
                    None => frame,
                })
                .children(marks);
            if fit {
                // Laid out by proportion, so it follows the tab's width
                // without waiting for a measurement.
                frame
                    .w(relative(page.size.width / self.widest))
                    .aspect_ratio(page.size.width / page.size.height)
            } else {
                frame
                    .w(px(page.size.width * scale))
                    .h(px(page.size.height * scale))
            }
        });
        let column = div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(GAP))
            .p(px(GAP))
            .min_w_full()
            .when(!fit, |column| column.w(px(self.widest * scale + 2. * GAP)))
            .children(pages);

        paging::pages(
            div().track_focus(&self.focus),
            self.scroll.clone(),
            cx.entity_id(),
        )
        .key_context(CONTEXT)
        .on_action(cx.listener(Self::open_find))
        .size_full()
        .flex()
        .flex_col()
        .bg(theme::surface())
        .child(header)
        .children(self.find_bar(cx))
        .child(
            // The bars sit in a still box over the scroller: inside it,
            // they would be laid out in content space and slide away
            // with the pages.
            div()
                .flex_1()
                .min_h_0()
                .relative()
                .child(
                    div()
                        .id("pdf-pages")
                        .size_full()
                        .overflow_scroll()
                        .track_scroll(&self.scroll)
                        // For the page number and the pages to follow.
                        .on_scroll(cx.listener(|_, _, _, cx| cx.notify()))
                        .child(column),
                )
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .child(
                            Scrollbar::new(&self.scroll)
                                .id("pdf-scrollbar")
                                // Sideways too, once zoomed past the tab's width.
                                .axis(ScrollbarAxis::Both)
                                // Each drawn only while the pages overflow that way.
                                .mode(ScrollbarMode::Always),
                        ),
                ),
        )
    }
}

/// The size in pixels to render a page of `size` points at, for
/// `pixels_per_point`: shrunk, keeping its shape, to what a request may ask.
fn pixel_size(size: Size<f32>, pixels_per_point: f32) -> (u32, u32) {
    let (width, height) = (
        size.width * pixels_per_point,
        size.height * pixels_per_point,
    );
    let side = protocol::MAX_SIDE as f32;
    let shrink = 1_f32
        .min(side / width)
        .min(side / height)
        .min((protocol::MAX_PAGE_PIXELS as f32 / (width * height)).sqrt());
    let fit = |value: f32| ((value * shrink).floor() as u32).clamp(1, protocol::MAX_SIDE);
    (fit(width), fit(height))
}

/// The pages any of which is between `from` and `to` in the column.
fn pages_between(tops: &[f32], heights: &[f32], scale: f32, from: f32, to: f32) -> Vec<usize> {
    (0..tops.len())
        .filter(|&index| tops[index] <= to && tops[index] + heights[index] * scale >= from)
        .collect()
}

/// Where each page of `heights`, in points, starts in the column at `scale`.
fn page_tops(heights: &[f32], scale: f32) -> Vec<f32> {
    let mut top = GAP;
    heights
        .iter()
        .map(|height| {
            let this = top;
            top += height * scale + GAP;
            this
        })
        .collect()
}

/// How far to scroll, at scale `to`, for the document point at the centre
/// of `viewport` when scrolled by `scrolled` at scale `from` to stay there.
/// Pages scale; the gaps between them and the column's padding do not.
fn keep_centre(
    heights: &[f32],
    widest: f32,
    (from, to): (f32, f32),
    scrolled: Point<f32>,
    viewport: Size<f32>,
) -> Point<f32> {
    let centre = point(
        scrolled.x + viewport.width / 2.,
        scrolled.y + viewport.height / 2.,
    );

    let (tops_from, tops_to) = (page_tops(heights, from), page_tops(heights, to));
    let y = match tops_from.iter().rposition(|&top| top <= centre.y) {
        // In the padding above the first page.
        None => centre.y,
        Some(page) => {
            let into = centre.y - tops_from[page];
            let height = heights[page] * from;
            tops_to[page]
                + if into <= height {
                    into / from * to
                } else {
                    // In the gap below it.
                    heights[page] * to + (into - height)
                }
        }
    };
    // Pages are centred in the column, which is at least as wide as the tab.
    let column = |scale: f32| (widest * scale + 2. * GAP).max(viewport.width);
    let x = column(to) / 2. + (centre.x - column(from) / 2.) / from * to;

    let bottom = tops_to
        .last()
        .zip(heights.last())
        .map_or(0., |(top, h)| top + h * to + GAP);
    point(
        (x - viewport.width / 2.).clamp(0., (column(to) - viewport.width).max(0.)),
        (y - viewport.height / 2.).clamp(0., (bottom - viewport.height).max(0.)),
    )
}

/// The boxes to draw for a search's matches: one list per page, in the order
/// they are to be drawn, with the match the bar is on last so it lies over the
/// rest. Past [`MOST_DRAWN`] matches only that one is drawn: a document that
/// repeats a letterform on every line would otherwise put a thousand boxes in
/// the layout of every page that comes into view.
fn marks_of(hits: &[Hit], current: usize, pages: usize) -> Vec<Vec<Mark>> {
    let mut marks = vec![Vec::new(); pages];
    let every = hits.len() <= MOST_DRAWN;
    for (index, hit) in hits.iter().enumerate() {
        let this = index == current;
        if !this && !every {
            continue;
        }
        if let Some(page) = marks.get_mut(hit.page as usize) {
            page.push(Mark {
                rect: hit.rect,
                current: this,
            });
        }
    }
    for page in &mut marks {
        page.sort_by_key(|mark| mark.current);
    }
    marks
}

/// The page in view, by index: the last whose top is above the upper third
/// of the tab, or the last page once scrolled to the end, however short.
fn page_in_view(tops: &[f32], scrolled: f32, max_scroll: f32, viewport_height: f32) -> usize {
    if max_scroll > 0. && scrolled >= max_scroll - 1. {
        return tops.len().saturating_sub(1);
    }
    let probe = scrolled + viewport_height / 3.;
    tops.iter().rposition(|&top| top <= probe).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A match on page `page`, at `y` down the page.
    fn hit(page: u32, y: f32) -> Hit {
        Hit {
            page,
            rect: [10., y, 50., y + 12.],
        }
    }

    #[test]
    fn matches_are_drawn_on_their_own_pages() {
        let hits = [hit(0, 20.), hit(2, 40.), hit(2, 100.)];
        let marks = marks_of(&hits, 1, 3);
        assert_eq!((marks[0].len(), marks[1].len(), marks[2].len()), (1, 0, 2));
        // The match the bar is on is drawn last, over the rest of its page.
        assert_eq!(
            marks[2].iter().map(|mark| mark.current).collect::<Vec<_>>(),
            [false, true]
        );
        assert_eq!(marks[2][1].rect, hits[1].rect);
        // A page the search never spoke of is drawn with nothing on it, and a
        // match on a page that is gone is left out rather than indexed past.
        let none = marks_of(&[hit(9, 0.)], 0, 2);
        assert!(none.iter().all(Vec::is_empty), "{none:?}");
    }

    #[test]
    fn a_long_search_draws_only_its_current_match() {
        let hits: Vec<Hit> = (0..=MOST_DRAWN as u32).map(|n| hit(0, n as f32)).collect();
        let marks = marks_of(&hits, 3, 1);
        assert_eq!(marks[0].len(), 1, "one box, not {}", hits.len());
        assert_eq!(marks[0][0].rect, hits[3].rect);
        // Within the limit, every one of them is drawn.
        assert_eq!(marks_of(&hits[..MOST_DRAWN], 0, 1)[0].len(), MOST_DRAWN);
    }

    #[test]
    fn a_pdf_is_told_by_its_header() {
        assert!(is_pdf(b"%PDF-1.4\n"));
        assert!(!is_pdf(b"junk\n%PDF-1.4\n"));
        assert!(!is_pdf(b"%PDX-1.4"));
    }

    #[test]
    fn pages_are_rendered_at_the_size_shown_within_limits() {
        let letter = size(612., 792.);
        assert_eq!(pixel_size(letter, 2.), (1224, 1584));
        // Zoomed far in: held to the pixel budget, keeping the page's shape.
        let (width, height) = pixel_size(letter, 16.);
        assert!(width * height <= protocol::MAX_PAGE_PIXELS);
        assert!((width as f32 / height as f32 - 612. / 792.).abs() < 0.01);
        // A long, thin page: held to the largest texture.
        let (width, height) = pixel_size(size(14400., 100.), 2.);
        assert!(width <= protocol::MAX_SIDE && height >= 1);
        // Never nothing.
        assert_eq!(pixel_size(size(2., 2.), 0.1), (1, 1));
    }

    #[test]
    fn pages_between_are_those_overlapping_the_range() {
        let heights = [1000., 1000., 1000.];
        let tops = page_tops(&heights, 1.);
        assert_eq!(pages_between(&tops, &heights, 1., 0., 600.), [0]);
        assert_eq!(pages_between(&tops, &heights, 1., 900., 1100.), [0, 1]);
        assert_eq!(pages_between(&tops, &heights, 1., -5000., 5000.), [0, 1, 2]);
        assert!(pages_between(&tops, &heights, 1., 9000., 9500.).is_empty());
    }

    #[test]
    fn the_page_in_view_is_the_one_over_the_upper_third() {
        let tops = [12., 1012., 2012.];
        assert_eq!(page_in_view(&tops, 0., 2000., 600.), 0);
        // Page 2 has come up to a third of the way down.
        assert_eq!(page_in_view(&tops, 820., 2000., 600.), 1);
        assert_eq!(page_in_view(&tops, 750., 2000., 600.), 0);
        // At the end the last page counts, though it never reaches the third.
        assert_eq!(page_in_view(&tops, 2000., 2000., 600.), 2);
        // Nothing to scroll: the first.
        assert_eq!(page_in_view(&tops[..1], 0., 0., 600.), 0);
    }

    #[test]
    fn zooming_keeps_the_centre_where_it_is() {
        let heights = [1000., 1000., 1000.];
        let viewport = size(800., 600.);
        // Centred 300pt into page 2, at scale 1: its top is at 12 + 1000 + 12.
        let scrolled = point(0., 1024. + 300. - 300.);
        let zoomed = keep_centre(&heights, 600., (1., 2.), scrolled, viewport);
        // At 2, page 2 starts at 12 + 2000 + 12; 300pt into it is 600px.
        assert_eq!(zoomed.y, 2024. + 600. - 300.);
        // The column, 1224 wide, is centred where the tab's 800 was.
        assert_eq!(zoomed.x, (1224. - 800.) / 2.);
        // And back again.
        assert_eq!(
            keep_centre(&heights, 600., (2., 1.), zoomed, viewport),
            scrolled
        );
    }

    #[test]
    fn zooming_keeps_within_the_document() {
        let heights = [1000.];
        let viewport = size(800., 600.);
        // At the end of the page, zoomed out until it all fits: back to the top.
        let out = keep_centre(&heights, 600., (1., 0.1), point(0., 424.), viewport);
        assert_eq!(out, point(0., 0.));
        // At the very top, zoomed in: the top stays in view, not scrolled above it.
        let top = keep_centre(&heights, 600., (1., 2.), point(0., 0.), viewport);
        assert!(top.y >= 0. && top.y <= 300. + 300.);
    }
}
