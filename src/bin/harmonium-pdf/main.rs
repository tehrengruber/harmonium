//! `harmonium-pdf`: renders the pages of one PDF for a harmonium tab, as
//! the app asks for them.
//!
//! The app starts one per PDF tab, under limits on its memory and CPU time,
//! and talks to it as [`protocol`] describes. A document that exhausts what
//! hayro can take — a decompression bomb, an image claiming a terabyte —
//! ends this process, and the app shows the page as one that could not be
//! rendered.

#[path = "../../file_view/pdf_protocol.rs"]
mod protocol;

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs::File;
use std::io::{self, BufReader, BufWriter};
use std::os::fd::FromRawFd;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};

use hayro::hayro_interpret::util::TransformExt;
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::{LoadPdfError, Pdf};
use hayro::kurbo::Affine;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::{PixmapMut, RasterizerSettings, RenderContext, Resources, TargetInit};
use hayro::{RenderCache, RenderSettings};
use memmap2::MmapMut;

use protocol::{LoadError, Request};

/// The most this allocates: 1.5 GiB. Counted here because macOS refuses
/// every memory `setrlimit`; on Linux it sits under the address-space limit,
/// leaving room for code, stacks and the shared memory.
const HEAP_LIMIT: usize = 3 << 29;

/// The system allocator, held to [`HEAP_LIMIT`]: past it an allocation
/// fails, which ends the process.
struct Capped;

static ALLOCATED: AtomicUsize = AtomicUsize::new(0);

/// Count `bytes` more, unless that goes past the limit.
fn reserve(bytes: usize) -> bool {
    let before = ALLOCATED.fetch_add(bytes, Ordering::Relaxed);
    if before.saturating_add(bytes) > HEAP_LIMIT {
        ALLOCATED.fetch_sub(bytes, Ordering::Relaxed);
        return false;
    }
    true
}

/// `ptr`, an allocation of `bytes` just made, with them given back if it failed.
fn counted(ptr: *mut u8, bytes: usize) -> *mut u8 {
    if ptr.is_null() {
        ALLOCATED.fetch_sub(bytes, Ordering::Relaxed);
    }
    ptr
}

// SAFETY: every call goes to the system allocator as it came; only the
// count is ours.
unsafe impl GlobalAlloc for Capped {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !reserve(layout.size()) {
            return std::ptr::null_mut();
        }
        counted(unsafe { System.alloc(layout) }, layout.size())
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if !reserve(layout.size()) {
            return std::ptr::null_mut();
        }
        counted(unsafe { System.alloc_zeroed(layout) }, layout.size())
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        ALLOCATED.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let grown = new_size.saturating_sub(layout.size());
        if !reserve(grown) {
            return std::ptr::null_mut();
        }
        let new = counted(unsafe { System.realloc(ptr, layout, new_size) }, grown);
        if !new.is_null() {
            ALLOCATED.fetch_sub(layout.size().saturating_sub(new_size), Ordering::Relaxed);
        }
        new
    }
}

#[global_allocator]
static HEAP: Capped = Capped;

fn main() -> ExitCode {
    // When memory runs short, the kernel is to end this before the app.
    // Linux alone lets a process ask for that.
    #[cfg(target_os = "linux")]
    let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("harmonium-pdf: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> io::Result<()> {
    // SAFETY: the app puts the shared memory at this descriptor for us
    // alone, and nothing else here opens it.
    let shm = unsafe { File::from_raw_fd(protocol::SHM_FD) };
    // SAFETY: the app writes to the mapping only while no request is out,
    // and we only while one is, so the two never touch it at once.
    let mut shm = unsafe { MmapMut::map_mut(&shm)? };
    if shm.len() < protocol::SHM_BYTES {
        return Err(io::Error::other("the shared memory is too small"));
    }
    let mut input = BufReader::new(io::stdin().lock());
    let mut output = BufWriter::new(io::stdout().lock());

    let document = protocol::read_document(&mut input)?;
    let pdf = match Pdf::new(document) {
        Ok(pdf) => pdf,
        Err(LoadPdfError::Decryption(_)) => {
            return protocol::write_loaded(&mut output, Err(LoadError::Encrypted));
        }
        Err(_) => return protocol::write_loaded(&mut output, Err(LoadError::NotPdf)),
    };
    let pages = pdf.pages();
    let sizes: Vec<(f32, f32)> = pages.iter().map(|page| page.render_dimensions()).collect();
    let loaded = if sizes.is_empty() {
        Err(LoadError::NoPages)
    } else if sizes.len() > protocol::MAX_PAGES {
        Err(LoadError::TooManyPages)
    } else if sizes
        .iter()
        .any(|(w, h)| !protocol::PAGE_POINTS.contains(w) || !protocol::PAGE_POINTS.contains(h))
    {
        Err(LoadError::BadPageSize)
    } else {
        Ok(sizes.as_slice())
    };
    protocol::write_loaded(&mut output, loaded)?;
    if loaded.is_err() {
        return Ok(());
    }

    // Kept across pages: fonts and images a document reuses are read once.
    let cache = RenderCache::new();
    let settings = InterpreterSettings::default();
    let render_settings = RenderSettings::default();
    let mut context = RenderContext::new(1, 1);
    let mut resources = Resources::default();
    while let Some(request) = protocol::read_request(&mut input)? {
        let Request { page, width, height } = request;
        let Some(page) = pages.get(page as usize) else {
            protocol::write_rendered(&mut output, false)?;
            continue;
        };
        // `fits` holds them to MAX_SIDE, well within u16.
        context.reset_and_resize(width as u16, height as u16);
        let (page_width, page_height) = page.render_dimensions();
        let transform = Affine::scale_non_uniform(
            f64::from(width) / f64::from(page_width),
            f64::from(height) / f64::from(page_height),
        ) * page.initial_transform(true).to_kurbo();
        hayro::render_into(page, &cache, &settings, &render_settings, &mut context, transform);
        context.flush();
        // Straight into the shared memory, without a pixmap of our own.
        let pixels = &mut shm[..request.bytes()];
        let target = PixmapMut::new(width as u16, height as u16, pixels)
            .expect("a request's bytes are its pixels");
        context.render_with(
            target,
            &mut resources,
            RasterizerSettings { target_init: TargetInit::Clear(WHITE), ..Default::default() },
        );
        // vello writes RGBA; gpui draws BGRA. On white every pixel is
        // opaque, so premultiplied or not is the same.
        for pixel in shm[..request.bytes()].as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        protocol::write_rendered(&mut output, true)?;
    }
    Ok(())
}
