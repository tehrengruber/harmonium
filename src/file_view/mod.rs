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
//!   so they are checked by what they are, never by name or claim, and
//!   anything not known to be inert is refused.
//! - **Only what is nothing but pixels is shown**: the plain image formats
//!   in [`check`], and PDFs, which [`pdf`] has rendered to pixels in a
//!   process of their own, so that nothing of the document but its look
//!   reaches the app, and nothing it does to the renderer reaches it either. Nothing that
//!   can run, load other files or reach the network — no SVG, HTML — and no
//!   text, which may be a secret the user ends up pasting somewhere. A new
//!   kind needs the same argument.
//! - **Bounded**: an image's size and dimensions are capped before it is
//!   decoded. A PDF's renderer runs under limits on its memory and CPU time,
//!   and the pixels it sends back are capped a page.
//!   Known gap: the cap is per frame, and gpui decodes every frame of an
//!   animated GIF or WebP up front, so one with many large frames can still
//!   take a lot of memory. Closing it means decoding here with a pixel
//!   budget and handing gpui the result.
//!
//! What is shown is the bytes that were checked; later changes to the file
//! do not reach the tab.

use std::cell::RefCell;
use std::collections::HashSet;
use std::io::Cursor;
use std::rc::Rc;
use std::sync::Arc;

use base64::Engine as _;
use gpui::{App, AppContext as _, Image, ImageFormat, Window};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::extension::{Extension, Host, WorkspaceEvent};
use crate::mcp::protocol::{FileArg, Tool, MAX_FILE_BYTES};
use crate::mcp::{self, Call, Mcp};
use crate::state::AgentId;

mod image_view;
mod pdf;
mod pdf_protocol;

use image_view::ImageView;
use pdf::PdfView;

const INSTRUCTIONS: &str = "\
show_file shows the user a file in a new harmonium tab beside your session, \
for something worth seeing rather than reading about: a screenshot, a rendered plot, a PDF. \
Only images (PNG, JPEG, GIF, WebP, BMP) and PDFs are shown; anything else is refused. \
It answers with the tab's id: pass that as tab to show a new version in the same tab \
instead of opening another.";

/// Larger images are refused: decoded, they would take a lot of memory, and
/// may exceed what the GPU takes as one texture.
const MAX_SIDE: u32 = 8192;

pub fn install(host: &Host, mcp: &Mcp, cx: &mut App) {
    let owned = Rc::new(RefCell::new(HashSet::new()));
    let forgets = owned.clone();
    host.subscribe(cx, move |event, _| {
        if let WorkspaceEvent::AgentRemoved { agent } = event {
            forgets
                .borrow_mut()
                .retain(|(owner, _): &(AgentId, String)| owner != agent);
        }
    })
    .detach();
    mcp.register(
        Rc::new(FileTools {
            host: host.clone(),
            mcp: mcp.clone(),
            owned,
        }),
        cx,
    );
    host.register_extension(FileView, cx);
}

/// Nothing to add to harmonium but the tabs the tool opens.
struct FileView;

impl Extension for FileView {}

struct FileTools {
    host: Host,
    mcp: Mcp,
    /// The tabs `show_file` opened, by agent and tab id: the only ones it
    /// replaces. Some may have been closed since.
    owned: Rc<RefCell<HashSet<(AgentId, String)>>>,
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
    /// An image's, in pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    height: Option<u32>,
    /// A PDF's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pages: Option<usize>,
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
        let (host, mcp, owned) = (self.host.clone(), self.mcp.clone(), self.owned.clone());
        let tab = params.tab;
        let not_yours = |tab: &str| {
            format!(
                "there is no tab {tab} of yours from show_file: the user may have closed it. \
                 Leave out tab to open a new one."
            )
        };
        if let Some(tab) = &tab {
            if !owned.borrow().contains(&(caller.id.clone(), tab.clone())) {
                return self.mcp.answer::<()>(reply, Err(not_yours(tab)), cx);
            }
        }
        // Off the UI thread: an image is checked whole, and a PDF's renderer
        // started on it.
        let checked = cx.background_spawn(async move { load(params.path) });
        window
            .spawn(cx, async move |cx| {
                let result = match checked.await {
                    Ok(shown) => cx
                        .update(|window, cx| {
                            let title = shown
                                .path
                                .rsplit('/')
                                .find(|part| !part.is_empty())
                                .unwrap_or(&shown.path)
                                .to_string();
                            let path = shown.path.clone();
                            let (format, width, height, pages, view) = match shown.content {
                                Content::Image {
                                    image,
                                    width,
                                    height,
                                } => {
                                    let format = image.format.extension();
                                    let size = (width, height);
                                    let view = cx.new(|_| ImageView::new(path, image, size));
                                    (format, Some(width), Some(height), None, view.into())
                                }
                                Content::Pdf(document) => {
                                    let count = document.pages();
                                    let view =
                                        cx.new(|cx| PdfView::new(path, document, window, cx));
                                    ("pdf", None, None, Some(count), view.into())
                                }
                            };
                            let shown_in = match tab {
                                Some(tab) => {
                                    if host.replace_tab(
                                        &caller.id,
                                        &tab,
                                        title.into(),
                                        view,
                                        window,
                                        cx,
                                    ) {
                                        Ok(tab)
                                    } else {
                                        // Closed by the user: gone for good.
                                        owned
                                            .borrow_mut()
                                            .remove(&(caller.id.clone(), tab.clone()));
                                        Err(not_yours(&tab))
                                    }
                                }
                                None => host
                                    .open_tab(&caller.id, title.into(), view, window, cx)
                                    .inspect(|tab| {
                                        owned.borrow_mut().insert((caller.id.clone(), tab.clone()));
                                    })
                                    .ok_or_else(|| {
                                        "harmonium no longer has you as an agent".into()
                                    }),
                            };
                            shown_in.map(|tab| ShowFileResult {
                                tab,
                                shown: shown.path,
                                format,
                                width,
                                height,
                                pages,
                            })
                        })
                        .unwrap_or_else(|_| Err("harmonium is closing".into())),
                    Err(error) => Err(error),
                };
                cx.update(|_, cx| mcp.answer(reply, result, cx)).ok();
            })
            .detach();
    }
}

/// `show_file`, the one tool.
fn tools() -> Vec<Tool> {
    vec![Tool {
        name: "show_file".into(),
        description: format!(
            "Show the user a file in a new tab of yours in harmonium, or in place of what \
             a tab it opened before shows, and switch your session's view to it. Only images \
             (PNG, JPEG, GIF, WebP or BMP) and PDFs are allowed, told by their content, not \
             their name; at most {} MiB, images at most {MAX_SIDE} pixels a side, PDFs at most \
             {} pages, not password-protected. Anything else is refused, and the answer says why.",
            MAX_FILE_BYTES / 1024 / 1024,
            pdf::MAX_PAGES,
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
}

/// What `file` holds, ready to show, if it is an image [`check`] lets
/// through or a PDF [`pdf::open`] can read.
fn load(file: FileArg) -> Result<Loaded, String> {
    let FileArg { path, content } = file;
    // Checked here too: the sender is the agent's, and need not have.
    if content.len() as u64 > MAX_FILE_BYTES.div_ceil(3) * 4 {
        return Err(format!(
            "{path} is larger than {} MiB",
            MAX_FILE_BYTES / 1024 / 1024
        ));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(content)
        .map_err(|error| format!("{path}: the content is not base64: {error}"))?;
    if pdf::is_pdf(&bytes) {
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

/// What `bytes` are, if they are an image safe to show: its format and size.
fn check(bytes: &[u8]) -> Result<(ImageFormat, u32, u32), String> {
    let guessed = image::guess_format(bytes).map_err(|_| "not an image or a PDF".to_string())?;
    let format = match guessed {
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
    };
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
    fn an_image_is_told_by_its_content() {
        // Named like text, still an image.
        let loaded = load(file("/work/notes.txt", PNG)).unwrap();
        let Content::Image {
            image,
            width,
            height,
        } = loaded.content
        else {
            panic!("not an image")
        };
        assert_eq!((image.format, width, height), (ImageFormat::Png, 1, 1));
        // Named like an image, still not one.
        let error = load(file("/work/secret.png", b"password=hunter2\n"))
            .err()
            .unwrap();
        assert!(error.contains("not an image"), "{error}");
        assert!(
            !error.contains("hunter2"),
            "the answer leaked the file: {error}"
        );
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
    fn the_tool_asks_for_its_file_to_be_read_in_the_sandbox() {
        let tools = tools();
        assert_eq!(tools[0].file_params, ["path"]);
    }
}
