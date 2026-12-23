//! Between the app and `harmonium-pdf`, the process that renders the pages
//! of one PDF tab, so that whatever a document does to the renderer — run it
//! out of memory, overflow its stack, spin — ends that process and not the
//! app.
//!
//! The app starts it with a shared memory region at [`SHM_FD`], writes the
//! document to its stdin and reads back what it holds ([`read_loaded`]).
//! Then, one at a time, a [`Job`] goes in — a [`Request`] for a page at a
//! size in pixels, or a [`Job::Search`] for a phrase of at most
//! [`MAX_QUERY_BYTES`] bytes — and its answer comes out. A rendered page's
//! pixels are left at the start of the shared memory, BGRA with rows packed,
//! which is what gpui draws, so they cross with a single copy on each side
//! instead of through a pipe. A search's answer is the boxes its matches are
//! in ([`Hit`]), as bound and checked as anything else the renderer says.
//!
//! Little-endian throughout. Each side checks what it reads: the app treats
//! the renderer as compromised by the document it was given, so nothing it
//! says reaches the app unchecked, and it never sends text — failures are
//! codes the app words itself, and what a search found is geometry only.
//! A document's text is read out, matched and thrown away in the renderer, so
//! no string from a PDF is parsed or shown by the app.
//!
//! Self-contained — std only — so that both sides compile this one file: the
//! app as `file_view::pdf_protocol`, `harmonium-pdf` with
//! `#[path = "../../file_view/pdf_protocol.rs"] mod protocol;`.

// Each side uses its own half.
#![allow(dead_code)]

use std::io::{self, Read, Write};
use std::ops::RangeInclusive;

/// The descriptor the shared memory is at in the renderer.
pub const SHM_FD: i32 = 3;

/// Longer documents are refused.
pub const MAX_PAGES: usize = 200;

/// The largest a page is rendered, a side: what the GPU takes as one texture.
pub const MAX_SIDE: u32 = 8192;

/// The most pixels one page is rendered with: 64 MiB of them.
pub const MAX_PAGE_PIXELS: u32 = 16 << 20;

/// The size of the shared memory: one page at its largest.
pub const SHM_BYTES: usize = MAX_PAGE_PIXELS as usize * 4;

/// The largest document the renderer takes; the app sends no more than its
/// own limit on files anyway.
pub const MAX_DOCUMENT_BYTES: u64 = 64 << 20;

/// Page sizes in points a document may have: one under 2pt would come out
/// without a pixel, and PDF itself stops at 14400.
pub const PAGE_POINTS: RangeInclusive<f32> = 2.0..=14400.;

/// The longest a search's query may be, in bytes. Longer than this is no
/// phrase someone is looking for.
pub const MAX_QUERY_BYTES: usize = 256;

/// The most matches one search reports: what a document that repeats a
/// letterform on every line would send otherwise. The renderer says whether
/// there were more.
pub const MAX_MATCHES: usize = 1000;

/// Why a document is not shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadError {
    NotPdf = 1,
    Encrypted = 2,
    NoPages = 3,
    TooManyPages = 4,
    BadPageSize = 5,
}

impl LoadError {
    fn from_code(code: u8) -> Option<Self> {
        [
            Self::NotPdf,
            Self::Encrypted,
            Self::NoPages,
            Self::TooManyPages,
            Self::BadPageSize,
        ]
        .into_iter()
        .find(|error| *error as u8 == code)
    }

    pub fn message(self) -> String {
        match self {
            Self::NotPdf => "not a readable PDF".into(),
            Self::Encrypted => "password-protected PDFs are not shown".into(),
            Self::NoPages => "the PDF has no pages".into(),
            Self::TooManyPages => format!("it has too many pages; at most {MAX_PAGES} are shown"),
            Self::BadPageSize => "a page has an impossible size".into(),
        }
    }
}

/// What the app asks a renderer to do with a document, one at a time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Job {
    Render(Request),
    /// Find `query` — the bytes of one, at most [`MAX_QUERY_BYTES`] long —
    /// in the text of every page, and report the box of each match.
    Search {
        query: Vec<u8>,
    },
}

/// A page, by index, to render at `width`×`height` pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub page: u32,
    pub width: u32,
    pub height: u32,
}

impl Request {
    /// Whether the pixels fit the shared memory and a texture.
    pub fn fits(&self) -> bool {
        (1..=MAX_SIDE).contains(&self.width)
            && (1..=MAX_SIDE).contains(&self.height)
            && u64::from(self.width) * u64::from(self.height) <= u64::from(MAX_PAGE_PIXELS)
    }

    pub fn bytes(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

fn read_u8(input: &mut impl Read) -> io::Result<u8> {
    let mut byte = [0];
    input.read_exact(&mut byte)?;
    Ok(byte[0])
}

fn read_u32(input: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0; 4];
    input.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_f32(input: &mut impl Read) -> io::Result<f32> {
    Ok(f32::from_bits(read_u32(input)?))
}

pub fn write_document(output: &mut impl Write, document: &[u8]) -> io::Result<()> {
    output.write_all(&(document.len() as u64).to_le_bytes())?;
    output.write_all(document)?;
    output.flush()
}

pub fn read_document(input: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut length = [0; 8];
    input.read_exact(&mut length)?;
    let length = u64::from_le_bytes(length);
    if length > MAX_DOCUMENT_BYTES {
        return Err(invalid("the document is too large"));
    }
    let mut document = vec![0; length as usize];
    input.read_exact(&mut document)?;
    Ok(document)
}

/// The pages' sizes in points, or why there are none to show.
pub fn write_loaded(
    output: &mut impl Write,
    loaded: Result<&[(f32, f32)], LoadError>,
) -> io::Result<()> {
    match loaded {
        Ok(sizes) => {
            output.write_all(&[0])?;
            output.write_all(&(sizes.len() as u32).to_le_bytes())?;
            for (width, height) in sizes {
                output.write_all(&width.to_le_bytes())?;
                output.write_all(&height.to_le_bytes())?;
            }
        }
        Err(error) => output.write_all(&[error as u8])?,
    }
    output.flush()
}

/// What a renderer found in a document: its pages' sizes in points, or why
/// it is not shown.
pub type Loaded = Result<Vec<(f32, f32)>, LoadError>;

pub fn read_loaded(input: &mut impl Read) -> io::Result<Loaded> {
    let code = read_u8(input)?;
    if code != 0 {
        return LoadError::from_code(code)
            .map(Err)
            .ok_or_else(|| invalid("an unknown error"));
    }
    let count = read_u32(input)? as usize;
    if count == 0 || count > MAX_PAGES {
        return Err(invalid("a page count out of range"));
    }
    let mut sizes = Vec::with_capacity(count);
    for _ in 0..count {
        let size = (read_f32(input)?, read_f32(input)?);
        if !PAGE_POINTS.contains(&size.0) || !PAGE_POINTS.contains(&size.1) {
            return Err(invalid("a page size out of range"));
        }
        sizes.push(size);
    }
    Ok(Ok(sizes))
}

/// The tags of the two kinds of [`Job`], first on the wire.
const RENDER: u32 = 0;
const SEARCH: u32 = 1;

pub fn write_job(output: &mut impl Write, job: &Job) -> io::Result<()> {
    match job {
        Job::Render(request) => {
            output.write_all(&RENDER.to_le_bytes())?;
            for value in [request.page, request.width, request.height] {
                output.write_all(&value.to_le_bytes())?;
            }
        }
        Job::Search { query } => {
            if query.len() > MAX_QUERY_BYTES {
                return Err(invalid("a query that is too long"));
            }
            output.write_all(&SEARCH.to_le_bytes())?;
            output.write_all(&(query.len() as u32).to_le_bytes())?;
            output.write_all(query)?;
        }
    }
    output.flush()
}

/// The next job; `None` once the app has hung up.
pub fn read_job(input: &mut impl Read) -> io::Result<Option<Job>> {
    let tag = match read_u32(input) {
        Ok(tag) => tag,
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    };
    match tag {
        RENDER => {
            let request = Request {
                page: read_u32(input)?,
                width: read_u32(input)?,
                height: read_u32(input)?,
            };
            if !request.fits() {
                return Err(invalid("a page size out of range"));
            }
            Ok(Some(Job::Render(request)))
        }
        SEARCH => {
            let length = read_u32(input)? as usize;
            if length > MAX_QUERY_BYTES {
                return Err(invalid("a query that is too long"));
            }
            let mut query = vec![0; length];
            input.read_exact(&mut query)?;
            Ok(Some(Job::Search { query }))
        }
        _ => Err(invalid("an unknown job")),
    }
}

/// Where a search found one: the page, and its box in that page's points,
/// from its top left, which is how the app lays the rendered page out.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    pub page: u32,
    /// x0, y0, x1, y1 in points.
    pub rect: [f32; 4],
}

/// The matches, in reading order, and whether there were more than
/// [`MAX_MATCHES`] of them.
pub fn write_hits(output: &mut impl Write, hits: &[Hit], more: bool) -> io::Result<()> {
    output.write_all(&[u8::from(more)])?;
    output.write_all(&(hits.len() as u32).to_le_bytes())?;
    for hit in hits {
        output.write_all(&hit.page.to_le_bytes())?;
        for value in hit.rect {
            output.write_all(&value.to_le_bytes())?;
        }
    }
    output.flush()
}

/// What a search found, with every box brought inside the page it is on: a
/// document can put text outside the box it is shown in, and hayro clips it
/// there, so a box is clamped rather than refused — one stray glyph is no
/// reason to fail a search. A page the document does not have, or a box that
/// is not a number, is the renderer saying something it should not.
pub fn read_hits(input: &mut impl Read, sizes: &[(f32, f32)]) -> io::Result<(Vec<Hit>, bool)> {
    let more = match read_u8(input)? {
        0 => false,
        1 => true,
        _ => return Err(invalid("an unknown flag")),
    };
    let count = read_u32(input)? as usize;
    if count > MAX_MATCHES {
        return Err(invalid("too many matches"));
    }
    let mut hits = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let page = read_u32(input)?;
        let Some(&(width, height)) = sizes.get(page as usize) else {
            return Err(invalid("a match on a page there is not"));
        };
        let mut rect = [0.; 4];
        for value in &mut rect {
            let read = read_f32(input)?;
            if !read.is_finite() {
                return Err(invalid("a match at no place"));
            }
            *value = read;
        }
        let [x0, y0, x1, y1] = rect;
        hits.push(Hit {
            page,
            rect: [
                x0.min(x1).clamp(0., width),
                y0.min(y1).clamp(0., height),
                x0.max(x1).clamp(0., width),
                y0.max(y1).clamp(0., height),
            ],
        });
    }
    Ok((hits, more))
}

/// Whether the page is in the shared memory; `false` for one it does not
/// have.
pub fn write_rendered(output: &mut impl Write, rendered: bool) -> io::Result<()> {
    output.write_all(&[u8::from(!rendered)])?;
    output.flush()
}

pub fn read_rendered(input: &mut impl Read) -> io::Result<bool> {
    match read_u8(input)? {
        0 => Ok(true),
        1 => Ok(false),
        _ => Err(invalid("an unknown status")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_renderer_says_is_checked() {
        let mut out = Vec::new();
        write_loaded(&mut out, Ok(&[(612., 792.), (100., 50.)])).unwrap();
        assert_eq!(
            read_loaded(&mut out.as_slice()).unwrap(),
            Ok(vec![(612., 792.), (100., 50.)])
        );

        let mut out = Vec::new();
        write_loaded(&mut out, Err(LoadError::Encrypted)).unwrap();
        assert_eq!(
            read_loaded(&mut out.as_slice()).unwrap(),
            Err(LoadError::Encrypted)
        );

        // Sizes no document has, more pages than allowed, unknown codes.
        for sizes in [
            vec![(f32::NAN, 1.)],
            vec![(1e9, 10.)],
            vec![(10., 10.); MAX_PAGES + 1],
        ] {
            let mut out = Vec::new();
            write_loaded(&mut out, Ok(&sizes)).unwrap();
            assert!(read_loaded(&mut out.as_slice()).is_err(), "{sizes:?}");
        }
        assert!(read_loaded(&mut [9u8].as_slice()).is_err());
        assert!(read_rendered(&mut [7u8].as_slice()).is_err());
    }

    #[test]
    fn requests_fit_the_shared_memory() {
        let render = Request {
            page: 0,
            width: 4096,
            height: 4096,
        };
        assert!(render.fits());
        assert!(render.bytes() <= SHM_BYTES);
        assert!(!Request {
            width: 8192,
            height: 8192,
            ..render
        }
        .fits());
        assert!(!Request { width: 0, ..render }.fits());

        let mut out = Vec::new();
        write_job(
            &mut out,
            &Job::Render(Request {
                width: 9000,
                ..render
            }),
        )
        .unwrap();
        assert!(read_job(&mut out.as_slice()).is_err());
        assert_eq!(read_job(&mut [].as_slice()).unwrap(), None);

        // Both kinds of job, and nothing else, survive the wire.
        for job in [
            Job::Render(render),
            Job::Search {
                query: b"a phrase".to_vec(),
            },
            Job::Search { query: Vec::new() },
        ] {
            let mut out = Vec::new();
            write_job(&mut out, &job).unwrap();
            assert_eq!(read_job(&mut out.as_slice()).unwrap(), Some(job));
        }
        let mut out = Vec::new();
        write_job(
            &mut out,
            &Job::Search {
                query: vec![b'x'; MAX_QUERY_BYTES + 1],
            },
        )
        .unwrap_err();
        // A length the app would not send.
        let long = [SEARCH.to_le_bytes(), 1000u32.to_le_bytes()].concat();
        assert!(read_job(&mut long.as_slice()).is_err());
        assert!(read_job(&mut 7u32.to_le_bytes().as_slice()).is_err());
    }

    #[test]
    fn a_search_answers_with_boxes_the_app_can_trust() {
        let sizes = [(612., 792.), (100., 100.)];
        let hits = [
            Hit {
                page: 0,
                rect: [10., 20., 110., 34.],
            },
            Hit {
                page: 1,
                rect: [0., 0., 100., 12.],
            },
        ];
        for more in [false, true] {
            let mut out = Vec::new();
            write_hits(&mut out, &hits, more).unwrap();
            assert_eq!(
                read_hits(&mut out.as_slice(), &sizes).unwrap(),
                (hits.to_vec(), more)
            );
        }

        // Outside the page it is on: clamped in, and its corners straightened.
        let mut out = Vec::new();
        write_hits(
            &mut out,
            &[Hit {
                page: 0,
                rect: [-50., 800., 900., -3.],
            }],
            false,
        )
        .unwrap();
        assert_eq!(
            read_hits(&mut out.as_slice(), &sizes).unwrap().0,
            [Hit {
                page: 0,
                rect: [0., 0., 612., 792.],
            }]
        );

        // A page there is not, a box that is not a number, too many matches,
        // an unknown flag.
        for bytes in [
            vec![
                0, 1, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
            {
                let mut at = f32::NAN.to_le_bytes().to_vec();
                at.extend([1f32, 2., 3.].iter().flat_map(|v| v.to_le_bytes()));
                [0, 1, 0, 0, 0, 0, 0, 0, 0].into_iter().chain(at).collect()
            },
            (0..MAX_MATCHES as u32 + 1)
                .flat_map(|v| v.to_le_bytes())
                .collect(),
            vec![7],
        ] {
            assert!(
                read_hits(&mut bytes.as_slice(), &sizes).is_err(),
                "{bytes:?}"
            );
        }
        // NaN and infinity are no place to be.
        for value in [f32::NAN, f32::INFINITY] {
            let mut out = Vec::new();
            write_hits(
                &mut out,
                &[Hit {
                    page: 0,
                    rect: [value, 0., 1., 1.],
                }],
                false,
            )
            .unwrap();
            assert!(read_hits(&mut out.as_slice(), &sizes).is_err());
        }
    }
}
