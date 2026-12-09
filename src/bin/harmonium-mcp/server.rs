//! The MCP side: a claude channel named `harmonium`, serving whatever tools
//! the app offers, each call one request to it.

use crate::bridge::Bridge;
use crate::files;
use crate::protocol::{self, ChannelMessage, REQUEST_TIMEOUT};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, CustomNotification,
    Implementation, InitializeRequestParams, InitializeResult, JsonObject, ListToolsResult,
    MetaObject, PaginatedRequestParams, ProtocolVersion, ServerCapabilities, ServerConfig,
    ServerNotification, Tool,
};
use rmcp::service::{NotificationContext, Peer, RequestContext, RoleServer};
use rmcp::{ErrorData as McpError, ServerHandler};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::sync::{Arc, Mutex};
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

/// What the server says it is when the app could not be asked.
const UNREACHABLE: &str = "\
This server connects you to harmonium, the app running you alongside other coding agents. \
It was unreachable when this session started; its tools appear once it is reachable.";

#[derive(Clone)]
pub struct HarmoniumServer {
    bridge: Bridge,
    /// Whether the client shows channel messages, so the app may send them;
    /// see `--tools-only`.
    takes_messages: bool,
    /// Set once claude can be expected to listen for channel events; see
    /// [`LISTEN_SETTLE`].
    listening: Arc<watch::Sender<bool>>,
    /// The tools last listed to claude, once it has asked.
    listed: Arc<Mutex<Option<Vec<protocol::Tool>>>>,
}

impl HarmoniumServer {
    pub fn new(bridge: Bridge, takes_messages: bool) -> Self {
        HarmoniumServer {
            bridge,
            takes_messages,
            listening: Arc::new(watch::channel(false).0),
            listed: Arc::new(Mutex::new(None)),
        }
    }

    /// Tell claude to ask again whenever the app offers other tools than it
    /// was last given — the app was not up yet, or came back different.
    pub async fn follow_tools(&self, peer: Peer<RoleServer>) {
        let mut welcomes = self.bridge.welcomes();
        while welcomes.changed().await.is_ok() {
            let offered = welcomes
                .borrow_and_update()
                .as_ref()
                .map(|w| w.tools.clone());
            let stale = match &*self.listed.lock().unwrap() {
                Some(listed) => offered.as_ref() != Some(listed),
                None => false,
            };
            if stale && peer.notify_tool_list_changed().await.is_err() {
                return;
            }
        }
    }

    fn instructions(&self) -> String {
        let welcome = self.bridge.welcomes().borrow().clone();
        welcome.map_or_else(|| UNREACHABLE.to_string(), |welcome| welcome.instructions)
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

/// The app's tools as claude gets them.
fn tools(offered: &[protocol::Tool]) -> Vec<Tool> {
    // MCP tools are deferred behind tool search by default, and a model that
    // has not searched yet answers a channel message with "I have no tool for
    // that". The app's are few and are the whole point of the server.
    let always_load = MetaObject(
        json!({ "anthropic/alwaysLoad": true })
            .as_object()
            .cloned()
            .unwrap_or_default(),
    );
    offered
        .iter()
        .map(|tool| {
            let schema = match &tool.input_schema {
                Value::Object(map) => map.clone(),
                _ => JsonObject::new(),
            };
            Tool::new(
                tool.name.clone(),
                tool.description.clone(),
                Arc::new(schema),
            )
            .with_meta(always_load.clone())
        })
        .collect()
}

fn tool_error(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message.into())])
}

impl ServerHandler for HarmoniumServer {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_tool_list_changed()
            .build();
        let mut experimental = std::collections::BTreeMap::new();
        experimental.insert("claude/channel".to_string(), JsonObject::new());
        capabilities.experimental = Some(experimental);
        ServerConfig::new(capabilities)
            .with_protocol_version(MAX_PROTOCOL)
            .with_server_info(Implementation::new(SERVER_NAME, env!("CARGO_PKG_VERSION")))
            .with_instructions(self.instructions())
    }

    /// Asks the app what the server is first, so the instructions are its.
    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        self.bridge.welcome().await;
        context.peer.set_peer_info(request.clone());
        self.negotiate_initialize(&request)
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::known_up_to(&MAX_PROTOCOL))
    }

    async fn on_initialized(&self, _context: NotificationContext<RoleServer>) {
        if !self.takes_messages {
            return;
        }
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
        let offered = self
            .bridge
            .welcome()
            .await
            .map(|welcome| welcome.tools)
            .unwrap_or_default();
        let listed = tools(&offered);
        *self.listed.lock().unwrap() = Some(offered);
        Ok(ListToolsResult::with_all_items(listed))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let welcome = self.bridge.welcome().await;
        let offered = welcome
            .as_ref()
            .and_then(|welcome| welcome.tools.iter().find(|tool| tool.name == request.name));
        if welcome.is_some() && offered.is_none() {
            return Ok(tool_error(format!("unknown tool: {}", request.name)).into());
        }
        let timeout = offered.map_or(REQUEST_TIMEOUT, |tool| tool.timeout());
        let mut arguments = request.arguments.unwrap_or_default();
        let file_params = offered
            .map(|tool| tool.file_params.clone())
            .unwrap_or_default();
        if !file_params.is_empty() {
            // Claude starts this server in the agent's working directory.
            let attached = tokio::task::spawn_blocking(move || {
                let workdir = std::env::current_dir()
                    .map_err(|error| format!("cannot tell the working directory: {error}"))?;
                files::attach(&mut arguments, &file_params, &workdir).map(|()| arguments)
            })
            .await
            .unwrap_or_else(|error| Err(format!("reading the file failed: {error}")));
            arguments = match attached {
                Ok(arguments) => arguments,
                Err(message) => return Ok(tool_error(message).into()),
            };
        }
        let params = Some(arguments)
            .filter(|arguments| !arguments.is_empty())
            .map(Value::Object);
        let result = match self.bridge.request(&request.name, params, timeout).await {
            Ok(value) => CallToolResult::success(vec![ContentBlock::text(
                serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()),
            )]),
            Err(message) => tool_error(message),
        };
        Ok(result.into())
    }
}
