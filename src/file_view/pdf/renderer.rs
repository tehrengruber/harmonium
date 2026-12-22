//! The app's end of a `harmonium-pdf` process: one per PDF tab.
//!
//! The renderer runs under [`MEMORY_LIMIT`] and [`CPU_SECONDS`], with no
//! core dumps, first in line for the OOM killer, and with an empty
//! environment. When it dies — a page it could not render, or simply its CPU
//! time spent — it is started again for the next page, and the page it died
//! on is retried once on a fresh one before it counts as failed. After
//! [`RESTARTS`] the document is given up on.
//!
//! Calls block: they belong on a thread of their own.

use std::fs::File;
use std::io::{self, BufReader, BufWriter};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};

use memmap2::Mmap;

use crate::file_view::pdf_protocol::{self as protocol, Hit, Job, LoadError, Loaded, Request};

/// The renderer's address space, where the system can limit it. A page at
/// its largest takes a few hundred MB; a document that asks for more is one
/// built to. `harmonium-pdf` also caps its own heap, on every system.
pub const MEMORY_LIMIT: u64 = 2 << 30;

/// The renderer's CPU time before the kernel ends it. Not per page: one that
/// has rendered a long while is ended too, and started afresh.
pub const CPU_SECONDS: u64 = 60;

/// Times a document's renderer is started again before it is given up on.
pub const RESTARTS: u32 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderError {
    /// This page could not be rendered; others may.
    Page,
    /// The renderer is given up on, or was stopped.
    Stopped,
}

/// Stops a renderer from another thread, as a tab closes.
#[derive(Clone, Default)]
pub struct Stopper(Arc<Mutex<Running>>);

#[derive(Default)]
struct Running {
    child: Option<Child>,
    stopped: bool,
}

impl Stopper {
    pub fn stop(&self) {
        let mut running = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        running.stopped = true;
        if let Some(child) = running.child.as_mut() {
            let _ = child.kill();
        }
    }

    fn stopped(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .stopped
    }

    /// Ends the process, if any, and reaps it.
    fn end(&self) {
        let child = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .child
            .take();
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct Process {
    input: BufWriter<ChildStdin>,
    output: BufReader<ChildStdout>,
    /// Whether it has answered a job: one that dies on its first is not
    /// retried.
    answered: bool,
}

pub struct Renderer {
    document: Vec<u8>,
    /// The pages' sizes in points, which is what bounds what a search's
    /// answer may say.
    sizes: Vec<(f32, f32)>,
    /// Read only between a request's answer and the next request, while the
    /// renderer leaves it alone.
    shm: Mmap,
    shm_file: File,
    process: Option<Process>,
    restarts: u32,
    stopper: Stopper,
}

impl Renderer {
    /// A renderer for `document`, and its pages' sizes in points; or why it
    /// is not shown.
    pub fn open(document: Vec<u8>) -> Result<(Self, Vec<(f32, f32)>), String> {
        let shm_file = shared_memory().map_err(|error| format!("cannot render PDFs: {error}"))?;
        // SAFETY: the mapping is only read, and only while the renderer is
        // not writing it; see `shm`.
        let shm = unsafe { Mmap::map(&shm_file) }
            .map_err(|error| format!("cannot render PDFs: {error}"))?;
        let mut renderer = Self {
            document,
            sizes: Vec::new(),
            shm,
            shm_file,
            process: None,
            restarts: 0,
            stopper: Stopper::default(),
        };
        let (process, loaded) = match renderer.spawn() {
            Ok(started) => started,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err("cannot render PDFs: harmonium-pdf is missing".into())
            }
            Err(_) => {
                renderer.stopper.end();
                return Err("the PDF could not be read".into());
            }
        };
        let sizes = loaded.map_err(LoadError::message)?;
        renderer.sizes = sizes.clone();
        renderer.process = Some(process);
        Ok((renderer, sizes))
    }

    pub fn stopper(&self) -> Stopper {
        self.stopper.clone()
    }

    /// The page, BGRA, `request.width`×`request.height` with rows packed.
    pub fn render(&mut self, request: Request) -> Result<Vec<u8>, RenderError> {
        if !request.fits() || request.page as usize >= self.pages() {
            return Err(RenderError::Page);
        }
        let bytes = request.bytes();
        let rendered = self.ask(Job::Render(request), |process, _| {
            protocol::read_rendered(&mut process.output)
        })?;
        if !rendered {
            return Err(RenderError::Page);
        }
        Ok(self.shm[..bytes].to_vec())
    }

    /// `query` in the document's text: where its matches are, in reading
    /// order, and whether there were more than the protocol holds. The text
    /// itself stays in the renderer, and the boxes come back inside the pages
    /// this has sizes for ([`protocol::read_hits`]).
    pub fn search(&mut self, query: &str) -> Result<(Vec<Hit>, bool), RenderError> {
        let query = query.as_bytes();
        if query.is_empty() || query.len() > protocol::MAX_QUERY_BYTES {
            return Err(RenderError::Page);
        }
        self.ask(
            Job::Search {
                query: query.to_vec(),
            },
            |process, sizes| protocol::read_hits(&mut process.output, sizes),
        )
    }

    /// The number of pages.
    pub fn pages(&self) -> usize {
        self.sizes.len()
    }

    /// One job, and its answer: `read` takes it off the process once `job` is
    /// in, and is given the page sizes to check an answer against.
    fn ask<T>(
        &mut self,
        job: Job,
        read: impl Fn(&mut Process, &[(f32, f32)]) -> io::Result<T>,
    ) -> Result<T, RenderError> {
        loop {
            if self.stopper.stopped() {
                return Err(RenderError::Stopped);
            }
            let mut process = match self.process.take() {
                Some(process) => process,
                None => self.restart()?,
            };
            let fresh = !process.answered;
            match protocol::write_job(&mut process.input, &job)
                .and_then(|()| read(&mut process, &self.sizes))
            {
                Ok(answer) => {
                    process.answered = true;
                    self.process = Some(process);
                    return Ok(answer);
                }
                // It died, or said something it should not have.
                Err(_) => {
                    self.stopper.end();
                    if fresh {
                        return Err(RenderError::Page);
                    }
                }
            }
        }
    }

    fn restart(&mut self) -> Result<Process, RenderError> {
        if self.restarts >= RESTARTS {
            return Err(RenderError::Stopped);
        }
        self.restarts += 1;
        match self.spawn() {
            Ok((process, Ok(sizes))) if sizes == self.sizes => Ok(process),
            _ => {
                self.stopper.end();
                Err(RenderError::Stopped)
            }
        }
    }

    /// A renderer process with the document loaded, and what it found.
    fn spawn(&mut self) -> io::Result<(Process, Loaded)> {
        let mut command = Command::new(renderer_path()?);
        command
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        crate::platform::confine(
            &mut command,
            &self.shm_file,
            protocol::SHM_FD,
            MEMORY_LIMIT,
            CPU_SECONDS,
        )?;
        let mut child = command.spawn()?;
        let input = child.stdin.take().expect("piped");
        let output = child.stdout.take().expect("piped");
        {
            let mut running = self
                .stopper
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if running.stopped {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::other("stopped"));
            }
            running.child = Some(child);
        }
        let mut process = Process {
            input: BufWriter::new(input),
            output: BufReader::new(output),
            answered: false,
        };
        protocol::write_document(&mut process.input, &self.document)?;
        let loaded = protocol::read_loaded(&mut process.output)?;
        Ok((process, loaded))
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.stopper.stop();
        self.stopper.end();
    }
}

/// Anonymous shared memory for the pixels, closed on exec: the renderer
/// gets it at [`protocol::SHM_FD`] alone, and no other process harmonium
/// starts sees it.
fn shared_memory() -> io::Result<File> {
    // Sparse: only the pages a render touches take memory.
    crate::platform::shared_memory(c"harmonium-pdf", protocol::SHM_BYTES as u64)
}

/// `harmonium-pdf`, installed beside the app. Tests run from somewhere
/// under the directory cargo puts it in.
fn renderer_path() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let beside = exe.with_file_name("harmonium-pdf");
    if cfg!(test) && !beside.exists() {
        if let Some(found) = exe
            .ancestors()
            .skip(1)
            .take(5)
            .map(|dir| dir.join("harmonium-pdf"))
            .find(|path| path.is_file())
        {
            return Ok(found);
        }
    }
    Ok(beside)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A PDF of `pages`, each `(width, height, content stream)`, plus extra
    /// objects numbered after them.
    pub(crate) fn pdf(pages: &[(u32, u32, &[u8])], extra: &[&[u8]], resources: &[u8]) -> Vec<u8> {
        let n = pages.len();
        let mut objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            format!(
                "<< /Type /Pages /Kids [{}] /Count {n} >>",
                (0..n)
                    .map(|i| format!("{} 0 R", 3 + 2 * i))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
            .into_bytes(),
        ];
        for (i, (width, height, content)) in pages.iter().enumerate() {
            let mut page = format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Contents {} 0 R /Resources << ",
                4 + 2 * i
            )
            .into_bytes();
            page.extend_from_slice(resources);
            page.extend_from_slice(
                b" /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >> >>",
            );
            objects.push(page);
            let mut stream = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
            stream.extend_from_slice(content);
            stream.extend_from_slice(b"\nendstream");
            objects.push(stream);
        }
        objects.extend(extra.iter().map(|object| object.to_vec()));
        let mut out = b"%PDF-1.7\n".to_vec();
        for (i, object) in objects.iter().enumerate() {
            out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            out.extend_from_slice(object);
            out.extend_from_slice(b"\nendobj\n");
        }
        out.extend_from_slice(b"trailer << /Root 1 0 R >>\n%%EOF\n");
        out
    }

    const TEXT: &[u8] = b"BT /F1 24 Tf 20 40 Td (Hello) Tj ET";

    fn request(page: u32, width: u32, height: u32) -> Request {
        Request {
            page,
            width,
            height,
        }
    }

    #[test]
    fn pages_come_back_as_pixels() {
        let (mut renderer, sizes) =
            Renderer::open(pdf(&[(200, 100, TEXT), (50, 50, b"")], &[], b"")).unwrap();
        assert_eq!(sizes, [(200., 100.), (50., 50.)]);
        let pixels = renderer.render(request(0, 400, 200)).unwrap();
        assert_eq!(pixels.len(), 400 * 200 * 4);
        // White paper, the text drawn on it somewhere.
        assert_eq!(&pixels[..4], &[255, 255, 255, 255]);
        assert!(pixels.as_chunks::<4>().0.iter().any(|pixel| pixel[0] < 128));
        // Again, at another size, from the same process.
        assert_eq!(
            renderer.render(request(0, 100, 50)).unwrap().len(),
            100 * 50 * 4
        );
        assert_eq!(renderer.restarts, 0);
        assert_eq!(renderer.render(request(5, 10, 10)), Err(RenderError::Page));
    }

    #[test]
    fn documents_that_are_not_shown_say_why() {
        let error = Renderer::open(b"%PDF-1.4\nnothing here".to_vec())
            .err()
            .unwrap();
        assert_eq!(error, "not a readable PDF");
        let many: Vec<(u32, u32, &[u8])> = vec![(10, 10, b""); protocol::MAX_PAGES + 1];
        let error = Renderer::open(pdf(&many, &[], b"")).err().unwrap();
        assert!(error.contains("too many pages"), "{error}");
    }

    /// An image claiming a terabyte of pixels aborts the renderer; the app
    /// carries on, and so do the document's other pages.
    #[test]
    fn a_page_that_kills_the_renderer_is_only_that_page() {
        let image = b"<< /Type /XObject /Subtype /Image /Width 1000000 /Height 1000000 \
            /ColorSpace /DeviceGray /BitsPerComponent 1 /Length 4 >>\nstream\n\0\0\0\0\nendstream";
        let draw: &[u8] = b"q 100 0 0 100 0 0 cm /Im1 Do Q";
        let resources = b"/XObject << /Im1 7 0 R >>";
        let document = pdf(&[(100, 100, TEXT), (100, 100, draw)], &[image], resources);
        let (mut renderer, _) = Renderer::open(document).unwrap();
        renderer.render(request(0, 100, 100)).unwrap();
        // Dies on a renderer that had rendered before: retried on a fresh
        // one, which dies too.
        assert_eq!(
            renderer.render(request(1, 100, 100)),
            Err(RenderError::Page)
        );
        assert_eq!(renderer.restarts, 1);
        // The next page gets a new renderer.
        renderer.render(request(0, 100, 100)).unwrap();
        assert_eq!(renderer.restarts, 2);
    }

    #[test]
    fn a_renderer_that_keeps_dying_is_given_up_on() {
        let image = b"<< /Type /XObject /Subtype /Image /Width 1000000 /Height 1000000 \
            /ColorSpace /DeviceGray /BitsPerComponent 1 /Length 4 >>\nstream\n\0\0\0\0\nendstream";
        let draw: &[u8] = b"q 100 0 0 100 0 0 cm /Im1 Do Q";
        let document = pdf(&[(100, 100, draw)], &[image], b"/XObject << /Im1 5 0 R >>");
        let (mut renderer, _) = Renderer::open(document).unwrap();
        for _ in 0..RESTARTS + 1 {
            assert_eq!(
                renderer.render(request(0, 100, 100)),
                Err(RenderError::Page)
            );
        }
        assert_eq!(
            renderer.render(request(0, 100, 100)),
            Err(RenderError::Stopped)
        );
    }

    #[test]
    fn a_stopped_renderer_renders_nothing() {
        let (mut renderer, _) = Renderer::open(pdf(&[(100, 100, TEXT)], &[], b"")).unwrap();
        renderer.stopper().stop();
        assert_eq!(
            renderer.render(request(0, 10, 10)),
            Err(RenderError::Stopped)
        );
    }

    /// The words are found where they are drawn, and a second search reads
    /// the text the renderer kept rather than the document again.
    #[test]
    fn a_search_answers_with_boxes_on_the_page() {
        // Two lines, one at the bottom of the page and one above it, on a
        // second page as well.
        let lines: &[u8] = b"BT /F1 24 Tf 20 40 Td (Hello) Tj 0 30 Td (HELLO again) Tj ET";
        let document = pdf(&[(200, 100, TEXT), (200, 100, lines)], &[], b"");
        let (mut renderer, _) = Renderer::open(document).unwrap();

        let (hits, more) = renderer.search("hello").unwrap();
        assert!(!more);
        assert_eq!(
            hits.iter().map(|hit| hit.page).collect::<Vec<_>>(),
            [0, 1, 1]
        );
        for hit in &hits {
            let [x0, y0, x1, y1] = hit.rect;
            // Drawn at 20 40 and 20 70 in PDF points, 24pt high, in a space
            // measured from the top of the page.
            assert!((19. ..=22.).contains(&x0), "x0 {x0}");
            assert!(x1 > x0 && x1 <= 200., "x1 {x1}");
            assert!(y0 >= 0. && y1 <= 100., "y {y0}..{y1}");
            assert!(y1 - y0 > 5. && y1 - y0 < 40., "height {}", y1 - y0);
        }
        // The two lines of the second page are two boxes, not one tall one:
        // the line drawn higher on the page ends above the other starts.
        let (below, above) = (hits[1].rect, hits[2].rect);
        assert!(
            above[3] <= below[1] + 1.,
            "above {above:?} is not over below {below:?}"
        );

        // The same text again, and the case goes either way.
        assert_eq!(renderer.search("HELLO").unwrap().0, hits);
        assert!(renderer.search("nowhere").unwrap().0.is_empty());
        // A phrase that sits on one line is found there, though it is drawn
        // as several glyphs, and its box grows to cover them all.
        let (again, _) = renderer.search("hello again").unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].page, 1);
        let word = hits[2].rect;
        let [x0, y0, x1, y1] = again[0].rect;
        assert_eq!([x0, y0], [word[0], word[1]]);
        // Further right, for the whole phrase; lower, for the "g"'s descender.
        assert!(x1 > word[2] && y1 > word[3], "{:?} vs {:?}", again[0], word);
        // And a phrase across two lines is on neither.
        assert!(renderer.search("hello hello").unwrap().0.is_empty());
    }

    #[test]
    fn a_search_says_when_it_stops_early() {
        let document = pdf(&[(200, 100, TEXT)], &[], b"");
        let (mut renderer, _) = Renderer::open(document).unwrap();
        // One letter, over a page that has it five times in one word: the cap
        // is not reached, so nothing is claimed about more.
        let (hits, more) = renderer.search("l").unwrap();
        assert_eq!(hits.len(), 2);
        assert!(!more);
        // Nothing to look for, or more than a query is refused without asking
        // the renderer.
        assert_eq!(renderer.search(""), Err(RenderError::Page));
        let long = "x".repeat(protocol::MAX_QUERY_BYTES + 1);
        assert_eq!(renderer.search(&long), Err(RenderError::Page));
    }
}
