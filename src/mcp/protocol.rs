//! The socket protocol between `harmonium-mcp` and the harmonium app.
//!
//! One `harmonium-mcp` runs per agent: the agent's `claude` spawns it as an
//! MCP server over stdio, and it connects to the app's Unix socket (the path
//! given with `--socket`). The app decides which tools the agent has and
//! answers every call to them; messages for the agent come back down the
//! same connection. `harmonium-mcp` knows nothing about any tool.
//!
//! # Framing
//!
//! Newline-delimited JSON, UTF-8, one object per line, in both directions.
//! Every object has a `type` field naming its kind.
//!
//! # Client → app
//!
//! The first line on a connection is always a hello, which says which agent
//! this connection belongs to. The token is the secret the app generated for
//! that agent when it launched it; the app drops a connection whose token
//! does not match, and it is the app — never the client — that decides who a
//! message is `from`.
//!
//! ```json
//! {"type":"hello","agent":"<agent id>","token":"<token>"}
//! ```
//!
//! `harmonium-mcp` adds `"files":true` to its hello: it reads and writes
//! files for the app, as described under [Files](#files).
//!
//! Once claude is listening for channel events, the client says so — again
//! on every later connection, right after the hello. (Claude gives no signal
//! for that moment; the client sends `ready` a fixed settle time after
//! claude's `notifications/initialized`, which in practice is well after.)
//!
//! ```json
//! {"type":"ready"}
//! ```
//!
//! The app holds messages for this agent until it has seen `ready`: claude
//! silently drops channel notifications that reach it before it listens for
//! them. (The client also buffers any message that arrives early and
//! delivers it after the handshake, so an early one is not lost either.)
//!
//! A connection that knows whether each message reached the agent — a
//! plugin inside the agent, which hands them to it itself — says so in its
//! `ready`, and then confirms every message it is sent, by its `msg_id`, with
//! an `error` when it could not deliver it. `harmonium-mcp` cannot: claude
//! answers nothing to a channel notification, and drops it unseen where an
//! organisation's policy turns channels off. An agent with both is sent its
//! messages over the one that confirms; a message a connection leaves
//! unconfirmed when it closes is sent again.
//!
//! ```json
//! {"type":"ready","confirms":true}
//! {"type":"delivered","msg_id":"m-17"}
//! {"type":"delivered","msg_id":"m-18","error":"no session"}
//! ```
//!
//! Tool calls, each with an `id` unique on this connection, `method` the
//! tool's name and `params` its arguments, left out when there are none.
//! Calls may be outstanding concurrently; the app answers each one exactly
//! once, in any order.
//!
//! ```json
//! {"type":"request","id":1,"method":"list_agents","params":{"scope":"project"}}
//! {"type":"request","id":2,"method":"list_projects"}
//! ```
//!
//! # App → client
//!
//! Right after a hello it accepts, the welcome: the server's instructions
//! and the tools it offers, which `harmonium-mcp` serves to claude as they
//! are. Sent again on every connection, and may differ from the last.
//!
//! ```json
//! {"type":"welcome","instructions":"…","tools":[{"name":"list_agents","description":"…","input_schema":{…}}]}
//! ```
//!
//! A response to each request, carrying either a `result` or an `error`
//! (a human-readable string, shown to the agent as the tool's error):
//!
//! ```json
//! {"type":"response","id":1,"result":{"agents":[…]}}
//! {"type":"response","id":4,"error":"declined by user"}
//! ```
//!
//! And, at any time, a message for this agent, which `harmonium-mcp` turns
//! into a `notifications/claude/channel` event:
//!
//! ```json
//! {"type":"message","msg_id":"m-17","from":"<agent id>","from_name":"fix-login","text":"…","reply_to":"m-12"}
//! ```
//!
//! # Files
//!
//! The app never opens a path an agent names (see [`FileArg`]). When the
//! user edits a file an agent showed, the app asks a connection that said
//! `"files":true` to read or write it, inside the agent's sandbox, with an
//! `id` unique on that connection; the client answers each exactly once:
//!
//! ```json
//! {"type":"file_request","id":1,"op":"read","path":"/work/plan.md"}
//! {"type":"file_request","id":2,"op":"write","path":"/work/plan.md","content":"<base64>","expect":"<base64>"}
//! {"type":"file_response","id":1,"outcome":"read","file":{"path":"/work/plan.md","content":"<base64>"}}
//! {"type":"file_response","id":2,"outcome":"changed","file":{…}}
//! {"type":"file_response","id":2,"outcome":"written"}
//! {"type":"file_response","id":2,"outcome":"failed","error":"…"}
//! ```
//!
//! It also names the files open for the user, all of them each time they
//! change and on every new connection; the client tells it when one of
//! them changes on disk, by whatever means:
//!
//! ```json
//! {"type":"watch","paths":["/work/plan.md"]}
//! {"type":"file_changed","path":"/work/plan.md"}
//! ```
//!
//! A write replaces the file only if it still holds `expect`, or with
//! `expect` left out, only if there is none; otherwise it answers `changed`
//! with the file as it is (none, if it is gone), so that nobody's edits are
//! overwritten unseen. What comes back is as untrusted as any [`FileArg`].
//!
//! # Timing
//!
//! `harmonium-mcp` gives up on a response after [`REQUEST_TIMEOUT`], or
//! [`USER_TIMEOUT`] for a tool that [waits on the user](Tool::waits_on_user).
//! If the connection drops, outstanding requests fail and `harmonium-mcp`
//! reconnects (sending a fresh hello) with backoff.
//!
//! A tool's [`file_params`](Tool::file_params) arrive as [`FileArg`]s, not as
//! the paths the agent gave: `harmonium-mcp` reads the files.
//!
//! Self-contained — serde, serde_json and std only — so that both sides
//! compile this one file: the app as part of `mcp`, `harmonium-mcp` with
//! `#[path = "../../mcp/protocol.rs"] mod protocol;`.

// Each side uses its own half.
#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

/// How long an ordinary request may take before the tool reports a timeout.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a request that may wait on a person to confirm it can take.
pub const USER_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// A line sent by `harmonium-mcp` to the app.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    /// First line on every connection.
    Hello {
        agent: String,
        token: String,
        /// Answers [`AppMessage::FileRequest`]s.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        files: bool,
    },
    /// Messages may be pushed now: claude has finished the MCP handshake.
    Ready {
        /// Each message sent will be answered with a
        /// [`ClientMessage::Delivered`].
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        confirms: bool,
    },
    /// The message `msg_id` reached the agent, or with `error`, did not.
    Delivered {
        msg_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// A tool call, to be answered with a [`AppMessage::Response`] of the
    /// same `id`.
    Request {
        id: u64,
        /// The tool's name.
        method: String,
        /// Its arguments, an object; absent when there are none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<Value>,
    },
    /// A file [watched](AppMessage::Watch) changed on disk, or came or went.
    FileChanged { path: String },
    /// The answer to the [`AppMessage::FileRequest`] of the same `id`.
    FileResponse {
        id: u64,
        #[serde(flatten)]
        outcome: FileOutcome,
    },
}

/// What a client did with a [`FileOp`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum FileOutcome {
    /// A read's answer.
    Read { file: FileArg },
    /// A write's answer: the file holds the content now.
    Written,
    /// A write's answer: the file did not hold what was expected and was
    /// left alone. What it holds now; `None` when there is no file.
    Changed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<FileArg>,
    },
    /// Why it could not be done, for the user.
    Failed { error: String },
}

/// What the app asks a client to do with a file, in the agent's sandbox.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FileOp {
    /// The file as it is now.
    Read {
        /// Absolute, as a [`FileArg`] gave it.
        path: String,
    },
    /// Replace the file with `content`, if it holds `expect`.
    Write {
        /// Absolute, as a [`FileArg`] gave it.
        path: String,
        /// The new bytes, base64 as in a [`FileArg`].
        content: String,
        /// What the file must hold for it to be replaced, base64; `None`:
        /// there must be no file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<String>,
    },
}

/// A tool as the app offers it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Tool {
    pub name: String,
    pub description: String,
    /// JSON schema of its arguments, an object.
    pub input_schema: Value,
    /// It may wait on the user, so it gets [`USER_TIMEOUT`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waits_on_user: bool,
    /// Arguments that name a file, as a string. `harmonium-mcp` reads each
    /// such file itself and sends a [`FileArg`] in the string's place; see
    /// [`FileArg`] for why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_params: Vec<String>,
}

/// The largest file `harmonium-mcp` sends as a [`FileArg`].
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// A file an agent named in one of a tool's [`Tool::file_params`], as
/// `harmonium-mcp` read it.
///
/// **The app never opens a path an agent gives it.** It runs outside the
/// agent's sandbox, with the user's full access, and would read whatever the
/// path means *there*: files the sandbox hides from the agent, or other files
/// at the same path. `harmonium-mcp` runs inside the sandbox — claude spawns
/// it — so reading the file there gives the app exactly what the agent could
/// read anyway, and no more.
///
/// The agent can also reach the socket with its own token and send any
/// bytes it likes, so the app treats `content` as untrusted input and `path`
/// as a label to show, never as something to open.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct FileArg {
    /// Absolute and symlinks resolved, as the agent's sandbox sees it.
    pub path: String,
    /// The bytes, base64 (standard alphabet, padded).
    pub content: String,
}

impl Tool {
    /// How long to wait for a call's response.
    pub fn timeout(&self) -> Duration {
        if self.waits_on_user {
            USER_TIMEOUT
        } else {
            REQUEST_TIMEOUT
        }
    }
}

/// A line sent by the app to `harmonium-mcp`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppMessage {
    /// What the server is: sent once a hello is accepted.
    Welcome(Welcome),
    /// Answer to the request with the same `id`: exactly one of `result` and
    /// `error` is set.
    Response {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// A message for this agent.
    Message(ChannelMessage),
    /// Read or write a file, for a client whose hello said `files`; to be
    /// answered with a [`ClientMessage::FileResponse`] of the same `id`.
    FileRequest {
        id: u64,
        #[serde(flatten)]
        op: FileOp,
    },
    /// The files to say [`ClientMessage::FileChanged`] for, from now on:
    /// all of them, replacing those named before.
    Watch { paths: Vec<String> },
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Welcome {
    /// The MCP server's instructions to the model.
    pub instructions: String,
    pub tools: Vec<Tool>,
}

/// A message delivered to this agent. Every field but `text` becomes an
/// attribute of the `<channel>` tag claude shows the model.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ChannelMessage {
    pub msg_id: String,
    /// Who it is from — set by the app, never taken from the sender.
    pub from: String,
    /// Sender display name.
    pub from_name: String,
    pub text: String,
    /// The `msg_id` this message answers, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// The recipient's own display name — what others call it, which an
    /// agent has no other way of knowing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_name: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn wire<T: Serialize>(value: &T) -> Value {
        serde_json::to_value(value).unwrap()
    }

    #[test]
    fn client_lines_have_the_documented_shape() {
        let hello = ClientMessage::Hello {
            agent: "a1".into(),
            token: "t".into(),
            files: false,
        };
        assert_eq!(
            wire(&hello),
            json!({"type": "hello", "agent": "a1", "token": "t"})
        );
        let files: ClientMessage =
            serde_json::from_str(r#"{"type":"hello","agent":"a1","token":"t","files":true}"#)
                .unwrap();
        assert!(matches!(files, ClientMessage::Hello { files: true, .. }));
        let ready = ClientMessage::Ready { confirms: false };
        assert_eq!(wire(&ready), json!({"type": "ready"}));
        let parsed: ClientMessage = serde_json::from_str(r#"{"type":"ready"}"#).unwrap();
        assert_eq!(parsed, ready);
        let confirming: ClientMessage =
            serde_json::from_str(r#"{"type":"ready","confirms":true}"#).unwrap();
        assert_eq!(confirming, ClientMessage::Ready { confirms: true });
        let failed: ClientMessage =
            serde_json::from_str(r#"{"type":"delivered","msg_id":"m1","error":"no"}"#).unwrap();
        assert_eq!(
            failed,
            ClientMessage::Delivered {
                msg_id: "m1".into(),
                error: Some("no".into())
            }
        );
        let list = ClientMessage::Request {
            id: 1,
            method: "list_agents".into(),
            params: Some(json!({"scope": "all"})),
        };
        assert_eq!(
            wire(&list),
            json!({"type": "request", "id": 1, "method": "list_agents", "params": {"scope": "all"}})
        );
        let bare = ClientMessage::Request {
            id: 2,
            method: "list_projects".into(),
            params: None,
        };
        assert_eq!(
            wire(&bare),
            json!({"type": "request", "id": 2, "method": "list_projects"})
        );
        let parsed: ClientMessage =
            serde_json::from_str(r#"{"type":"request","id":2,"method":"list_projects"}"#).unwrap();
        assert_eq!(parsed, bare);
    }

    #[test]
    fn file_lines_have_the_documented_shape() {
        let write = AppMessage::FileRequest {
            id: 2,
            op: FileOp::Write {
                path: "/w/a.md".into(),
                content: "bmV3".into(),
                expect: Some("b2xk".into()),
            },
        };
        let line = json!({"type": "file_request", "id": 2, "op": "write",
            "path": "/w/a.md", "content": "bmV3", "expect": "b2xk"});
        assert_eq!(wire(&write), line);
        assert_eq!(serde_json::from_value::<AppMessage>(line).unwrap(), write);
        let read = AppMessage::FileRequest {
            id: 1,
            op: FileOp::Read {
                path: "/w/a.md".into(),
            },
        };
        assert_eq!(
            wire(&read),
            json!({"type": "file_request", "id": 1, "op": "read", "path": "/w/a.md"})
        );
        let file = FileArg {
            path: "/w/a.md".into(),
            content: "eA==".into(),
        };
        for (outcome, line) in [
            (
                FileOutcome::Read { file: file.clone() },
                json!({"type": "file_response", "id": 1, "outcome": "read",
                    "file": {"path": "/w/a.md", "content": "eA=="}}),
            ),
            (
                FileOutcome::Written,
                json!({"type": "file_response", "id": 1, "outcome": "written"}),
            ),
            (
                FileOutcome::Changed { file: None },
                json!({"type": "file_response", "id": 1, "outcome": "changed"}),
            ),
            (
                FileOutcome::Failed { error: "no".into() },
                json!({"type": "file_response", "id": 1, "outcome": "failed", "error": "no"}),
            ),
        ] {
            let response = ClientMessage::FileResponse { id: 1, outcome };
            assert_eq!(wire(&response), line);
            assert_eq!(
                serde_json::from_value::<ClientMessage>(line).unwrap(),
                response
            );
        }
    }

    #[test]
    fn watch_lines_have_the_documented_shape() {
        let watch = AppMessage::Watch {
            paths: vec!["/w/a.md".into()],
        };
        assert_eq!(wire(&watch), json!({"type": "watch", "paths": ["/w/a.md"]}));
        let changed = ClientMessage::FileChanged {
            path: "/w/a.md".into(),
        };
        assert_eq!(
            wire(&changed),
            json!({"type": "file_changed", "path": "/w/a.md"})
        );
    }

    #[test]
    fn app_lines_parse() {
        let welcome: AppMessage = serde_json::from_str(
            r#"{"type":"welcome","instructions":"hi","tools":[{"name":"t","description":"d","input_schema":{"type":"object"}},{"name":"u","description":"d","input_schema":{},"waits_on_user":true}]}"#,
        )
        .unwrap();
        let AppMessage::Welcome(welcome) = welcome else {
            panic!("not a welcome");
        };
        assert_eq!(welcome.tools[0].timeout(), REQUEST_TIMEOUT);
        assert_eq!(welcome.tools[1].timeout(), USER_TIMEOUT);
        let ok: AppMessage =
            serde_json::from_str(r#"{"type":"response","id":7,"result":{"msg_id":"m1"}}"#).unwrap();
        assert_eq!(
            ok,
            AppMessage::Response {
                id: 7,
                result: Some(json!({"msg_id": "m1"})),
                error: None
            }
        );
        let msg: AppMessage = serde_json::from_str(
            r#"{"type":"message","msg_id":"m2","from":"a","from_name":"A","text":"hi"}"#,
        )
        .unwrap();
        assert!(matches!(
            msg,
            AppMessage::Message(ChannelMessage { reply_to: None, .. })
        ));
    }
}
