//! The app's end of the socket `harmonium-mcp` connects to. Plain threads:
//! one accepting, and per connection one reading and one writing, so a peer
//! that stops reading can never block the UI.

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::mpsc;

use futures::channel::mpsc::{unbounded, UnboundedReceiver, UnboundedSender};

use super::protocol::{AppMessage, ClientMessage};
use crate::log;

pub type ConnId = u64;

pub enum ServerEvent {
    Connected { conn: ConnId, writer: mpsc::Sender<AppMessage> },
    Received { conn: ConnId, message: ClientMessage },
    Closed { conn: ConnId },
}

/// `sun_path` is 108 bytes, terminator included.
const MAX_SOCKET_PATH: usize = 107;

/// Listen on `path`, replacing a socket a previous run left behind — the
/// session lock already guarantees no other harmonium is using it.
pub fn listen(path: &Path) -> anyhow::Result<UnboundedReceiver<ServerEvent>> {
    let length = path.as_os_str().len();
    anyhow::ensure!(
        length <= MAX_SOCKET_PATH,
        "socket path {} is {length} bytes, more than a Unix socket allows",
        path.display()
    );
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    let (events, receiver) = unbounded();
    std::thread::Builder::new()
        .name("collab-accept".into())
        .spawn(move || accept(listener, events))?;
    Ok(receiver)
}

fn accept(listener: UnixListener, events: UnboundedSender<ServerEvent>) {
    for (conn, stream) in (1..).zip(listener.incoming()) {
        match stream {
            Ok(stream) => {
                if let Err(error) = serve(conn, stream, events.clone()) {
                    log::error(format!("collaboration: connection {conn}: {error}"));
                }
            }
            Err(error) => log::error(format!("collaboration: accept failed: {error}")),
        }
        if events.is_closed() {
            return;
        }
    }
}

fn serve(conn: ConnId, stream: UnixStream, events: UnboundedSender<ServerEvent>) -> std::io::Result<()> {
    let mut write_half = stream.try_clone()?;
    let (writer, outgoing) = mpsc::channel::<AppMessage>();
    std::thread::Builder::new()
        .name(format!("collab-write-{conn}"))
        .spawn(move || {
            // Ends when the app drops the sender or the peer goes away.
            for message in outgoing {
                let Ok(mut line) = serde_json::to_string(&message) else {
                    continue;
                };
                line.push('\n');
                if write_half.write_all(line.as_bytes()).is_err() {
                    return;
                }
            }
        })?;
    let _ = events.unbounded_send(ServerEvent::Connected { conn, writer });
    std::thread::Builder::new()
        .name(format!("collab-read-{conn}"))
        .spawn(move || {
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<ClientMessage>(&line) {
                    Ok(message) => {
                        let _ = events.unbounded_send(ServerEvent::Received { conn, message });
                    }
                    Err(error) => log::error(format!(
                        "collaboration: connection {conn}: unreadable line ({error}): {line}"
                    )),
                }
            }
            let _ = events.unbounded_send(ServerEvent::Closed { conn });
        })?;
    Ok(())
}
