//! LaTeX math in threads' Markdown — `$…$` in a line, `$$…$$` on its own —
//! typeset to pixels by `harmonium-math`, a process of its own, since a
//! formula is an agent's and typesetting it runs a program.
//!
//! A formula is drawn as its source until its pixels come back, and stays
//! so if they never do: one that cannot be read, takes too long, or comes
//! out too large, and every one when `harmonium-math` is missing. Pixels are
//! kept per formula, size and colour, for the whole app.
//!
//! `$` also prices things, so text between two of them is only taken for a
//! formula the way Pandoc takes it: no space just inside either dollar, and
//! no digit just after the closing one. "$5 and $10" stays text.

pub mod protocol;
mod typesetter;

use std::collections::HashMap;
use std::sync::{mpsc, Arc};

use futures::StreamExt as _;
use gpui::{
    div, img, px, App, Global, Hsla, ImageSource, IntoElement, ParentElement as _, RenderImage,
    SharedString, Styled as _, Task, Window,
};
use gpui_component::text::{
    markdown_ast as mdast, InlineElement, InlineRenderContext, MarkdownNode, MarkdownParseContext,
    MarkdownPlugin,
};

use crate::theme;
use protocol::{Request, Typeset};
use typesetter::{Failure, Typesetter};

/// Formulas kept; past this, all are let go and typeset again as shown.
const CACHE_ENTRIES: usize = 1000;

/// `$…$` within a line of text, sitting on its baseline.
pub struct InlineMath;

/// `$$…$$` on lines of its own, centred.
pub struct DisplayMath;

impl MarkdownPlugin for InlineMath {
    fn name(&self) -> &str {
        "math"
    }

    fn parse(&self, node: &mdast::Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let mdast::Node::InlineMath(math) = node else {
            return None;
        };
        let source = cx.node_source(node)?;
        let after = cx.source()[node.position()?.end.offset..].chars().next();
        if !is_formula(&math.value, after) {
            return None;
        }
        Some(
            MarkdownNode::new("math", SharedString::from(math.value.clone()))
                .text(source)
                .markdown(source),
        )
    }

    /// The formula on the text's baseline; `None`, which draws its source,
    /// until it is typeset.
    fn render_inline(
        &self,
        node: &MarkdownNode,
        context: &InlineRenderContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<InlineElement> {
        let tex = node.data::<SharedString>()?;
        let scale = window.scale_factor();
        let size = context.font_size().as_f32() * scale;
        let formula = formula(tex, false, size, context.text_style().color, cx)?;
        let baseline = px(formula.baseline / scale);
        Some(InlineElement::new(formula.image(scale)).with_baseline(baseline))
    }
}

impl MarkdownPlugin for DisplayMath {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "display-math"
    }

    fn parse(&self, node: &mdast::Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let mdast::Node::Math(math) = node else {
            return None;
        };
        let source = cx.node_source(node)?;
        Some(
            MarkdownNode::new("display-math", SharedString::from(math.value.clone()))
                .text(source)
                .markdown(source),
        )
    }

    fn render(&self, node: &MarkdownNode, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let scale = window.scale_factor();
        let size = window
            .text_style()
            .font_size
            .to_pixels(window.rem_size())
            .as_f32()
            * scale;
        let formula = node
            .data::<SharedString>()
            .and_then(|tex| formula(tex, true, size, theme::fg(), cx));
        let line = div().flex().justify_center().py_1();
        match formula {
            Some(formula) => line.child(formula.image(scale)),
            None => line
                .text_color(theme::fg_dim())
                .child(SharedString::from(node.as_text().to_string())),
        }
    }
}

/// Whether `$value$`, followed by `after`, is a formula rather than two
/// prices.
fn is_formula(value: &str, after: Option<char>) -> bool {
    let inside = value.trim_matches('$');
    !inside.is_empty()
        && !inside.starts_with(char::is_whitespace)
        && !inside.ends_with(char::is_whitespace)
        && !after.is_some_and(|c| c.is_ascii_digit())
}

/// A typeset formula, in device pixels.
#[derive(Clone)]
struct Formula {
    image: Arc<RenderImage>,
    width: f32,
    height: f32,
    baseline: f32,
}

impl Formula {
    fn new(typeset: Typeset) -> Self {
        let buffer = image::RgbaImage::from_raw(typeset.width, typeset.height, typeset.bgra)
            .expect("four bytes a pixel");
        Self {
            image: Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])),
            width: typeset.width as f32,
            height: typeset.height as f32,
            baseline: typeset.baseline,
        }
    }

    /// Pixel for pixel, at the window's `scale`.
    fn image(&self, scale: f32) -> impl IntoElement {
        img(ImageSource::Render(self.image.clone()))
            .w(px(self.width / scale))
            .h(px(self.height / scale))
            .flex_none()
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    tex: SharedString,
    display: bool,
    /// The size's bits, so it can be hashed.
    size: u32,
    rgba: [u8; 4],
}

enum Entry {
    Pending,
    Typeset(Formula),
    Failed,
}

/// The app's typesetter, on a thread of its own, and what it has typeset.
struct Typesetting {
    cache: HashMap<Key, Entry>,
    requests: mpsc::Sender<Key>,
    unavailable: bool,
    _results: Task<()>,
}

impl Global for Typesetting {}

/// The formula `tex`, if typeset; if not, asks for it, and the windows are
/// drawn again once it is.
fn formula(
    tex: &SharedString,
    display: bool,
    size: f32,
    color: Hsla,
    cx: &mut App,
) -> Option<Formula> {
    let rgba = color.to_rgb();
    let key = Key {
        tex: tex.clone(),
        display,
        size: size
            .clamp(*protocol::SIZE_PX.start(), *protocol::SIZE_PX.end())
            .to_bits(),
        rgba: [rgba.r, rgba.g, rgba.b, rgba.a].map(|c| (c.clamp(0., 1.) * 255.).round() as u8),
    };
    if !cx.has_global::<Typesetting>() {
        let typesetting = start(cx);
        cx.set_global(typesetting);
    }
    let typesetting = cx.global_mut::<Typesetting>();
    match typesetting.cache.get(&key) {
        Some(Entry::Typeset(formula)) => return Some(formula.clone()),
        Some(Entry::Pending | Entry::Failed) => return None,
        None if typesetting.unavailable || tex.len() > protocol::MAX_TEX_BYTES => return None,
        None => {}
    }
    if typesetting.cache.len() >= CACHE_ENTRIES {
        let cache = std::mem::take(&mut typesetting.cache);
        for entry in cache.into_values() {
            if let Entry::Typeset(formula) = entry {
                cx.drop_image(formula.image, None);
            }
        }
    }
    let typesetting = cx.global_mut::<Typesetting>();
    if typesetting.requests.send(key.clone()).is_ok() {
        typesetting.cache.insert(key, Entry::Pending);
    } else {
        typesetting.unavailable = true;
    }
    None
}

fn start(cx: &mut App) -> Typesetting {
    let (requests, incoming) = mpsc::channel::<Key>();
    let (results, mut outgoing) = futures::channel::mpsc::unbounded();
    let started = std::thread::Builder::new()
        .name("harmonium-math".into())
        .spawn(move || {
            let mut typesetter = Typesetter::default();
            for key in incoming {
                let request = Request {
                    tex: key.tex.to_string(),
                    display: key.display,
                    size: f32::from_bits(key.size),
                    rgba: key.rgba,
                };
                let result = typesetter.typeset(&request).map(Formula::new);
                if results.unbounded_send((key, result)).is_err() {
                    break;
                }
            }
        })
        .is_ok();
    let results = cx.spawn(async move |cx| {
        while let Some(first) = outgoing.next().await {
            // Whatever else is ready goes into the same redraw.
            let mut ready = vec![first];
            while let Ok(more) = outgoing.try_recv() {
                ready.push(more);
            }
            cx.update(|cx| {
                let typesetting = cx.global_mut::<Typesetting>();
                for (key, result) in ready {
                    let entry = match result {
                        Ok(formula) => Entry::Typeset(formula),
                        Err(Failure::Formula) => Entry::Failed,
                        Err(Failure::Unavailable) => {
                            typesetting.unavailable = true;
                            Entry::Failed
                        }
                    };
                    typesetting.cache.insert(key, entry);
                }
                cx.refresh_windows();
            });
        }
    });
    Typesetting {
        cache: HashMap::new(),
        requests,
        unavailable: !started,
        _results: results,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_are_not_formulas() {
        assert!(is_formula("x^2", None));
        assert!(is_formula(r"\frac{a}{b}", Some(' ')));
        // "$5 and $10"
        assert!(!is_formula("5 and ", Some('1')));
        assert!(!is_formula(" x", None));
        assert!(!is_formula("x ", None));
        assert!(!is_formula("", None));
        assert!(!is_formula("x", Some('3')));
    }
}
