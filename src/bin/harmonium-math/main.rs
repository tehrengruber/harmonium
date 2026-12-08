//! `harmonium-math`: typesets the LaTeX math in threads, one formula at a
//! time, as the app asks; see [`protocol`].
//!
//! mitex turns the LaTeX into Typst, which Typst evaluates with mitex's own
//! definitions of the LaTeX commands — mitex 0.2.6's spec, bundled here as
//! the `/mitex` files, the release that runs on this Typst —
//! and lays out. The formula is an agent's, and evaluating it runs a
//! program, but one that reaches nothing: everything Typst reads comes
//! through [`Math`], which hands it only the bundled files and fonts. No
//! file on disk, no package, no network.
//!
//! What such a program can still do is spin, recurse or exhaust memory; that
//! ends this process, under the limits the app starts it with, and the app
//! shows the formula as its source.

#[path = "../../capped_heap.rs"]
mod capped_heap;
#[path = "../../math/protocol.rs"]
mod protocol;

use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter};
use std::panic::{self, AssertUnwindSafe};
use std::process::ExitCode;

use typst::diag::{FileError, FileResult};
use typst::foundations::{Bytes, Datetime, Duration};
use typst::layout::{Abs, Frame, FrameItem, Point};
use typst::syntax::{FileId, RootedPath, Source, VirtualPath, VirtualRoot};
use typst::text::{Font, FontBook};
use typst::utils::{LazyHash, Scalar};
use typst::{Library, LibraryExt, World};
use typst_layout::PagedDocument;
use typst_render::RenderOptions;

use protocol::{Request, Typeset};

/// The files a formula may import, by their path in the project.
const FILES: &[(&str, &str)] = &[
    ("/mitex/mod.typ", include_str!("mitex/mod.typ")),
    ("/mitex/prelude.typ", include_str!("mitex/prelude.typ")),
    (
        "/mitex/latex/standard.typ",
        include_str!("mitex/latex/standard.typ"),
    ),
];

/// The most this allocates: 768 MiB, where a formula takes a few dozen.
/// Counted here because macOS refuses every memory `setrlimit`; on Linux it
/// sits under the address-space limit, leaving room for code and stacks.
#[global_allocator]
static HEAP: capped_heap::Capped<{ 3 << 28 }> = capped_heap::Capped;

fn main() -> ExitCode {
    // When memory runs short, the kernel is to end this before the app.
    // Linux alone lets a process ask for that.
    #[cfg(target_os = "linux")]
    let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
    // Nobody reads stderr; a panic is answered as a formula not typeset.
    panic::set_hook(Box::new(|_| {}));
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("harmonium-math: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> io::Result<()> {
    let mut input = BufReader::new(io::stdin().lock());
    let mut output = BufWriter::new(io::stdout().lock());
    let mut world = Math::new();
    while let Some(request) = protocol::read_request(&mut input)? {
        match panic::catch_unwind(AssertUnwindSafe(|| world.typeset(&request))) {
            Ok(typeset) => protocol::write_typeset(&mut output, typeset.as_ref())?,
            // Typst's caches may be left half-written: answer, and leave the
            // next formula to a fresh process.
            Err(_) => {
                protocol::write_typeset(&mut output, None)?;
                return Ok(());
            }
        }
        // Typst memoizes across compilations; keep what the next formula
        // is likely to reuse, the definitions and fonts, and no more.
        typst::comemo::evict(10);
    }
    Ok(())
}

/// The world a formula is typeset in: its own source, mitex's definitions,
/// the bundled fonts, and nothing else.
struct Math {
    library: LazyHash<Library>,
    book: LazyHash<FontBook>,
    fonts: Vec<Font>,
    main: Source,
    files: HashMap<FileId, Source>,
}

impl Math {
    fn new() -> Self {
        let fonts: Vec<Font> = typst_assets::fonts()
            .flat_map(|data| Font::iter(Bytes::new(data)))
            .collect();
        let files = FILES
            .iter()
            .map(|(path, text)| {
                let id = file_id(path);
                (id, Source::new(id, text.to_string()))
            })
            .collect();
        Self {
            library: LazyHash::new(Library::builder().build()),
            book: LazyHash::new(FontBook::from_fonts(&fonts)),
            fonts,
            main: Source::new(file_id("/main.typ"), String::new()),
            files,
        }
    }

    /// The formula, or `None` for one mitex cannot read, Typst cannot
    /// typeset, or that comes out too large to draw.
    fn typeset(&mut self, request: &Request) -> Option<Typeset> {
        let typst = mitex::convert_math(&request.tex, None).ok()?;
        self.main.replace(&document(request, &typst));
        let document: PagedDocument = typst::compile(&*self).output.ok()?;
        let [page] = document.pages() else {
            return None;
        };
        let size = page.frame.size();
        // The text is set at the request's size in points, so a point is a
        // pixel.
        let (width, height) = (size.x.to_pt().ceil(), size.y.to_pt().ceil());
        if !(width >= 1. && height >= 1. && protocol::fits(width as u32, height as u32)) {
            return None;
        }
        let baseline = baseline(&page.frame, Point::zero())?.to_pt() as f32;
        let pixmap = typst_render::render(
            page,
            &RenderOptions {
                pixel_per_pt: Scalar::new(1.0),
                render_bleed: false,
            },
        );
        let (width, height) = (pixmap.width(), pixmap.height());
        if !protocol::fits(width, height) {
            return None;
        }
        let mut bgra = Vec::with_capacity(width as usize * height as usize * 4);
        for pixel in pixmap.pixels() {
            let pixel = pixel.demultiply();
            bgra.extend([pixel.blue(), pixel.green(), pixel.red(), pixel.alpha()]);
        }
        Some(Typeset {
            width,
            height,
            baseline: baseline.clamp(0., height as f32),
            bgra,
        })
    }
}

impl World for Math {
    fn library(&self) -> &LazyHash<Library> {
        &self.library
    }

    fn book(&self) -> &LazyHash<FontBook> {
        &self.book
    }

    fn main(&self) -> FileId {
        self.main.id()
    }

    fn source(&self, id: FileId) -> FileResult<Source> {
        if id == self.main.id() {
            return Ok(self.main.clone());
        }
        self.files.get(&id).cloned().ok_or(FileError::AccessDenied)
    }

    /// Images, data files, plugins: none.
    fn file(&self, _: FileId) -> FileResult<Bytes> {
        Err(FileError::AccessDenied)
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.fonts.get(index).cloned()
    }

    fn today(&self, _: Option<Duration>) -> Option<Datetime> {
        None
    }
}

fn file_id(path: &str) -> FileId {
    RootedPath::new(
        VirtualRoot::Project,
        VirtualPath::new(path).expect("a valid path"),
    )
    .intern()
}

/// The Typst document for one formula: just it, on a page its own size, in
/// a box, which keeps its baseline for [`baseline`] to find. An equation in
/// a line is as tall as the text's edges, by default cap height to baseline:
/// at the glyphs' bounds, nothing reaches outside it.
fn document(request: &Request, typst: &str) -> String {
    let [r, g, b, a] = request.rgba;
    let size = request.size;
    let math = format!(
        r#"eval("$" + "{}" + "$", scope: mitex-scope)"#,
        string_literal(typst)
    );
    let math = if request.display {
        format!("math.display({math})")
    } else {
        math
    };
    format!(
        "#import \"/mitex/mod.typ\": mitex-scope\n\
         #set page(width: auto, height: auto, margin: 0pt, fill: none)\n\
         #set text(size: {size}pt, fill: rgb({r}, {g}, {b}, {a}), top-edge: \"bounds\", bottom-edge: \"bounds\")\n\
         #box(math.equation(block: false, {math}))\n"
    )
}

/// `text` as the inside of a Typst string literal.
fn string_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Where the box [`document`] puts the formula in has its baseline, from
/// the top of the page. Boxes are the only hard frames on it; the soft ones
/// around them are merged into their parents and keep no baseline.
fn baseline(frame: &Frame, at: Point) -> Option<Abs> {
    frame.items().find_map(|(position, item)| {
        let FrameItem::Group(group) = item else {
            return None;
        };
        let at = at + *position;
        if group.frame.kind().is_soft() {
            baseline(&group.frame, at)
        } else {
            Some(at.y + group.frame.baseline())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(tex: &str) -> Request {
        Request {
            tex: tex.into(),
            display: false,
            size: 20.,
            rgba: [0, 0, 0, 255],
        }
    }

    #[test]
    fn formulas_are_typeset_with_their_baseline() {
        let mut world = Math::new();
        let typeset = world
            .typeset(&request(r"\frac{a}{b} + \sqrt{x^2}"))
            .unwrap();
        assert!(typeset.width > 20 && typeset.height > 20, "{typeset:?}");
        // A fraction reaches below the baseline.
        assert!(typeset.baseline > 0. && typeset.baseline < typeset.height as f32);
        let ink = typeset.bgra.chunks(4).map(|pixel| pixel[3]).max();
        assert!(
            ink > Some(200),
            "{ink:?} {}x{}",
            typeset.width,
            typeset.height
        );
        // Transparent around the glyphs.
        assert!(typeset.bgra.chunks(4).any(|pixel| pixel[3] == 0));
    }

    #[test]
    fn a_formula_reaches_nothing_outside() {
        let mut world = Math::new();
        for tex in [
            // Into Typst code through a string mitex passes on.
            r#"\text{"+ read("/etc/passwd") +"}"#,
            r"\includegraphics{/etc/passwd}",
        ] {
            if let Some(typeset) = world.typeset(&request(tex)) {
                // Typeset as text, then, not read.
                assert!(typeset.width < 2000, "{tex}");
            }
        }
        // Typst code itself, as if mitex had let it through.
        for code in [
            r#"#read("/etc/passwd")"#,
            r#"#image("/etc/passwd")"#,
            r#"#import "@preview/xarrow:0.2.0": xarrow"#,
            r#"#plugin("/etc/passwd")"#,
        ] {
            let world = Math {
                main: Source::new(file_id("/main.typ"), code.into()),
                ..Math::new()
            };
            let compiled = typst::compile::<PagedDocument>(&world).output;
            assert!(compiled.is_err(), "{code}");
        }
    }

    #[test]
    fn what_cannot_be_typeset_is_not() {
        let mut world = Math::new();
        assert!(world
            .typeset(&request(r"\begin{nonsense}x\end{nonsense}"))
            .is_none());
        // Too large to draw.
        let wide = "x".repeat(protocol::MAX_TEX_BYTES);
        assert!(world
            .typeset(&Request {
                size: 200.,
                ..request(&wide)
            })
            .is_none());
    }
}
