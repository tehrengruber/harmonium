//! Between the app and `harmonium-pdf`, the process that renders the pages
//! of one PDF tab, so that whatever a document does to the renderer — run it
//! out of memory, overflow its stack, spin — ends that process and not the
//! app.
//!
//! The app starts it with a shared memory region at [`SHM_FD`], writes the
//! document to its stdin and reads back what it holds ([`read_loaded`]).
//! Then, one at a time, a [`Request`] for a page at a size in pixels goes in
//! and a status comes out; the pixels themselves are left at the start of the
//! shared memory, BGRA with rows packed, which is what gpui draws, so they
//! cross with a single copy on each side instead of through a pipe.
//!
//! Little-endian throughout. Each side checks what it reads: the app treats
//! the renderer as compromised by the document it was given, so nothing it
//! says reaches the app unchecked, and it never sends text — failures are
//! codes the app words itself.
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

pub fn write_request(output: &mut impl Write, request: Request) -> io::Result<()> {
    for value in [request.page, request.width, request.height] {
        output.write_all(&value.to_le_bytes())?;
    }
    output.flush()
}

/// The next request; `None` once the app has hung up.
pub fn read_request(input: &mut impl Read) -> io::Result<Option<Request>> {
    let page = match read_u32(input) {
        Ok(page) => page,
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    };
    let request = Request {
        page,
        width: read_u32(input)?,
        height: read_u32(input)?,
    };
    if !request.fits() {
        return Err(invalid("a page size out of range"));
    }
    Ok(Some(request))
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
        let request = Request {
            page: 0,
            width: 4096,
            height: 4096,
        };
        assert!(request.fits());
        assert!(request.bytes() <= SHM_BYTES);
        assert!(!Request {
            width: 8192,
            height: 8192,
            ..request
        }
        .fits());
        assert!(!Request {
            width: 0,
            ..request
        }
        .fits());
        let mut out = Vec::new();
        write_request(
            &mut out,
            Request {
                width: 9000,
                ..request
            },
        )
        .unwrap();
        assert!(read_request(&mut out.as_slice()).is_err());
        assert_eq!(read_request(&mut [].as_slice()).unwrap(), None);
    }
}
