//! The socket protocol between `harmonium-mcp` and the harmonium app.
//!
//! One `harmonium-mcp` runs per agent: the agent's `claude` spawns it as an
//! MCP server over stdio, and it connects to the app's Unix socket (the path
//! given with `--socket`). Everything the agent's tools do goes through that
//! connection, and messages from other agents come back down it.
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
//! that agent when it spawned it; the app should drop a connection whose
//! token does not match, and it is the app — never the client — that decides
//! who a message is `from`.
//!
//! ```json
//! {"type":"hello","agent":"<agent id>","token":"<token>"}
//! ```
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
//! The app should hold messages for this agent until it has seen `ready`:
//! claude silently drops channel notifications that reach it before it
//! listens for them. (The client also buffers any message that arrives early
//! and delivers it after the handshake, so an early one is not lost either.)
//!
//! Requests, each with an `id` unique on this
//! connection. Requests may be outstanding concurrently; the app answers each
//! one exactly once, in any order.
//!
//! ```json
//! {"type":"request","id":1,"method":"list_agents","params":{"scope":"project"}}
//! {"type":"request","id":2,"method":"list_projects"}
//! {"type":"request","id":3,"method":"send_message","params":{"to":"<agent id>","text":"…","reply_to":"<msg id>"}}
//! {"type":"request","id":4,"method":"spawn_agent","params":{"project":"harmonium","task":"…","workspace":"new_worktree"}}
//! ```
//!
//! `params` is present exactly when the method takes any (all but
//! `list_projects`), as an object even when all its fields are optional;
//! optional fields may be omitted or `null`. See [`Request`] for each method's params, and the
//! result types next to them for what a success carries.
//!
//! # App → client
//!
//! A response to each request, carrying either a `result` or an `error`
//! (a human-readable string, shown to the agent as the tool's error):
//!
//! ```json
//! {"type":"response","id":1,"result":{"agents":[…]}}
//! {"type":"response","id":4,"error":"declined by user"}
//! ```
//!
//! And, at any time, a message from another agent for this one, which
//! `harmonium-mcp` turns into a `notifications/claude/channel` event:
//!
//! ```json
//! {"type":"message","msg_id":"m-17","from":"<agent id>","from_name":"fix-login","text":"…","reply_to":"m-12"}
//! ```
//!
//! # Timing
//!
//! `harmonium-mcp` gives up on a response after [`REQUEST_TIMEOUT`], except
//! for `send_message` and `spawn_agent`, which may wait on the user to
//! confirm in the UI (and, for a message, on a stopped recipient being
//! started) and get [`USER_TIMEOUT`]. If the connection drops, outstanding requests
//! fail and `harmonium-mcp` reconnects (sending a fresh hello) with backoff.
//!
//! Self-contained — serde, serde_json and std only — so that both sides
//! compile this one file: the app as part of `collab`, `harmonium-mcp` with
//! `#[path = "../../collab/protocol.rs"] mod protocol;`.

// Each side uses its own half: the app builds results and reads requests,
// `harmonium-mcp` the reverse (it passes results through untouched).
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
    Hello { agent: String, token: String },
    /// Claude has finished the MCP handshake: messages may be pushed now.
    Ready,
    /// A tool call, to be answered with a [`AppMessage::Response`] of the
    /// same `id`.
    Request {
        id: u64,
        #[serde(flatten)]
        request: Request,
    },
}

/// What a request asks for: `method` plus its `params`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum Request {
    /// The agents this one can message. Result: [`ListAgentsResult`].
    ListAgents(ListAgentsParams),
    /// The projects harmonium manages. Result: [`ListProjectsResult`].
    ListProjects,
    /// Deliver `text` to another agent, which receives it as an
    /// [`AppMessage::Message`] with `from` set by the app to the sender.
    /// The first message from one agent to a given peer (and the first again
    /// after a configurable interval, a day by default) waits for the user
    /// to allow it, and a recipient that is not running is started first, so
    /// this can take minutes and fails with an error (e.g. `"declined by
    /// user"`) when the user refuses. Result: [`SendMessageResult`].
    SendMessage(SendMessageParams),
    /// Start a new agent on a task, as the spawn dialog does. The app asks
    /// the user to confirm first, so this can take minutes, and fails with an
    /// error (e.g. `"declined by user"`) when they refuse. The new agent gets
    /// the calling agent's command, environment and environments (which the
    /// user may change while approving), and the app records the caller as
    /// its parent. Result: [`SpawnAgentResult`].
    SpawnAgent(SpawnAgentParams),
}

impl Request {
    /// How long to wait for this request's response.
    pub fn timeout(&self) -> Duration {
        match self {
            Request::SendMessage(_) | Request::SpawnAgent(_) => USER_TIMEOUT,
            _ => REQUEST_TIMEOUT,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct ListAgentsParams {
    /// Which agents to list; [`Scope::Project`] when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Scope>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Agents in the caller's project.
    Project,
    /// Agents in every project.
    All,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SendMessageParams {
    /// Recipient agent id, as `list_agents` reports it.
    pub to: String,
    pub text: String,
    /// The `msg_id` of the message this one answers, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SpawnAgentParams {
    /// Project name, as `list_projects` reports it.
    pub project: String,
    /// Plain-language task description, as typed into the spawn dialog.
    pub task: String,
    /// Where the agent works; [`WorkspaceMode::Auto`] when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceMode>,
    /// Branch to fork the new agent's branch from, instead of the one the
    /// planner would pick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
}

/// The spawn dialog's Workspace row; same names as the app's own
/// `WorkspaceMode`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceMode {
    /// Derived from the task: a new branch, an existing one, or the checkout.
    Auto,
    /// Always a worktree on its own branch.
    NewWorktree,
    /// Always the repository's own checkout, no worktree.
    RepoRoot,
}

/// Result of `list_agents`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ListAgentsResult {
    pub agents: Vec<AgentInfo>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AgentInfo {
    /// Stable id; what `send_message` takes as `to`.
    pub id: String,
    /// Display name, as shown in the sidebar.
    pub name: String,
    /// Name of the project the agent belongs to.
    pub project: String,
    /// Branch the agent works on, if it has one of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Whether the agent's session is up: `"running"` or `"stopped"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// What a running session is doing, when the app can tell. Absent when
    /// it cannot — the session is stopped, or does not report it — which
    /// says nothing either way, and is not [`Activity::Done`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<Activity>,
    /// True for the agent making the request.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_self: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    /// In the middle of a turn.
    Working,
    /// Stopped on a question to the user or a permission prompt.
    Waiting,
    /// Finished its turn; waiting for the next prompt or message.
    Done,
}

/// Result of `list_projects`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ListProjectsResult {
    pub projects: Vec<ProjectInfo>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProjectInfo {
    /// What `spawn_agent` takes as `project`.
    pub name: String,
    /// The repository's path on disk.
    pub path: String,
    /// Branch new worktrees start from.
    pub default_branch: String,
    /// Number of agents currently in the project.
    pub agent_count: usize,
}

/// Result of `send_message`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SendMessageResult {
    /// Id the recipient sees as the message's `msg_id`.
    pub msg_id: String,
}

/// Result of `spawn_agent`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SpawnAgentResult {
    /// The new agent's id; it can be messaged right away.
    pub agent_id: String,
    pub name: String,
}

/// A line sent by the app to `harmonium-mcp`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppMessage {
    /// Answer to the request with the same `id`: exactly one of `result` and
    /// `error` is set.
    Response {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// A message from another agent for this one.
    Message(ChannelMessage),
}

/// A message delivered to this agent. Every field but `text` becomes an
/// attribute of the `<channel>` tag claude shows the model.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ChannelMessage {
    pub msg_id: String,
    /// Sender agent id — set by the app, never taken from the sender.
    pub from: String,
    /// Sender display name.
    pub from_name: String,
    pub text: String,
    /// The `msg_id` this message answers, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// The recipient's own display name — what other agents call it, which
    /// an agent has no other way of knowing.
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
    fn requests_have_the_documented_shape() {
        let hello = ClientMessage::Hello {
            agent: "a1".into(),
            token: "t".into(),
        };
        assert_eq!(
            wire(&hello),
            json!({"type": "hello", "agent": "a1", "token": "t"})
        );
        assert_eq!(wire(&ClientMessage::Ready), json!({"type": "ready"}));

        let list = ClientMessage::Request {
            id: 1,
            request: Request::ListAgents(ListAgentsParams {
                scope: Some(Scope::All),
            }),
        };
        assert_eq!(
            wire(&list),
            json!({"type": "request", "id": 1, "method": "list_agents", "params": {"scope": "all"}})
        );

        let projects = ClientMessage::Request {
            id: 2,
            request: Request::ListProjects,
        };
        assert_eq!(
            wire(&projects),
            json!({"type": "request", "id": 2, "method": "list_projects"})
        );

        let send = ClientMessage::Request {
            id: 3,
            request: Request::SendMessage(SendMessageParams {
                to: "a2".into(),
                text: "hi".into(),
                reply_to: None,
            }),
        };
        assert_eq!(
            wire(&send),
            json!({"type": "request", "id": 3, "method": "send_message", "params": {"to": "a2", "text": "hi"}})
        );

        let spawn = ClientMessage::Request {
            id: 4,
            request: Request::SpawnAgent(SpawnAgentParams {
                project: "p".into(),
                task: "do it".into(),
                workspace: Some(WorkspaceMode::NewWorktree),
                base_branch: Some("session-collaboration".into()),
            }),
        };
        assert_eq!(
            wire(&spawn),
            json!({"type": "request", "id": 4, "method": "spawn_agent",
                   "params": {"project": "p", "task": "do it", "workspace": "new_worktree",
                              "base_branch": "session-collaboration"}})
        );

        let in_place = Request::SpawnAgent(SpawnAgentParams {
            project: "p".into(),
            task: "do it".into(),
            workspace: Some(WorkspaceMode::RepoRoot),
            base_branch: None,
        });
        assert_eq!(
            serde_json::to_value(&in_place).unwrap()["params"],
            json!({"project": "p", "task": "do it", "workspace": "repo_root"})
        );
    }

    #[test]
    fn requests_round_trip_and_tolerate_missing_optional_fields() {
        for line in [
            r#"{"type":"request","id":1,"method":"list_agents","params":{}}"#,
            r#"{"type":"request","id":2,"method":"list_projects"}"#,
            r#"{"type":"request","id":3,"method":"send_message","params":{"to":"a","text":"b","reply_to":null}}"#,
            r#"{"type":"request","id":4,"method":"spawn_agent","params":{"project":"p","task":"t"}}"#,
        ] {
            let parsed: ClientMessage = serde_json::from_str(line).unwrap();
            let again: ClientMessage =
                serde_json::from_value(serde_json::to_value(&parsed).unwrap()).unwrap();
            assert_eq!(parsed, again, "{line}");
        }
    }

    #[test]
    fn list_agents_results_have_the_documented_shape() {
        let agent = |activity| AgentInfo {
            id: "a1".into(),
            name: "fix-login".into(),
            project: "p".into(),
            branch: None,
            status: Some("running".into()),
            activity,
            is_self: false,
        };
        let result = ListAgentsResult {
            agents: vec![
                agent(Some(Activity::Working)),
                agent(Some(Activity::Waiting)),
                agent(Some(Activity::Done)),
                agent(None),
            ],
        };
        let shape = |activity: Option<&str>| {
            let mut agent = json!({"id": "a1", "name": "fix-login", "project": "p",
                                   "status": "running"});
            if let Some(activity) = activity {
                agent["activity"] = activity.into();
            }
            agent
        };
        assert_eq!(
            wire(&result),
            json!({"agents": [shape(Some("working")), shape(Some("waiting")),
                              shape(Some("done")), shape(None)]})
        );
        // From a peer that predates the field.
        let older: ListAgentsResult =
            serde_json::from_value(json!({"agents": [shape(None)]})).unwrap();
        assert_eq!(older.agents[0].activity, None);
    }

    #[test]
    fn app_messages_parse() {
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
        let err: AppMessage =
            serde_json::from_str(r#"{"type":"response","id":8,"error":"declined by user"}"#)
                .unwrap();
        assert!(
            matches!(err, AppMessage::Response { error: Some(e), .. } if e == "declined by user")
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

    #[test]
    fn requests_that_wait_on_the_user_wait_longer() {
        let spawn = Request::SpawnAgent(SpawnAgentParams {
            project: "p".into(),
            task: "t".into(),
            workspace: None,
            base_branch: None,
        });
        let send = Request::SendMessage(SendMessageParams {
            to: "a".into(),
            text: "t".into(),
            reply_to: None,
        });
        assert!(spawn.timeout() > Request::ListProjects.timeout());
        assert_eq!(send.timeout(), spawn.timeout());
    }
}
