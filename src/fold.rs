//! Collapsible blocks in rendered Markdown: an HTML `<details>` block, and an
//! Obsidian/Quartz callout (`> [!note]- Title`), each of which folds down to a
//! bar naming what is behind it.
//!
//! The library has no notion of a fold, so this module supplies one out of
//! three parts:
//!
//! - [`regions`] reads the text line by line and finds the foldable blocks,
//!   each with the byte range it covers. Nothing is parsed: it is the same kind
//!   of look [`crate::thread::has_labelled_fence`] takes, and the reasons a
//!   block is left alone are line reasons, said by the two detectors.
//! - [`FoldBar`] replaces the block a fold opens with — a `<details>` tag and
//!   its `<summary>`, or a `[!note]- Title` marker line — with a bar: a chevron
//!   and the fold's title, which is what the block is called.
//! - [`FoldBody`] hides the blocks behind a closed fold.
//!
//! Hiding a block means the fold draws nothing for it: the plugin turns each
//! folded-away block into a custom block whose element is empty. The document
//! keeps its shape because nothing is rewritten — every block still holds its
//! place, its source range and its text, so a search finds what is folded away,
//! `TextViewState::reveal_range` scrolls to it, and copying a selection gives
//! the Markdown as it is written, tags and `>` prefixes and all.
//!
//! Both leave the document alone, and they cost differently. A closed callout
//! is its whole quote replaced by one bar, so it folds flat and leaves no room
//! behind it. An HTML block is a run of top-level blocks, and the library leaves
//! a paragraph gap under every one of them and will not measure a row shorter
//! than that gap, so a closed `<details>` shows one gap per block it hides below
//! its bar. Taking those blocks out of the document — handing the view a
//! rewritten text — would fold flat and take away the copy: a selection copies
//! what the view was handed, and a select-all copies it verbatim, so a rewrite
//! would copy a fold's body as the whitespace it had been rewritten to. The gap
//! is the cheaper loss, and the callout syntax is the one that does not pay it.
//!
//! Only the file viewer folds, where the text is a file the user reads and the
//! library is told `raw_html(false)`. Threads are not given these plugins: what
//! they show streams in block by block, and a fold of a message nobody asked to
//! collapse is a surprise.
//!
//! Whether a fold shows its body is asked while parsing, so opening one parses
//! the text again: [`Folds::apply`] hands the view a
//! [`MarkdownExtensions::parser_revision`] that moves with the user's choices,
//! which is how the library knows to parse again.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    div, App, ElementId, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window,
};
use gpui_component::text::{
    markdown_ast as mdast, MarkdownExtensions, MarkdownNode, MarkdownParseContext, MarkdownPlugin,
};

use crate::{theme, ui};

/// Which syntax a fold came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// An HTML `<details>` block.
    Details,
    /// An Obsidian callout, `> [!type]- Title`.
    Callout,
}

/// One foldable block of a Markdown text.
#[derive(Clone, Debug, PartialEq)]
struct Region {
    /// What the bar says.
    title: SharedString,
    /// What the fold's state is remembered under: the kind and the bar's line,
    /// so an edit anywhere else in the file leaves a fold as the user left it.
    /// Folds that open with the same words are told apart by their order.
    key: SharedString,
    kind: Kind,
    /// Whether the bar offers a control at all: a callout whose marker carries
    /// no sign is not foldable, and shows its body.
    foldable: bool,
    /// Whether the body shows until the user says otherwise.
    open_by_default: bool,
    /// Where the fold's first line begins.
    line: usize,
    /// Where the block the bar stands for begins: the `<details>` tag, or the
    /// `[!type]` marker after a quote's `>`.
    bar: usize,
    /// Past the fold's last line.
    end: usize,
    /// Where the block of a closing `</details>` begins, folded away whether
    /// the fold is open or not. A callout has none.
    close: Option<usize>,
}

impl Region {
    /// Whether the block at `node` is the whole fold rather than only the line
    /// that opens it. What such a bar hides has nowhere else to be said, so the
    /// bar says it: a search reaches behind the fold, and the fold's own row is
    /// all the room it takes.
    fn covers(&self, node: &mdast::Node, cx: &MarkdownParseContext<'_>) -> bool {
        node.position()
            .is_some_and(|at| at.start.offset + cx.offset() != self.bar)
    }
}

/// The folds of one Markdown text, in the order they start. A fold inside
/// another is in the list too, after the one containing it.
#[derive(Clone, Default)]
struct Regions(Arc<Vec<Region>>);

impl Regions {
    /// What the block spanning `node` is to these folds, given which of them
    /// show their bodies: a bar to draw, a block to hide, or `None` to leave
    /// the library alone with it.
    fn fold_with(
        &self,
        node: &Range<usize>,
        open: impl Fn(&Region) -> bool,
    ) -> Option<(&Region, Fold)> {
        // The folds this block is inside, outermost first. A block that runs
        // past a fold's end is not part of it: a lazy Markdown continuation
        // carries the line that would have closed the fold with it, and is
        // better shown as written than folded away.
        let around: Vec<&Region> = self
            .0
            .iter()
            .filter(|region| region.bar <= node.start && node.end <= region.end)
            .collect();
        // A closed callout is its whole quote: the block that begins on the
        // marker's line and ends where the fold does becomes the bar, and what
        // is inside it is never made into blocks at all. A callout is the one
        // fold whose body sits in a block of its own, so it is the one that can
        // fold flat, leaving no gap behind it.
        if let Some(closed) = self.0.iter().find(|region| {
            region.kind == Kind::Callout
                && node.start == region.line
                && node.end == region.end
                && region.foldable
                && !open(region)
                // and nothing around it is folded away either
                && around.iter().all(|outer| open(outer))
        }) {
            return Some((closed, Fold::Bar));
        }
        let innermost = *around.last()?;
        let bar = node.start == innermost.bar;
        // A fold hides the blocks of its body, and of the folds inside those.
        // Its own bar it leaves to be drawn, so a bar is hidden only by a fold
        // around it.
        let about = if bar {
            &around[..around.len() - 1]
        } else {
            &around[..]
        };
        if let Some(closed) = about.iter().find(|region| region.foldable && !open(region)) {
            return Some((closed, Fold::Hide));
        }
        if bar {
            return Some((innermost, Fold::Bar));
        }
        // A closing `</details>` is never shown: the bar says it.
        (innermost.close == Some(node.start)).then_some((innermost, Fold::Hide))
    }

    /// The source of `node` as the file writes it, and its fold, if it is a
    /// `want`.
    ///
    /// `node` may be a block of an appended fragment, which is placed in the
    /// whole text by `cx`; the regions are ranges of that text.
    fn locate(
        &self,
        node: &mdast::Node,
        cx: &MarkdownParseContext<'_>,
        want: Fold,
        folds: &Folds,
    ) -> Option<(String, &Region)> {
        let position = node.position()?;
        let offset = cx.offset();
        let node = offset + position.start.offset..offset + position.end.offset;
        let (region, fold) = self.fold_with(&node, |region| folds.open(region))?;
        if fold != want {
            return None;
        }
        Some((self.written(node, cx)?, region))
    }

    /// The text of `node` from the start of the line it begins on, so that a
    /// block inside a callout carries its `> ` prefix: the library gives such
    /// a block a range that starts after the prefix and ends before the next
    /// line's, which is neither the Markdown it draws nor the file's text.
    fn written(&self, node: Range<usize>, cx: &MarkdownParseContext<'_>) -> Option<String> {
        let source = cx.source();
        let start = node.start - cx.offset();
        let end = node.end - cx.offset();
        let line = source[..start].rfind('\n').map_or(0, |nl| nl + 1);
        Some(source.get(line..end)?.to_string())
    }
}

/// What a fold does with one of the document's blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fold {
    /// Draw the bar instead of the block.
    Bar,
    /// Draw nothing for it.
    Hide,
}

/// The folds the user has opened or closed, and those of the text a view
/// shows. Clone it: a view and its plugins share one state.
#[derive(Clone, Default)]
pub struct Folds(Arc<Inner>);

#[derive(Default)]
struct Inner {
    /// The text `regions` were found in.
    text: Mutex<SharedString>,
    regions: Mutex<Regions>,
    /// The user's choice for a fold, of those that differ from its default.
    chosen: Mutex<HashMap<SharedString, bool>>,
    revision: AtomicU64,
}

impl Folds {
    /// Remember that what is shown is `text`, finding the folds in it. Call
    /// this before handing the same text to the view, whose parse asks for
    /// them.
    pub fn set_text(&self, text: &str) {
        let mut held = self.0.text.lock().expect("the folds lock");
        if held.as_str() == text {
            return;
        }
        *held = SharedString::from(text);
        let found = regions(text);
        let mut held = self.0.regions.lock().expect("the folds lock");
        // The library parses an appended text only from its last block on,
        // so the blocks before keep whatever the folds said of them. Typing
        // the `</details>` that closes a fold makes one out of blocks parsed
        // as plain text, and only a whole parse draws its bar: the revision
        // asks for one whenever the folds are not the ones parsed with.
        if held.0.as_slice() != found.as_slice() {
            self.0.revision.fetch_add(1, Ordering::Relaxed);
        }
        *held = Regions(Arc::new(found));
    }

    /// The folds of the text last given to [`Folds::set_text`].
    fn regions(&self) -> Regions {
        self.0.regions.lock().expect("the folds lock").clone()
    }

    /// Whether `region` shows its body, as the user left it.
    fn open(&self, region: &Region) -> bool {
        let chosen = self.0.chosen.lock().expect("the folds lock");
        chosen
            .get(&region.key)
            .copied()
            .unwrap_or(region.open_by_default)
    }

    /// Open `region` if it is closed, close it if it is open, and let go of a
    /// choice that puts it back to its default.
    fn toggle(&self, region: &Region) {
        let open = !self.open(region);
        {
            let mut chosen = self.0.chosen.lock().expect("the folds lock");
            if open == region.open_by_default {
                chosen.remove(&region.key);
            } else {
                chosen.insert(region.key.clone(), open);
            }
        }
        // The state is read while parsing, so what is drawn has to be parsed
        // again: the library does that when the parser it is handed changes.
        self.0.revision.fetch_add(1, Ordering::Relaxed);
    }

    fn revision(&self) -> u64 {
        self.0.revision.load(Ordering::Relaxed)
    }

    /// The fold plugins, on `extensions`.
    pub fn apply(&self, extensions: MarkdownExtensions) -> MarkdownExtensions {
        extensions
            .parser_revision(self.revision())
            .plugin(FoldBar {
                folds: self.clone(),
            })
            .plugin(FoldBody {
                folds: self.clone(),
            })
    }
}

/// The bar of a fold: what its block is called, and the control that shows or
/// hides it.
struct FoldBar {
    folds: Folds,
}

/// What a fold hides: the blocks behind a closed fold, and a closing tag.
struct FoldBody {
    folds: Folds,
}

/// What [`FoldBar`] carries to its rendering: the fold, and whether its body
/// showed when the text was parsed.
struct Bar {
    region: Region,
    open: bool,
}

impl MarkdownPlugin for FoldBar {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "fold-bar"
    }

    fn parse(&self, node: &mdast::Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let folds = self.folds.clone();
        let regions = folds.regions();
        let (written, region) = regions.locate(node, cx, Fold::Bar, &folds)?;
        let open = folds.open(region);
        // A bar that stands for a whole closed callout is the only trace of what
        // it holds, so it holds that text: a search reaches behind the fold, and
        // copying the bar gives the callout as the file writes it. The bar of an
        // HTML block says its title, and the blocks behind it say themselves.
        let covers = region.covers(node, cx);
        Some(
            MarkdownNode::new(
                "fold-bar",
                Bar {
                    region: region.clone(),
                    open,
                },
            )
            .text(match covers {
                true => SharedString::from(written.clone()),
                false => region.title.clone(),
            })
            .markdown(written),
        )
    }

    fn render(&self, node: &MarkdownNode, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let Some(bar) = node.data::<Bar>() else {
            return div().into_any_element();
        };
        let title = bar.region.title.clone();
        let id = format!("fold:{}", bar.region.bar);
        let selector = format!("fold:{}", title);
        let folds = self.folds.clone();
        let region = bar.region.clone();
        let (open, clickable) = (bar.open, bar.region.foldable);
        div()
            .id(ElementId::Name(id.into()))
            .debug_selector(move || selector.clone())
            .flex()
            .items_center()
            .gap_1()
            .text_color(theme::fg())
            .font_weight(FontWeight::BOLD)
            .when(clickable, |fold| {
                fold.cursor_pointer()
                    .on_click(move |_, window: &mut Window, _cx| {
                        folds.toggle(&region);
                        window.refresh();
                    })
            })
            .when(clickable, |fold| {
                fold.child(ui::fold_chevron(open).text_color(theme::fg_dim()))
            })
            .child(div().child(title))
            .into_any_element()
    }
}

impl MarkdownPlugin for FoldBody {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "fold-body"
    }

    fn parse(&self, node: &mdast::Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let folds = self.folds.clone();
        let regions = folds.regions();
        let (written, _) = regions.locate(node, cx, Fold::Hide, &folds)?;
        Some(
            MarkdownNode::new("fold-body", ())
                .text(written.clone())
                .markdown(written),
        )
    }

    fn render(
        &self,
        _node: &MarkdownNode,
        _window: &mut Window,
        _cx: &mut App,
    ) -> impl IntoElement {
        div().size_0().into_any_element()
    }
}

/// At most this many folds are read from one text; past them the text is shown
/// as written. Every block of a parse asks the folds which of them it belongs
/// to, so their number multiplies the cost of every parse, and a file can be
/// made of nothing but markers.
const MAX_FOLDS: usize = 512;

/// The foldable blocks of `text`, read line by line in one pass, in the order
/// they start.
///
/// Fenced code is skipped: a marker or a closing tag inside a fence is code
/// somebody wrote down, not a fold, the same line-wise look
/// [`crate::thread::has_labelled_fence`] takes.
fn regions(text: &str) -> Vec<Region> {
    let lines = lines(text);
    let mut found = Vec::new();
    // The `<details>` tags not closed yet, innermost last. A `</details>`
    // closes the last of them; a tag that cannot fold still counts for
    // that, as `None`.
    let mut unclosed: Vec<Option<Opener>> = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    for ix in 0..lines.len() {
        let said = line(text, &lines, ix);
        if let Some((mark, run, info)) = fence_line(said) {
            match fence {
                None => fence = Some((mark, run)),
                Some((m, n)) if m == mark && run >= n && info.is_empty() => fence = None,
                Some(_) => {}
            }
            continue;
        }
        if fence.is_some() {
            continue;
        }
        if let Some(region) = callout(text, &lines, ix) {
            found.push(region);
            continue;
        }
        let said = said.trim_end();
        if said.starts_with("<details") && said.ends_with('>') {
            unclosed.push(opener(text, &lines, ix));
        } else if said == "</details>" {
            if let Some(Some(opener)) = unclosed.pop() {
                found.extend(opener.closed_at(text, &lines, ix));
            }
        }
    }
    // A `<details>` is found at its close, so after the folds inside it.
    found.sort_by_key(|region| region.line);
    found.truncate(MAX_FOLDS);
    // Folds whose bars say the same words are told apart by their order, so
    // opening one does not open every other `Details`.
    let mut seen: HashMap<SharedString, usize> = HashMap::new();
    for region in &mut found {
        let count = seen.entry(region.key.clone()).or_default();
        if *count > 0 {
            region.key = format!("{} #{count}", region.key).into();
        }
        *count += 1;
    }
    found
}

/// A fence line: its mark, how many of them, and what follows the run.
fn fence_line(said: &str) -> Option<(char, usize, &str)> {
    let said = said.trim_start();
    let mark = said.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let run = said.chars().take_while(|c| *c == mark).count();
    (run >= 3).then(|| (mark, run, said[run..].trim()))
}

/// Each line's text, without its line feed or a carriage return before it.
fn lines(text: &str) -> Vec<Range<usize>> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (at, _) in text.match_indices('\n') {
        let end = if text[..at].ends_with('\r') {
            at - 1
        } else {
            at
        };
        lines.push(start..end);
        start = at + 1;
    }
    if start < text.len() {
        lines.push(start..text.len());
    }
    lines
}

/// The text of line `ix`.
fn line<'a>(text: &'a str, lines: &[Range<usize>], ix: usize) -> &'a str {
    &text[lines[ix].clone()]
}

/// A foldable callout starting at line `ix`, if the line is one.
///
/// The marker is the first line of a quote at the left margin, opening with
/// `[!type]` right after its `>` and carrying `-` for a fold closed by default,
/// `+` for one open by default, or nothing for a callout that cannot fold. The
/// text after it names the fold.
///
/// A marker whose line is not the whole of its paragraph is left alone: the bar
/// replaces a block, and the block here would be the marker line and the text
/// under it, so the text would go with the line.
fn callout(text: &str, lines: &[Range<usize>], ix: usize) -> Option<Region> {
    let written = line(text, lines, ix).trim_end();
    let quoted = written.strip_prefix('>')?;
    // Only the line that opens a quote is a marker: `[!note]` further down a
    // quote is text somebody quoted, not a callout of its own.
    if ix > 0 && line(text, lines, ix - 1).trim_end().starts_with('>') {
        return None;
    }
    let at = quoted.trim_start();
    let marker = written.len() - at.len();
    let body = at.strip_prefix("[!")?;
    let (name, after) = body.split_once(']')?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'/'))
    {
        return None;
    }
    let (sign, rest) = match after.as_bytes().first() {
        Some(b'-') => (Some('-'), &after[1..]),
        Some(b'+') => (Some('+'), &after[1..]),
        _ => (None, after),
    };
    let title = rest.trim();

    // The quote this marker opens: its lines, and no further.
    let mut last = ix;
    while last + 1 < lines.len() && line(text, lines, last + 1).trim_end().starts_with('>') {
        last += 1;
    }
    if last > ix {
        let next = line(text, lines, ix + 1).trim_end();
        let next = next.strip_prefix('>').unwrap_or(next).trim();
        if !next.is_empty() {
            return None;
        }
    }
    let title = if title.is_empty() {
        // `name` is not empty, checked above.
        let mut named = name.chars();
        let first = named.next().expect("a callout type");
        first.to_uppercase().collect::<String>() + named.as_str()
    } else {
        title.to_string()
    };
    Some(Region {
        key: format!("callout {written}").into(),
        title: title.into(),
        kind: Kind::Callout,
        foldable: sign.is_some(),
        open_by_default: sign != Some('-'),
        line: lines[ix].start,
        bar: lines[ix].start + marker,
        end: lines[last].end,
        close: None,
    })
}

/// A `<details>` tag that opens a fold, waiting for its `</details>`.
struct Opener {
    /// The tag's line.
    ix: usize,
    /// The tag as written.
    tag: String,
    title: Option<String>,
    open: bool,
}

/// The fold that a `<details>` tag on line `ix` opens, if it can open one.
///
/// `<details>` on a line of its own at the left margin and below a blank line,
/// optionally naming its title with a `<summary>` line under it, and opening
/// with `open` to show its body at first. The block ends at the `</details>`
/// that closes it, nested blocks counted, which also sits at the left margin
/// below a blank line. A tag that is indented, quoted (`> <details>`) or
/// carrying an attribute other than `open` is left as it is written.
///
/// The margins are what makes the block's own first line, and so the bar, land
/// where Markdown puts it: indented and lazy-continued lines read as something
/// else's paragraph, and a bar placed by line would then hide more than it
/// shows. The marker and the closing tag each need a blank line between them
/// and what is inside, for the same reason: a bar replaces a block, and the
/// block would be the tag together with its neighbour.
fn opener(text: &str, lines: &[Range<usize>], ix: usize) -> Option<Opener> {
    // At the left margin, on a line of its own, after a blank line.
    let opened = line(text, lines, ix).trim_end();
    if !opened.starts_with("<details") {
        return None;
    }
    if ix > 0 && !line(text, lines, ix - 1).trim().is_empty() {
        return None;
    }
    let tag_end = opened.find('>')?;
    // Only `open` is read. A tag carrying any other attribute is left as it is
    // written, since harmonium cannot say what it asks for.
    let attributes: Vec<&str> = opened["<details".len()..tag_end]
        .split_whitespace()
        .collect();
    if attributes.iter().any(|name| *name != "open") {
        return None;
    }
    let mut marker = ix;
    let mut title = None;
    let after = opened[tag_end + 1..].trim();
    if !after.is_empty() {
        title = Some(summary(after)?);
    } else if ix + 1 < lines.len() {
        if let Some(named) = summary(line(text, lines, ix + 1).trim_end()) {
            title = Some(named);
            marker = ix + 1;
        }
    }
    // Where the block's body begins: after a blank line, so the tag is a
    // paragraph of its own.
    if marker + 1 >= lines.len() || !line(text, lines, marker + 1).trim().is_empty() {
        return None;
    }
    Some(Opener {
        ix,
        tag: opened[..=tag_end].to_string(),
        title,
        open: attributes.contains(&"open"),
    })
}

impl Opener {
    /// The fold this tag opens, closed by the `</details>` on line `close`.
    fn closed_at(self, text: &str, lines: &[Range<usize>], close: usize) -> Option<Region> {
        // The closing tag needs a blank line above it too.
        if !line(text, lines, close - 1).trim().is_empty() {
            return None;
        }
        let named = self.title.unwrap_or_else(|| "Details".to_string());
        Some(Region {
            // The tag alone says nothing: two `<details>` blocks in one file
            // are mostly written just alike, and what tells them apart is the
            // title.
            key: format!("details {} {named}", self.tag).into(),
            title: named.into(),
            kind: Kind::Details,
            foldable: true,
            open_by_default: self.open,
            line: lines[self.ix].start,
            bar: lines[self.ix].start,
            end: lines[close].end,
            close: Some(lines[close].start),
        })
    }
}

/// The title `<summary>…</summary>` says, if `said` is nothing but that tag.
fn summary(said: &str) -> Option<String> {
    let inner = said.strip_prefix("<summary>")?.strip_suffix("</summary>")?;
    Some(inner.trim().to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_base::text::editor_host::{parse_markdown, BlockNode};

    use super::*;

    /// Both kinds of fold, as the task that asked for them writes them.
    const BOTH: &str = r#"Intro.

<details>
<summary>Variant B: click to expand</summary>

```python
def b():
    return "details"
```

- a bullet inside details

</details>

> [!note]- Variant A: click to expand
>
> ```python
> def a():
>     return "callout"
> ```
>
> - a bullet inside the callout

Tail.
"#;
    fn found(text: &str) -> Vec<Region> {
        regions(text)
    }

    /// The folds of the two syntaxes, with the title the bar shows.
    #[test]
    fn both_syntaxes_are_found() {
        let found = found(BOTH);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(
            (
                found[0].title.as_str(),
                found[0].open_by_default,
                found[0].kind
            ),
            ("Variant B: click to expand", false, Kind::Details)
        );
        assert_eq!(
            (
                found[1].title.as_str(),
                found[1].open_by_default,
                found[1].kind
            ),
            ("Variant A: click to expand", false, Kind::Callout)
        );
        assert_eq!(found[0].bar, BOTH.find("<details>").unwrap());
        assert_eq!(
            found[0].end,
            BOTH.find("</details>").unwrap() + "</details>".len()
        );
        assert_eq!(found[0].close, Some(BOTH.find("</details>").unwrap()));
        // A callout's bar starts after the quote's `> `, where Markdown puts it.
        assert_eq!(found[1].bar, BOTH.find("[!note]").unwrap());
        assert_eq!(
            found[1].end,
            BOTH.find("inside the callout").unwrap() + "inside the callout".len()
        );
        assert_eq!(found[1].close, None);
    }

    /// A `-` closes the fold until it is opened, a `+` opens one that can
    /// close, and a marker with neither sign cannot fold at all.
    #[test]
    fn the_sign_on_a_callout_marker_says_what_shows() {
        for (marker, open, foldable) in [
            ("[!note]- Closed", false, true),
            ("[!note]+ Open", true, true),
            ("[!note] Plain", true, false),
        ] {
            let text = format!("> {marker}\n>\n> body\n");
            let found = found(&text);
            assert_eq!(found.len(), 1, "{marker}");
            assert_eq!(found[0].open_by_default, open, "{marker}");
            assert_eq!(found[0].foldable, foldable, "{marker}");
            assert_eq!(
                found[0].title.as_str(),
                marker.split_once(' ').unwrap().1,
                "{marker}"
            );
        }
    }

    /// A callout whose marker line says nothing but `[!type]` is named for its
    /// type, and `<details>` with no summary is named `Details`.
    #[test]
    fn a_fold_without_a_title_is_named_for_its_kind() {
        let callout = found("> [!warning]-\n>\n> body\n");
        assert_eq!(callout[0].title.as_str(), "Warning");
        let html = found("<details>\n\nbody\n\n</details>\n");
        assert_eq!(html[0].title.as_str(), "Details");
        assert!(html[0].close.is_some());
    }

    /// `open` on the tag shows the body until the user closes it; any other
    /// attribute is not read, and the block is left as it is written.
    #[test]
    fn an_open_tag_opens_the_fold() {
        assert!(found("<details open>\n\nbody\n\n</details>\n")[0].open_by_default);
        assert_eq!(
            found("<details class=\"x\">\n\nbody\n\n</details>\n").len(),
            0
        );
    }

    /// What Markdown would read as one paragraph with the marker is not
    /// folded: the bar replaces a block, so the text beside the marker would
    /// go with it.
    #[test]
    fn a_marker_that_is_not_a_block_of_its_own_is_left_as_written() {
        // No blank line under the HTML tags.
        assert_eq!(
            found("<details>\n<summary>x</summary>\n- a bullet\n</details>\n").len(),
            0
        );
        // A callout whose text follows its marker line.
        assert_eq!(found("> [!note]- Title\n> said here\n").len(), 0);
        // And a block that is never closed.
        assert_eq!(found("<details>\n\nbody\n").len(), 0);
    }

    /// Only a quote line that opens with `[!type]` is a marker: a callout
    /// inside another blockquote's text, and a plain quote, are left alone.
    #[test]
    fn a_quote_that_is_not_a_marker_is_left_as_written() {
        assert_eq!(found("> a note\n> [!note]- not the first line\n").len(), 0);
        assert_eq!(found("> just quoted\n").len(), 0);
        assert_eq!(found("> > [!note]- nested\n> >\n> > body\n").len(), 0);
    }

    /// A fold inside another is found too, and is behind both of them: a
    /// callout inside an HTML block, which is where nesting puts a marker back
    /// at the left margin. A `<details>` inside a callout is quoted, so it is
    /// part of that fold's body rather than a fold of its own.
    #[test]
    fn folds_nest() {
        let text = "<details>\n\n> [!tip]- Inner\n>\n> said\n\n</details>\n";
        let found = found(text);
        assert_eq!(
            found
                .iter()
                .map(|r| (r.title.as_str(), r.kind))
                .collect::<Vec<_>>(),
            [("Details", Kind::Details), ("Inner", Kind::Callout)]
        );
        assert!(found[1].bar > found[0].bar && found[1].end <= found[0].end);
    }

    /// The state of a fold is its kind and its title: an edit elsewhere leaves
    /// it, and the same words twice in one file are two folds, by their order.
    #[test]
    fn a_folds_state_is_keyed_on_what_its_bar_says() {
        let folds = Folds::default();
        folds.set_text(BOTH);
        let regions = folds.regions();
        let both = &regions.0[..];
        assert_ne!(both[0].key, both[1].key, "two bars, two folds");
        assert!(!folds.open(&both[0]));
        folds.toggle(&both[0]);
        assert!(folds.open(&both[0]), "an opened fold closed again");
        assert!(!folds.open(&both[1]), "the other fold followed");
        // Told twice, a fold is back to what its text says.
        folds.toggle(&both[0]);
        assert!(!folds.open(&both[0]));
        // An edit anywhere else in the file leaves the fold as it was.
        folds.toggle(&both[0]);
        folds.set_text(&format!("A line above.\n\n{BOTH}"));
        let after = folds.regions();
        assert!(folds.open(&after.0[0]), "an edit above closed the fold");
        assert!(!folds.open(&after.0[1]), "and opened the other one");
        // Two HTML folds written just alike are one fold, and their titles are
        // what separates them.
        let twice = "<details>\n<summary>One</summary>\n\nsaid\n\n</details>\n\n\
                     <details>\n<summary>Two</summary>\n\nsaid\n\n</details>\n";
        let folds = Folds::default();
        folds.set_text(twice);
        let pair = folds.regions();
        assert_eq!(pair.0.len(), 2);
        assert_ne!(pair.0[0].key, pair.0[1].key);
        folds.toggle(&pair.0[0]);
        assert!(folds.open(&pair.0[0]) && !folds.open(&pair.0[1]));
        // Nor are two with no summary, which say the same `Details`.
        let alike = "<details>\n\nsaid\n\n</details>\n\n<details>\n\nsaid\n\n</details>\n";
        let folds = Folds::default();
        folds.set_text(alike);
        let pair = folds.regions();
        assert_eq!(pair.0.len(), 2);
        folds.toggle(&pair.0[1]);
        assert!(!folds.open(&pair.0[0]) && folds.open(&pair.0[1]));
    }

    /// A marker is `[!type]` right after the quote's `>`: further along the
    /// line it is quoted text, and a quote inside a quote is not a callout.
    #[test]
    fn a_marker_opens_its_line() {
        assert_eq!(found("> see [!note]- here\n").len(), 0);
        assert_eq!(found("> > [!note]- nested\n").len(), 0);
        let text = ">   [!note]- Spaced\n>\n> body\n";
        assert_eq!(found(text)[0].bar, text.find("[!").unwrap());
    }

    /// What a fence holds is code: a tag or a marker in it is not a fold, and
    /// a closing tag in it does not close one outside.
    #[test]
    fn a_fence_hides_its_markers() {
        let fenced = "```\n\n<details>\n\nsaid\n\n</details>\n```\n";
        assert_eq!(found(fenced).len(), 0);
        let quoted = "~~~\n> [!note]- x\n>\n> y\n~~~\n";
        assert_eq!(found(quoted).len(), 0);
        let around = "<details>\n\n```html\n\n<details>\n\n</details>\n```\n\n</details>\n";
        let found = found(around);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].end, around.trim_end().len());
    }

    /// A file written with CRLF ends its folds where Markdown does, before the
    /// line's carriage return.
    #[test]
    fn crlf_lines_end_before_the_carriage_return() {
        let text = "> [!note]- Title\r\n>\r\n> body\r\n\r\nafter\r\n";
        let found = found(text);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].end, text.find("body").unwrap() + "body".len());
        let html = "<details>\r\n\r\nbody\r\n\r\n</details>\r\n";
        assert_eq!(regions(html)[0].end, html.len() - 2);
    }

    /// A text of nothing but unclosed tags, or of nothing but markers, is
    /// read in one pass, and gives at most [`MAX_FOLDS`] folds.
    #[test]
    fn a_hostile_text_is_read_in_one_pass() {
        let tags = "<details>\n\n".repeat(90_000);
        let started = std::time::Instant::now();
        assert_eq!(found(&tags).len(), 0);
        let markers = "> [!a]-\n\n".repeat(90_000);
        assert_eq!(found(&markers).len(), MAX_FOLDS);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    /// Typing the `</details>` that closes a fold makes a fold out of blocks
    /// already parsed as text. The library parses an appended text from its
    /// last block on, so the revision has to ask for a whole parse.
    #[test]
    fn a_fold_closed_by_an_edit_moves_the_revision() {
        let folds = Folds::default();
        let open = "<details>\n<summary>S</summary>\n\nbody\n\n";
        folds.set_text(open);
        let before = folds.revision();
        folds.set_text(&format!("{open}x"));
        assert_eq!(folds.revision(), before, "an edit that makes no fold");
        folds.set_text(&format!("{open}</details>\n"));
        assert_ne!(folds.revision(), before);
        let closed = format!("{open}</details>\n");
        assert_eq!(
            shape(&parse(&closed, &folds)),
            [("bar", ""), ("hidden", ""), ("hidden", "")]
        );
    }

    /// What [`Folds::toggle`] does to the text has to reach the parse, so the
    /// revision it reports moves with it and with nothing else.
    #[test]
    fn toggling_moves_the_parser_revision() {
        let folds = Folds::default();
        folds.set_text(BOTH);
        let before = folds.revision();
        folds.set_text(BOTH);
        assert_eq!(folds.revision(), before, "finding the same folds again");
        folds.toggle(&folds.regions().0[0]);
        assert_ne!(folds.revision(), before);
    }

    /// How a block was parsed, named for what it is: a fold's bar, a block
    /// folded away, or the block the library makes of it.
    fn shape(blocks: &[BlockNode]) -> Vec<(&'static str, &'static str)> {
        fn custom(node: &BlockNode) -> Option<&'static str> {
            match node {
                BlockNode::Custom { node, .. } => Some(match node.name() {
                    "fold-bar" => "bar",
                    "fold-body" => "hidden",
                    _ => "other custom",
                }),
                _ => None,
            }
        }
        let mut shape = Vec::new();
        for block in blocks {
            let name = match custom(block) {
                Some(name) => name,
                None => match block {
                    BlockNode::Blockquote { .. } => "quote",
                    BlockNode::CodeBlock(_) => "code",
                    BlockNode::List { .. } => "list",
                    BlockNode::Paragraph(_) => "paragraph",
                    _ => "block",
                },
            };
            shape.push((name, ""));
            if let BlockNode::Blockquote { children, .. } = block {
                for child in children {
                    let inner = match custom(child) {
                        Some(name) => name,
                        None => match child {
                            BlockNode::CodeBlock(_) => "code",
                            BlockNode::List { .. } => "list",
                            BlockNode::Paragraph(_) => "paragraph",
                            _ => "block",
                        },
                    };
                    shape.push((inner, "in quote"));
                }
            }
        }
        shape
    }

    /// Both kinds of fold are closed at first. A callout is then one bar, its
    /// whole quote taken out of the way with it; an HTML block leaves a bar
    /// where its tag was and an empty block where each of its blocks was.
    #[test]
    fn a_closed_fold_hides_its_body_and_keeps_its_place() {
        let folds = Folds::default();
        folds.set_text(BOTH);
        let parsed = parse(BOTH, &folds);
        assert_eq!(
            shape(&parsed),
            [
                ("paragraph", ""),
                ("bar", ""),
                ("hidden", ""),
                ("hidden", ""),
                ("hidden", ""),
                ("bar", ""),
                ("paragraph", ""),
            ]
        );
    }

    /// Opening the HTML fold brings its blocks back as the library makes them;
    /// the closing tag stays hidden, since the bar says it. The callout, still
    /// closed, is one bar.
    #[test]
    fn opening_a_fold_shows_its_body_as_markdown() {
        let folds = Folds::default();
        folds.set_text(BOTH);
        let html = folds.regions().0[0].clone();
        folds.toggle(&html);
        let parsed = parse(BOTH, &folds);
        assert_eq!(
            shape(&parsed),
            [
                ("paragraph", ""),
                ("bar", ""),
                ("code", ""),
                ("list", ""),
                ("hidden", ""),
                ("bar", ""),
                ("paragraph", ""),
            ]
        );
    }

    /// A callout that cannot fold shows what is in it, and still gives its
    /// marker line to a bar.
    #[test]
    fn a_callout_without_a_sign_shows_its_body() {
        let text = "> [!note] Note\n>\n> said\n";
        let folds = Folds::default();
        folds.set_text(text);
        assert_eq!(
            shape(&parse(text, &folds)),
            [
                ("quote", ""),
                ("bar", "in quote"),
                ("paragraph", "in quote")
            ]
        );
    }

    /// A fold inside a fold is behind both: opening the outer one is not enough
    /// to show what the inner one hides, and an outer fold hides the bar of the
    /// fold inside it along with its body.
    #[test]
    fn an_inner_fold_stays_behind_its_outer_one() {
        let text = "<details>\n\n> [!tip]- Inner\n>\n> said\n\n</details>\n\nafter.\n";
        let folds = Folds::default();
        folds.set_text(text);
        assert_eq!(
            shape(&parse(text, &folds)),
            [
                ("bar", ""),
                ("hidden", ""),
                ("hidden", ""),
                ("paragraph", "")
            ],
            "a closed fold takes the fold inside it away with its body"
        );
        folds.toggle(&folds.regions().0[0].clone());
        assert_eq!(
            shape(&parse(text, &folds)),
            [("bar", ""), ("bar", ""), ("hidden", ""), ("paragraph", ""),],
            "opened outer, closed inner: the inner callout folds to its own bar"
        );
        folds.toggle(&folds.regions().0[1].clone());
        assert_eq!(
            shape(&parse(text, &folds)),
            [
                ("bar", ""),
                ("quote", ""),
                ("bar", "in quote"),
                ("paragraph", "in quote"),
                ("hidden", ""),
                ("paragraph", ""),
            ],
            "both open: only the closing tag is left hidden"
        );
    }

    /// What a bar or a hidden block copies is the file's own text for what it
    /// stands in for: tags, and the `> ` of every line of a callout, so a
    /// selection copied as its source gives back the Markdown as it is written.
    #[test]
    fn a_fold_copies_its_source() {
        let folds = Folds::default();
        folds.set_text(BOTH);
        let parsed = parse(BOTH, &folds);
        let copied = |block: &BlockNode| match block {
            BlockNode::Custom { node, .. } => node.as_markdown().to_string(),
            other => panic!("not a fold block: {:?}", std::mem::discriminant(other)),
        };
        let root = |ix| copied(&parsed[ix]);
        assert_eq!(
            root(1),
            "<details>\n<summary>Variant B: click to expand</summary>"
        );
        assert_eq!(root(2), "```python\ndef b():\n    return \"details\"\n```");
        assert_eq!(root(4), "</details>");
        // The closed callout is one bar, and it copies the whole quote.
        assert_eq!(
            root(5).trim_end(),
            "> [!note]- Variant A: click to expand\n>\n> ```python\n> def a():\n\
             >     return \"callout\"\n> ```\n>\n> - a bullet inside the callout"
        );
    }

    /// What a fold adds to the text the view renders is the Markdown it hides,
    /// so a search still reaches behind a closed fold of either kind.
    #[test]
    fn a_hidden_block_still_says_what_it_hides() {
        let folds = Folds::default();
        folds.set_text(BOTH);
        let parsed = parse(BOTH, &folds);
        let text = |block: &BlockNode| match block {
            BlockNode::Custom { node, .. } => node.as_text().to_string(),
            other => panic!("not a fold block: {:?}", std::mem::discriminant(other)),
        };
        assert_eq!(
            text(&parsed[2]),
            "```python\ndef b():\n    return \"details\"\n```"
        );
        assert!(
            text(&parsed[5]).contains("a bullet inside the callout"),
            "a closed callout says what it holds"
        );
        assert_eq!(text(&parsed[1]), "Variant B: click to expand");
    }

    fn parse(text: &str, folds: &Folds) -> Vec<BlockNode> {
        let extensions = folds.apply(MarkdownExtensions::default().raw_html(false));
        parse_markdown(text, Arc::new(extensions)).expect("the sample parses")
    }
}
