//! The connection to the app: hello, request/response matching, pushed
//! messages, and reconnecting when the app is not (or no longer) there.
//!
//! The MCP server must come up whether or not the app is reachable — claude
//! marks a server that fails to start as failed and never retries it — so the
//! connection lives in a background task that keeps trying, and tool calls
//! made while it is down fail with an error the agent can read.

use crate::files;
use crate::protocol::{AppMessage, ChannelMessage, ClientMessage, Welcome};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot, watch};

/// First retry delay after a failed connect; doubles up to [`MAX_BACKOFF`].
const MIN_BACKOFF: Duration = Duration::from_millis(200);
const MAX_BACKOFF: Duration = Duration::from_secs(5);

/// How long a tool call — or claude asking what the server is — waits for a
/// connection that is not up yet, so one made right after startup does not
/// fail on the first connect still running.
pub const CONNECT_GRACE: Duration = Duration::from_secs(2);

/// How often the files the app has open are looked at for changes.
const WATCH_EVERY: Duration = Duration::from_secs(1);

type Reply = Result<Value, String>;

#[derive(Clone)]
pub struct Bridge {
    inner: Arc<Inner>,
}

struct Inner {
    socket: PathBuf,
    next_id: AtomicU64,
    /// Lines to write to the current connection; `None` while disconnected.
    writer: Mutex<Option<mpsc::UnboundedSender<String>>>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Reply>>>,
    connected: watch::Sender<bool>,
    /// Claude has finished the MCP handshake; each connection says so.
    ready: watch::Sender<bool>,
    /// What the app last said the server is. Kept over a lost connection:
    /// the tools are still the app's, they just fail until it is back.
    welcome: watch::Sender<Option<Welcome>>,
}

impl Bridge {
    /// Start connecting to `socket` in the background. Messages the app
    /// pushes for this agent come out of the returned receiver.
    pub fn start(
        socket: PathBuf,
        agent: String,
        token: String,
    ) -> (Bridge, mpsc::UnboundedReceiver<ChannelMessage>) {
        let (inbox_tx, inbox_rx) = mpsc::unbounded_channel();
        let bridge = Bridge {
            inner: Arc::new(Inner {
                socket,
                next_id: AtomicU64::new(1),
                writer: Mutex::new(None),
                pending: Mutex::new(HashMap::new()),
                connected: watch::channel(false).0,
                ready: watch::channel(false).0,
                welcome: watch::channel(None).0,
            }),
        };
        let hello = serde_json::to_string(&ClientMessage::Hello {
            agent,
            token,
            files: true,
        })
        .expect("hello serializes");
        tokio::spawn(bridge.clone().run(hello, inbox_tx));
        (bridge, inbox_rx)
    }

    /// What the app says the server is, waiting [`CONNECT_GRACE`] for it
    /// if it has not said yet.
    pub async fn welcome(&self) -> Option<Welcome> {
        let mut welcome = self.inner.welcome.subscribe();
        let _ = tokio::time::timeout(CONNECT_GRACE, welcome.wait_for(Option::is_some)).await;
        let current = welcome.borrow().clone();
        current
    }

    /// Changes every time the app welcomes this client.
    pub fn welcomes(&self) -> watch::Receiver<Option<Welcome>> {
        self.inner.welcome.subscribe()
    }

    /// Call the tool `method` and wait for the app's answer, at most
    /// `timeout`. `Err` carries a message meant for the agent: the app's own
    /// error, or why it could not be asked.
    pub async fn request(&self, method: &str, params: Option<Value>, timeout: Duration) -> Reply {
        let writer = self.writer().await.ok_or_else(|| {
            format!(
                "harmonium is not reachable (no connection to {}); \
                 the app may not be running — try again later",
                self.inner.socket.display()
            )
        })?;

        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let request = ClientMessage::Request {
            id,
            method: method.to_string(),
            params,
        };
        let line = serde_json::to_string(&request)
            .map_err(|e| format!("could not encode the request: {e}"))?;
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().unwrap().insert(id, tx);
        if writer.send(line).is_err() {
            self.inner.pending.lock().unwrap().remove(&id);
            return Err("the connection to harmonium closed".into());
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => Err("the connection to harmonium closed before it answered".into()),
            Err(_) => {
                self.inner.pending.lock().unwrap().remove(&id);
                Err(format!(
                    "harmonium did not answer {method} within {}s",
                    timeout.as_secs()
                ))
            }
        }
    }

    /// Tell the app (now, and on every later connection) that claude is
    /// listening for channel messages.
    pub fn mark_ready(&self) {
        self.inner.ready.send_replace(true);
    }

    /// The current connection's writer, waiting briefly for one to come up.
    async fn writer(&self) -> Option<mpsc::UnboundedSender<String>> {
        let mut connected = self.inner.connected.subscribe();
        let _ = tokio::time::timeout(CONNECT_GRACE, connected.wait_for(|up| *up)).await;
        self.inner.writer.lock().unwrap().clone()
    }

    async fn run(self, hello: String, inbox: mpsc::UnboundedSender<ChannelMessage>) {
        let mut backoff = MIN_BACKOFF;
        let mut reported = false;
        loop {
            match UnixStream::connect(&self.inner.socket).await {
                Ok(stream) => {
                    eprintln!(
                        "harmonium-mcp: connected to {}",
                        self.inner.socket.display()
                    );
                    backoff = MIN_BACKOFF;
                    reported = false;
                    self.serve(stream, &hello, &inbox).await;
                    eprintln!("harmonium-mcp: connection to harmonium lost; reconnecting");
                }
                Err(e) => {
                    // Once per outage, not once per retry: stderr ends up in
                    // claude's MCP log.
                    if !reported {
                        eprintln!(
                            "harmonium-mcp: cannot connect to {}: {e}; retrying",
                            self.inner.socket.display()
                        );
                        reported = true;
                    }
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    /// Run one connection until it closes.
    async fn serve(
        &self,
        stream: UnixStream,
        hello: &str,
        inbox: &mpsc::UnboundedSender<ChannelMessage>,
    ) {
        let (read, mut write) = stream.into_split();
        if write
            .write_all(format!("{hello}\n").as_bytes())
            .await
            .is_err()
        {
            return;
        }

        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let answers = tx.clone();
        let changes = tx.clone();
        // The files the app has open, for this connection: it names them
        // again on the next.
        let watched = Arc::new(Mutex::new(files::Watched::default()));
        let looked_at = watched.clone();
        *self.inner.writer.lock().unwrap() = Some(tx);
        self.inner.connected.send_replace(true);

        let ready_line = serde_json::to_string(&ClientMessage::Ready { confirms: false })
            .expect("ready serializes");
        let mut ready = self.inner.ready.subscribe();
        let writing = async {
            let mut told_ready = false;
            loop {
                let line = tokio::select! {
                    _ = ready.wait_for(|ready| *ready), if !told_ready => {
                        told_ready = true;
                        ready_line.clone()
                    }
                    line = rx.recv() => match line {
                        Some(line) => line,
                        None => break,
                    },
                };
                if write
                    .write_all(format!("{line}\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        };
        let reading = async {
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<AppMessage>(&line) {
                    Ok(AppMessage::Response { id, result, error }) => {
                        let reply = match (error, result) {
                            (Some(error), _) => Err(error),
                            (None, result) => Ok(result.unwrap_or(Value::Null)),
                        };
                        if let Some(waiter) = self.inner.pending.lock().unwrap().remove(&id) {
                            let _ = waiter.send(reply);
                        }
                    }
                    Ok(AppMessage::Welcome(welcome)) => {
                        self.inner.welcome.send_replace(Some(welcome));
                    }
                    Ok(AppMessage::Message(message)) => {
                        let _ = inbox.send(message);
                    }
                    Ok(AppMessage::Watch { paths }) => {
                        looked_at.lock().unwrap().set(paths);
                    }
                    Ok(AppMessage::FileRequest { id, op }) => {
                        // Off this loop: a file on a slow disk must not hold
                        // up the answers to tool calls.
                        let answers = answers.clone();
                        tokio::spawn(async move {
                            let outcome = tokio::task::spawn_blocking(move || files::serve(op))
                                .await
                                .unwrap_or_else(|error| crate::protocol::FileOutcome::Failed {
                                    error: format!("harmonium-mcp failed: {error}"),
                                });
                            let response = ClientMessage::FileResponse { id, outcome };
                            if let Ok(line) = serde_json::to_string(&response) {
                                let _ = answers.send(line);
                            }
                        });
                    }
                    Err(e) => eprintln!("harmonium-mcp: ignoring unreadable line from app: {e}"),
                }
            }
        };
        let watching = async {
            let mut every = tokio::time::interval(WATCH_EVERY);
            loop {
                every.tick().await;
                let watched = watched.clone();
                let changed =
                    tokio::task::spawn_blocking(move || watched.lock().unwrap().changed())
                        .await
                        .unwrap_or_default();
                for path in changed {
                    let line = serde_json::to_string(&ClientMessage::FileChanged { path })
                        .expect("serializes");
                    if changes.send(line).is_err() {
                        return;
                    }
                }
            }
        };
        tokio::select! {
            _ = writing => {}
            _ = reading => {}
            _ = watching => {}
        }

        self.inner.connected.send_replace(false);
        *self.inner.writer.lock().unwrap() = None;
        // Whatever was in flight will not be answered on a new connection.
        for (_, waiter) in self.inner.pending.lock().unwrap().drain() {
            let _ = waiter.send(Err(
                "the connection to harmonium closed before it answered".into()
            ));
        }
    }
}
