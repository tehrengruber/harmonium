//! The text of a PDF's pages, read out for a search, and kept in this
//! process.
//!
//! A PDF holds no text to grep. Where a word is has to be worked out from the
//! glyphs a page draws, what their fonts map them to, and the transforms that
//! place them. That is hayro's job, and hayro parses documents, so none of it
//! runs in the app (see the module docs of `src/file_view`). What leaves here
//! is a box per match ([`protocol::Hit`]) — no string from the document ever
//! crosses to the app.
//!
//! A page's text is read the first time a search needs it and kept, so the
//! second keystroke is a scan over text already in hand. Pages past what the
//! cap holds are left unread, so a search for "e" costs one page, not two
//! hundred.
//!
//! What is read is what is drawn: the same settings the renderer uses, so a
//! document is as searchable as it is legible. Type3 glyphs — characters
//! drawn by other instructions, whose box hayro keeps to itself — are left
//! out, and so is any text whose font gives no Unicode for it.

use std::ops::Range;

use hayro::hayro_interpret::font::{Glyph, GlyphRun, PositionedGlyph};
use hayro::hayro_interpret::hayro_cmap::BfString;
use hayro::hayro_interpret::util::TransformExt as _;
use hayro::hayro_interpret::{
    interpret_page, BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image,
    ImageDrawProps, InterpreterCache, InterpreterSettings, SoftMask,
};
use hayro::hayro_syntax::page::Page;
use hayro::kurbo::{Affine, BezPath, Rect, Shape as _};

use crate::protocol::{Hit, MAX_MATCHES};

/// One line of a page's text: what it says, and where each of its glyphs was
/// drawn.
///
/// Lines are what a search works on: a match's box is the union of the glyphs
/// under it, which is a tight box while a match stays on one line and a
/// meaningless one across a line break.
#[derive(Default)]
pub struct Line {
    text: String,
    /// Per glyph: its bytes in `text`, and its box in points from the page's
    /// top left. `None` for a glyph with nothing to its name — a space, say,
    /// whose outline is empty — which a union ignores.
    boxes: Vec<(Range<usize>, Option<[f32; 4]>)>,
}

impl Line {
    fn push(&mut self, text: &str, rect: Option<[f32; 4]>) {
        let at = self.text.len();
        self.text.push_str(text);
        if at < self.text.len() {
            self.boxes.push((at..self.text.len(), rect));
        }
    }

    /// The box around the glyphs `range` covers; `None` if none of them has
    /// a box, as a run of spaces has none.
    fn box_of(&self, range: &Range<usize>) -> Option<[f32; 4]> {
        let mut whole: Option<[f32; 4]> = None;
        for (glyph, rect) in &self.boxes {
            if glyph.start >= range.end || range.start >= glyph.end {
                continue;
            }
            let Some(rect) = rect else { continue };
            whole = Some(match whole {
                None => *rect,
                Some([x0, y0, x1, y1]) => [
                    x0.min(rect[0]),
                    y0.min(rect[1]),
                    x1.max(rect[2]),
                    y1.max(rect[3]),
                ],
            });
        }
        whole
    }
}

/// Where the bytes of `query` are in `text`, ignoring case.
///
/// Both sides lower-cased a character at a time, keeping for each byte of the
/// lower-cased text which character of `text` it came from: `İ` lower-cases
/// to two code points, so the two strings do not line up by offset. (The app
/// does the same in `src/text.rs`, which this process cannot link: it is std
/// and hayro only.) A match with no width, which is what an empty query asks
/// for at every byte, has no range to give back and is left out.
fn occurrences(text: &str, query: &str) -> Vec<Range<usize>> {
    let mut lower = String::with_capacity(text.len());
    let mut from: Vec<(usize, usize)> = Vec::with_capacity(text.len());
    for (at, c) in text.char_indices() {
        lower.extend(c.to_lowercase());
        from.resize(lower.len(), (at, at + c.len_utf8()));
    }
    let query = query.to_lowercase();
    lower
        .match_indices(&query)
        .filter(|(_, hit)| !hit.is_empty())
        .map(|(at, hit)| from[at].0..from[at + hit.len() - 1].1)
        .collect()
}

/// Reads `page`'s text, with the settings it is rendered with.
pub fn extract<'a>(
    page: &Page<'a>,
    cache: &InterpreterCache<'a>,
    settings: &InterpreterSettings,
) -> Vec<Line> {
    // The renderer's transform at 1:1: the page's points, y down, its rotation
    // applied — the space the app lays the pixels out in, so a box here is a
    // box there.
    let (width, height) = page.render_dimensions();
    let mut context = Context::new(
        page.initial_transform(true).to_kurbo(),
        Rect::new(0., 0., f64::from(width), f64::from(height)),
        cache,
        page.xref(),
        settings.clone(),
    );
    let mut lines = Lines::default();
    interpret_page(page, &mut context, &mut lines);
    lines.finish()
}

/// Search `pages` for `query` — the bytes of one, which need not be any —
/// reading each page's text once and keeping it in `lines`, `None` for a page
/// not read yet.
///
/// The matches come back in reading order, and `more` says there were more
/// than [`MAX_MATCHES`] of them; the pages after that are left unread.
pub fn search(
    pages: &[Page<'_>],
    lines: &mut [Option<Vec<Line>>],
    query: &[u8],
) -> (Vec<Hit>, bool) {
    let Ok(query) = std::str::from_utf8(query) else {
        return (Vec::new(), false);
    };
    if query.is_empty() {
        // Nothing was asked for, so there is nothing to read out: every page of
        // the document would be parsed to report no matches.
        return (Vec::new(), false);
    }
    // Fonts are read once for the whole pass and dropped with it: what is kept
    // between searches is the text, not what reading it needed.
    let cache = InterpreterCache::new();
    let settings = InterpreterSettings::default();
    let mut hits = Vec::new();
    let mut more = false;
    'pages: for (index, (page, slot)) in pages.iter().zip(lines).enumerate() {
        for line in slot.insert(extract(page, &cache, &settings)) {
            for range in occurrences(&line.text, query) {
                let Some(rect) = line.box_of(&range) else {
                    continue;
                };
                if hits.len() == MAX_MATCHES {
                    more = true;
                    break 'pages;
                }
                hits.push(Hit {
                    page: index as u32,
                    rect,
                });
            }
        }
    }
    (hits, more)
}

/// A device that keeps only where a page's text was drawn.
#[derive(Default)]
struct Lines {
    lines: Vec<Line>,
    /// The last glyph's box, to tell a line that goes on from one that starts.
    last: Option<[f32; 4]>,
}

impl Lines {
    fn finish(self) -> Vec<Line> {
        self.lines
    }

    /// The line a glyph drawn at `rect` belongs to: the last one when its
    /// bottom sits level with the last glyph's, a new one otherwise. Two lines
    /// of a paragraph sit a font's leading apart, which is more than the few
    /// points a subscript or a differing glyph height moves a bottom edge.
    fn line_for(&mut self, rect: &[f32; 4]) -> &mut Line {
        let new = match self.last {
            None => true,
            Some(last) => {
                let height = (rect[3] - rect[1]).max(last[3] - last[1]);
                (last[3] - rect[3]).abs() > (height * 0.5).max(1.5)
            }
        };
        if new {
            self.lines.push(Line::default());
        }
        self.last = Some(*rect);
        self.lines.last_mut().expect("a line was just made")
    }

    /// One glyph, placed by `to_page` into the page's points.
    fn glyph(&mut self, glyph: &PositionedGlyph<'_>, to_page: Affine) {
        // Type3 glyphs are drawn by other instructions, and hayro keeps their
        // boxes private; there is nothing to point a match at.
        let Glyph::Outline(outline) = &**glyph else {
            return;
        };
        let placed = |rect: Rect| {
            let box_ = to_page.transform_rect_bbox(rect);
            [
                box_.x0 as f32,
                box_.y0 as f32,
                box_.x1 as f32,
                box_.y1 as f32,
            ]
        };
        let outline_box = outline.outline().bounding_box();
        let box_ = placed(outline_box);
        let drawn = outline_box.size().width > 0. && outline_box.size().height > 0.;
        let text = match outline.as_unicode() {
            Some(BfString::Char(c)) => c.to_string(),
            // A ligature maps to more than one character, and its one box
            // covers them all.
            Some(BfString::String(s)) => s,
            None => return,
        };
        self.line_for(&box_).push(&text, drawn.then_some(box_));
    }
}

impl<'a> Device<'a> for Lines {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}

    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        for glyph in run.glyphs() {
            self.glyph(glyph, props.transform * glyph.transform());
        }
    }
}
