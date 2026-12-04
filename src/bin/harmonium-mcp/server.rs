//! The MCP side: a claude channel named `harmonium` with four tools, each of
//! which is one request to the app.

use crate::bridge::Bridge;
use crate::protocol::{
    ChannelMessage, ListAgentsParams, Request, SendMessageParams, SpawnAgentParams,
};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, CustomNotification,
    Implementation, JsonObject, ListToolsResult, MetaObject, PaginatedRequestParams,
    ProtocolVersion, ServerCapabilities, ServerConfig, ServerNotification, Tool,
};
use rmcp::service::{NotificationContext, RequestContext, RoleServer};
use rmcp::{ErrorData as McpError, ServerHandler};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// The server name claude knows this channel by: `source="harmonium"` on
/// every `<channel>` tag, `server:harmonium` on the command line.
pub const SERVER_NAME: &str = "harmonium";

/// Method of the notification that puts a message in front of the model.
pub const CHANNEL_METHOD: &str = "notifications/claude/channel";

/// Newest MCP revision this server speaks. Claude Code does not register a
/// channel on a server that negotiates 2026-07-28 (that revision cannot carry
/// channel notifications), and it probes for it with `server/discover` before
/// falling back to `initialize`; so the ceiling stays below it.
const MAX_PROTOCOL: ProtocolVersion = ProtocolVersion::V_2025_11_25;

/// How long after `notifications/initialized` claude is taken to be listening
/// for channel events. It registers its listener only after the handshake,
/// asynchronously, and sends nothing that would say when: in Claude Code
/// 2.1.335 "Channel notifications registered" was logged ~25 ms after
/// `initialized`, and an event sent in between was silently dropped. No MCP
/// message marks the moment, so this waits with a wide margin instead.
pub const LISTEN_SETTLE: Duration = Duration::from_millis(1500);

const INSTRUCTIONS: &str = "\
This server connects you to harmonium, the app that runs you alongside other coding agents.

Messages from other harmonium agents arrive as \
<channel source=\"harmonium\" from=\"<agent id>\" from_name=\"<agent name>\" msg_id=\"<message id>\" reply_to=\"<message id>\" to_name=\"<your name>\">text</channel>. \
reply_to is present only when the message answers one you sent. \
to_name is your own name in harmonium: a message mentioning that name is about you. \
To answer a message, call send_message with to set to its from value, your text, and reply_to set to its msg_id. \
The first message to an agent may wait for the user to allow it.

list_agents lists the agents you can message (scope \"project\" by default, \"all\" for every project). \
list_projects lists the projects harmonium manages. \
spawn_agent starts a new agent, with your own command and environment, on a task in one of those projects; \
harmonium asks the user to confirm it first, so the call can take a while and can come back declined.";

#[derive(Clone)]
pub struct HarmoniumServer {
    bridge: Bridge,
    /// Set once claude can be expected to listen for channel events; see
    /// [`LISTEN_SETTLE`].
    listening: Arc<watch::Sender<bool>>,
}

impl HarmoniumServer {
    pub fn new(bridge: Bridge) -> Self {
        HarmoniumServer {
            bridge,
            listening: Arc::new(watch::channel(false).0),
        }
    }

    /// Resolves once channel events sent to claude will not be dropped.
    pub async fn wait_listening(&self) {
        let _ = self.listening.subscribe().wait_for(|done| *done).await;
    }
}

/// The notification that shows `message` to the model as a `<channel>` tag.
pub fn channel_notification(message: &ChannelMessage) -> ServerNotification {
    let mut meta = serde_json::Map::new();
    meta.insert("from".into(), message.from.clone().into());
    meta.insert("from_name".into(), message.from_name.clone().into());
    meta.insert("msg_id".into(), message.msg_id.clone().into());
    if let Some(reply_to) = &message.reply_to {
        meta.insert("reply_to".into(), reply_to.clone().into());
    }
    if let Some(to_name) = &message.to_name {
        meta.insert("to_name".into(), to_name.clone().into());
    }
    ServerNotification::CustomNotification(CustomNotification::new(
        CHANNEL_METHOD,
        Some(json!({ "content": message.text, "meta": meta })),
    ))
}

fn schema(value: Value) -> Arc<JsonObject> {
    match value {
        Value::Object(map) => Arc::new(map),
        _ => unreachable!("tool schemas are objects"),
    }
}

fn tools() -> Vec<Tool> {
    // MCP tools are deferred behind tool search by default, and a model that
    // has not searched yet answers a channel message with "I have no tool for
    // that". These four are small and are the whole point of the server.
    let always_load = MetaObject(
        json!({ "anthropic/alwaysLoad": true })
            .as_object()
            .cloned()
            .unwrap_or_default(),
    );
    vec![
        Tool::new(
            "list_agents",
            "List the harmonium agents you can message: id (what send_message takes as `to`), \
             name, project, branch, status and activity. status is \"running\" or \"stopped\": \
             whether the agent's session is up (a stopped agent is started when messaged). \
             activity, for a running agent, is \"working\" (mid-turn), \"waiting\" (stopped on a \
             question or permission prompt for the user) or \"done\" (finished its turn). It is \
             absent for agents that do not report it and for stopped ones: absent means unknown, \
             not idle or done. It can lag the agent by a moment, and an agent interrupted by the \
             user may still say \"working\" for up to a minute.",
            schema(json!({
                "type": "object",
                "properties": {
                    "scope": {
                        "type": "string",
                        "enum": ["project", "all"],
                        "description": "\"project\" (default): agents in your project; \"all\": every project."
                    }
                }
            })),
        ),
        Tool::new(
            "send_message",
            "Send a message to another harmonium agent. It arrives in that agent's session as a \
             <channel source=\"harmonium\"> event from you. The first message to a given agent may \
             wait for the user to allow it, and an agent that is not running is started first, so \
             this can take a while and fails if the user declines. Returns the new message's msg_id.",
            schema(json!({
                "type": "object",
                "properties": {
                    "to": { "type": "string", "description": "Recipient agent id (the `from` of a message you received, or an id from list_agents)." },
                    "text": { "type": "string", "description": "The message." },
                    "reply_to": { "type": "string", "description": "msg_id of the message this answers, if it answers one." }
                },
                "required": ["to", "text"]
            })),
        ),
        Tool::new(
            "list_projects",
            "List the projects harmonium manages: name (what spawn_agent takes as `project`), \
             path, default branch and number of agents.",
            schema(json!({ "type": "object", "properties": {} })),
        ),
        Tool::new(
            "spawn_agent",
            "Start a new harmonium agent on a task, like the user does from the spawn dialog. \
             It runs with your own command and environment. Harmonium asks the user to confirm \
             before spawning, so this can take minutes and fails if the user declines. Returns the \
             new agent's id and name, which send_message accepts right away.",
            schema(json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project name, from list_projects." },
                    "task": { "type": "string", "description": "Plain-language description of the task for the new agent." },
                    "workspace": {
                        "type": "string",
                        "enum": ["auto", "new_worktree", "repo_root"],
                        "description": "\"auto\" (default): derived from the task; \"new_worktree\": a worktree on its own branch; \"repo_root\": directly in the repository's own checkout, no worktree."
                    },
                    "base_branch": {
                        "type": "string",
                        "description": "Branch to fork the new agent's branch from. Omit to let harmonium pick one from the task. Implies a new worktree, so it cannot be combined with \"repo_root\"."
                    }
                },
                "required": ["project", "task"]
            })),
        ),
    ]
    .into_iter()
    .map(|tool| tool.with_meta(always_load.clone()))
    .collect()
}

/// Turn a tool call into the request it stands for.
fn to_request(name: &str, arguments: Option<JsonObject>) -> Result<Request, String> {
    let args = Value::Object(arguments.unwrap_or_default());
    let parse_error = |e: serde_json::Error| format!("invalid arguments for {name}: {e}");
    Ok(match name {
        "list_agents" => Request::ListAgents(
            serde_json::from_value::<ListAgentsParams>(args).map_err(parse_error)?,
        ),
        "list_projects" => Request::ListProjects,
        "send_message" => Request::SendMessage(
            serde_json::from_value::<SendMessageParams>(args).map_err(parse_error)?,
        ),
        "spawn_agent" => Request::SpawnAgent(
            serde_json::from_value::<SpawnAgentParams>(args).map_err(parse_error)?,
        ),
        other => return Err(format!("unknown tool: {other}")),
    })
}

fn tool_error(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message.into())])
}

impl ServerHandler for HarmoniumServer {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::builder().enable_tools().build();
        let mut experimental = std::collections::BTreeMap::new();
        experimental.insert("claude/channel".to_string(), JsonObject::new());
        capabilities.experimental = Some(experimental);
        ServerConfig::new(capabilities)
            .with_protocol_version(MAX_PROTOCOL)
            .with_server_info(Implementation::new(SERVER_NAME, env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::known_up_to(&MAX_PROTOCOL))
    }

    async fn on_initialized(&self, _context: NotificationContext<RoleServer>) {
        let this = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(LISTEN_SETTLE).await;
            this.listening.send_replace(true);
            this.bridge.mark_ready();
        });
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let result = match to_request(&request.name, request.arguments) {
            Err(message) => tool_error(message),
            Ok(request) => match self.bridge.request(request).await {
                Ok(value) => CallToolResult::success(vec![ContentBlock::text(
                    serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()),
                )]),
                Err(message) => tool_error(message),
            },
        };
        Ok(result.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Activity;

    /// The description is all an agent knows about the values, so it has to
    /// name each one the wire can carry — and say what a missing one means.
    #[test]
    fn list_agents_says_what_every_status_and_activity_means() {
        let tools = tools();
        let list = tools.iter().find(|tool| tool.name == "list_agents").unwrap();
        let description = list.description.as_deref().unwrap();
        let activities = [Activity::Working, Activity::Waiting, Activity::Done]
            .map(|activity| serde_json::to_value(activity).unwrap());
        for value in activities.iter().map(|value| value.to_string()) {
            assert!(description.contains(&value), "{value} is not described");
        }
        for value in ["\"running\"", "\"stopped\""] {
            assert!(description.contains(value), "{value} is not described");
        }
        assert!(description.contains("absent means unknown"));
    }
}
