//! How harmonium reaches into an agent's session: `harmonium-mcp`, an MCP
//! server the agent runs, connected to the app over a Unix socket (see
//! [`protocol`]). Each agent module (`agents/`) adds to the environment
//! what its agent needs to run the server.
//!
//! This module owns the socket, the agents' tokens and the environment that
//! gives an agent the server. What the server *does* belongs to whoever
//! builds on it: they [register](Mcp::register) tools, which every agent
//! with the environment then has, and [deliver](Mcp::deliver) messages to an
//! agent. Nothing here knows what any tool is for.

pub mod protocol;
mod server;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;

use anyhow::Context as _;
use futures::StreamExt as _;
use gpui::{App, AppContext as _, Context, Entity, Window};
use serde::Serialize;
use serde_json::Value;

use crate::extension::{
    AgentInfo, Extension, FormerNames, Host, LaunchAdditions, ProvidedEnvironment, WorkspaceEvent,
};
use crate::log;
use crate::state::{self, AgentId};

use protocol::{AppMessage, ChannelMessage, ClientMessage, FileOp, FileOutcome, Welcome};
use server::ServerEvent;

pub use server::ConnId;

/// The MCP server's name, which is also the channel's `source`.
const SERVER_NAME: &str = "harmonium";

/// The environment that gives an agent the server. Ticking it does nothing
/// to the command: the user's command names the variables it provides.
pub const ENVIRONMENT: &str = "harmonium";

/// The agent's MCP config, in the common `mcpServers` form.
const CONFIG_VAR: &str = "HARMONIUM_MCP_CONFIG";

/// The control directory, where a sandbox mounts the agent's share.
const CONTROL_VAR: &str = "HARMONIUM_CONTROL_DIR";

/// The agent's share of the control directory; see [`Paths::share`].
const SHARE_VAR: &str = "HARMONIUM_MCP_SHARE";

/// The socket the server connects to the app over.
const SOCKET_VAR: &str = "HARMONIUM_MCP_SOCKET";

/// The server as a program to run, for any agent's MCP config: run without
/// flags, it takes the agent, the token and the socket from the environment.
const SERVER_VAR: &str = "HARMONIUM_MCP_SERVER";

/// The file holding the agent's token, which the server reads from there.
const TOKEN_FILE_VAR: &str = "HARMONIUM_MCP_TOKEN_FILE";

/// What the server tells every model, ahead of what each set of tools adds.
const INSTRUCTIONS: &str = "\
This server connects you to harmonium, the app running you alongside other coding agents. \
Messages arrive as \
<channel source=\"harmonium\" from=\"<sender id>\" from_name=\"<sender name>\" msg_id=\"<message id>\" reply_to=\"<message id>\" to_name=\"<your name>\">text</channel>; \
reply_to only when it answers one you sent; to_name is your own name in harmonium.";

/// A set of tools served to every agent with the environment.
pub trait Tools: 'static {
    /// What the model should know to use them, for the server's
    /// instructions.
    fn instructions(&self) -> String;

    fn tools(&self) -> Vec<protocol::Tool>;

    /// One of [`Self::tools`] was called. Answer it with [`Mcp::answer`],
    /// exactly once, now or later.
    fn call(&self, call: Call, window: &mut Window, cx: &mut App);

    /// The connection `conn` is gone, and with it whoever was waiting on the
    /// answers to calls made over it.
    fn hung_up(&self, _conn: ConnId, _cx: &mut App) {}
}

pub struct Call {
    pub caller: AgentInfo,
    pub tool: String,
    /// The arguments, an object.
    pub params: Value,
    pub reply: Reply,
}

/// Where a call's answer goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reply {
    pub conn: ConnId,
    id: u64,
}

/// Hears once whether a message reached its recipient's session.
pub type Delivered = Box<dyn FnOnce(Result<(), String>, &mut App)>;

/// Hears once what came of a [`FileOp`]: the client's outcome, or why
/// there is none. The outcome is the agent's to say, so untrusted.
pub type FileDone = Box<dyn FnOnce(Result<FileOutcome, String>, &mut App)>;

type FileListener = Rc<dyn Fn(&AgentId, &str, &mut App)>;

/// The handle the server's users hold.
#[derive(Clone)]
pub struct Mcp {
    hub: Entity<Hub>,
}

impl Mcp {
    /// Serve `tools` to every agent that connects from now on.
    pub fn register(&self, tools: Rc<dyn Tools>, cx: &mut App) {
        self.hub.update(cx, |hub, _| {
            for tool in tools.tools() {
                hub.tool_owners.insert(tool.name, tools.clone());
            }
            hub.providers.push(tools);
        });
    }

    pub fn answer<T: Serialize>(&self, reply: Reply, result: Result<T, String>, cx: &mut App) {
        self.hub.read(cx).answer(reply, result);
    }

    /// Put `message` in front of `to`'s model: now if its session is
    /// listening, otherwise once it is, starting it if it is not running.
    /// `done` hears how that went, once and never from inside this call.
    pub fn deliver(&self, to: &AgentInfo, message: ChannelMessage, done: Delivered, cx: &mut App) {
        self.hub
            .update(cx, |hub, cx| hub.deliver(to, message, done, cx));
    }

    /// Have `agent`'s `harmonium-mcp` do `op`, in its sandbox: the app never
    /// opens a path an agent names (see [`protocol::FileArg`]). `done`
    /// hears how it went, once and never from inside this call. An agent
    /// whose session is not up is started, as for a message, and asked
    /// once it is.
    pub fn file(&self, agent: &AgentId, op: FileOp, done: FileDone, cx: &mut App) {
        self.hub.update(cx, |hub, cx| hub.file(agent, op, done, cx));
    }

    /// Have `agent`'s `harmonium-mcp` watch `paths`, and no others, and say
    /// when one of them changes on disk: to whatever
    /// [`Self::on_file_changed`] registered.
    pub fn watch(&self, agent: &AgentId, paths: Vec<String>, cx: &mut App) {
        self.hub.update(cx, |hub, _| hub.watch(agent, paths));
    }

    /// Call `changed` with the agent and the file whenever a file it
    /// [watches](Self::watch) changes on disk.
    pub fn on_file_changed(
        &self,
        changed: impl Fn(&AgentId, &str, &mut App) + 'static,
        cx: &mut App,
    ) {
        self.hub
            .update(cx, |hub, _| hub.file_listeners.push(Rc::new(changed)));
    }

    /// Answer `method` with `tools`, whose [`Tools::call`] gets it, without
    /// offering it as a tool: for what an agent's own hooks ask, through
    /// `harmonium-mcp`, rather than its model.
    pub fn register_internal(&self, method: &str, tools: Rc<dyn Tools>, cx: &mut App) {
        self.hub
            .update(cx, |hub, _| hub.internal.insert(method.into(), tools));
    }

    /// Whether `agent`'s session has the server up and listening: a message
    /// would reach it now.
    pub fn connected(&self, agent: &AgentId, cx: &App) -> bool {
        self.hub.read(cx).listening(agent)
    }

    /// Call `heard` whenever an agent's session connects or goes, for as
    /// long as the subscription is kept.
    pub fn on_connections_changed(
        &self,
        cx: &mut App,
        heard: impl Fn(&mut App) + 'static,
    ) -> gpui::Subscription {
        cx.observe(&self.hub, move |_, cx| heard(cx))
    }
}

/// Whether `agent` has the server.
pub fn takes_part(agent: &AgentInfo) -> bool {
    agent.has_environment(ENVIRONMENT)
}

/// Start the server. `None` when it cannot run, which is logged.
pub fn install(host: &Host, window: &mut Window, cx: &mut App) -> Option<Mcp> {
    match start(host, window, cx) {
        Ok(mcp) => Some(mcp),
        Err(error) => {
            log::error(format!("the harmonium MCP server is off: {error:#}"));
            None
        }
    }
}

fn start(host: &Host, window: &mut Window, cx: &mut App) -> anyhow::Result<Mcp> {
    let paths = Paths::new(&state::data_dir());
    std::fs::create_dir_all(&paths.control)?;
    install_binary(&paths.binary)?;
    let mut events = server::listen(&paths.socket)?;
    let (mcp, extension) = new(host, paths, cx);
    host.register_extension(extension, cx);
    let hub = mcp.hub.downgrade();
    window
        .spawn(cx, async move |cx| {
            while let Some(event) = events.next().await {
                let handled = hub.update_in(cx, |hub, window, cx| hub.handle(event, window, cx));
                if handled.is_err() {
                    return;
                }
            }
        })
        .detach();
    Ok(mcp)
}

/// The server and its extension, not yet listening or registered.
fn new(host: &Host, paths: Paths, cx: &mut App) -> (Mcp, McpExtension) {
    let tokens = Rc::new(RefCell::new(HashMap::new()));
    let hub = cx.new(|_| Hub {
        host: host.clone(),
        paths: paths.clone(),
        tokens: tokens.clone(),
        conns: HashMap::new(),
        undelivered: HashMap::new(),
        unconfirmed: HashMap::new(),
        providers: Vec::new(),
        tool_owners: HashMap::new(),
        files: HashMap::new(),
        waiting_files: HashMap::new(),
        watched: HashMap::new(),
        file_listeners: Vec::new(),
        internal: HashMap::new(),
        next_file: 1,
    });
    let forgets = hub.clone();
    host.subscribe(cx, move |event, cx| {
        if let WorkspaceEvent::AgentRemoved { agent } = event {
            forgets.update(cx, |hub, cx| hub.forget(agent, cx));
        }
    })
    .detach();
    let extension = McpExtension {
        environment: environment(&paths),
        paths,
        tokens,
    };
    (Mcp { hub }, extension)
}

#[derive(Clone)]
struct Paths {
    /// Where the socket, the binary and every agent's config are. Never
    /// mounted into a sandbox as it is: the configs hold every agent's
    /// token. A sandbox gets the agent's [share](Paths::share) in its place.
    control: PathBuf,
    socket: PathBuf,
    binary: PathBuf,
    /// Each agent's MCP config.
    configs: PathBuf,
    /// Each agent's share.
    shares: PathBuf,
}

impl Paths {
    fn new(data_dir: &Path) -> Self {
        let control = data_dir.join("control");
        Self {
            socket: control.join("sock"),
            binary: control.join("harmonium-mcp"),
            configs: control.join("agents"),
            shares: control.join("shares"),
            control,
        }
    }

    fn config(&self, agent: &str) -> PathBuf {
        self.configs.join(format!("{agent}.json"))
    }

    fn token(&self, agent: &str) -> PathBuf {
        self.configs.join(format!("{agent}.token"))
    }

    /// What a sandbox mounts at [`Paths::control`] for `agent`: the control
    /// directory with only what that agent needs in it, at the same paths —
    /// the binary, its own config and token, and an empty file standing in for the
    /// socket. A sandbox brings the socket in onto that file: claude-isol's
    /// `--socket` does, and refuses to make one inside a share where there
    /// is none.
    fn share(&self, agent: &str) -> PathBuf {
        self.shares.join(agent)
    }
}

/// Copy `harmonium-mcp` from beside this executable to where agents can
/// reach it. Through a rename, because an agent may be running the old one.
///
/// Read-only, as the packages install it, and this must always be the case:
/// every agent's share links to this one file, so a share mounted writable
/// must not make it writable too.
fn install_binary(to: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let from = std::env::current_exe()?.with_file_name("harmonium-mcp");
    crate::platform::seal_shipped_binary(&from);
    let partial = to.with_extension("partial");
    let _ = std::fs::remove_file(&partial);
    std::fs::copy(&from, &partial).with_context(|| format!("cannot copy {}", from.display()))?;
    std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o555))?;
    std::fs::rename(&partial, to)?;
    Ok(())
}

/// The environment, the same for every agent: what differs between them is
/// filled in from their own `$HARMONIUM_TASK_AGENT_ID` when it is applied.
/// After its own variables, what the agents add to it.
fn environment(paths: &Paths) -> ProvidedEnvironment {
    let var = |name: &str, value: String| state::EnvVar::expanded(name, value);
    let added = state::contributions(ENVIRONMENT);
    let mut agent_only: Vec<String> = vec![
        CONFIG_VAR.into(),
        TOKEN_FILE_VAR.into(),
        SERVER_VAR.into(),
        SHARE_VAR.into(),
    ];
    agent_only.extend(added.agent_only);
    ProvidedEnvironment {
        name: ENVIRONMENT.into(),
        fixed: state::Env::from_vars(
            [
                // A path: used as it is, whatever characters it holds.
                state::EnvVar::literal(CONTROL_VAR, paths.control.to_string_lossy().into_owned()),
                // Where `launch` writes it.
                var(
                    CONFIG_VAR,
                    "$HARMONIUM_CONTROL_DIR/agents/$HARMONIUM_TASK_AGENT_ID.json".into(),
                ),
                var(
                    TOKEN_FILE_VAR,
                    "$HARMONIUM_CONTROL_DIR/agents/$HARMONIUM_TASK_AGENT_ID.token".into(),
                ),
                state::EnvVar::literal(SERVER_VAR, paths.binary.to_string_lossy().into_owned()),
                state::EnvVar::literal(SOCKET_VAR, paths.socket.to_string_lossy().into_owned()),
                // Where `launch` stages it.
                var(
                    SHARE_VAR,
                    "$HARMONIUM_CONTROL_DIR/shares/$HARMONIUM_TASK_AGENT_ID".into(),
                ),
            ]
            .into_iter()
            .chain(added.fixed),
        ),
        default_additions: state::Env::from_vars(added.additions),
        // The config, the token, the share and what names them are one
        // agent's; the server, without them, would be refused.
        agent_only,
        setup: added.setup,
    }
}

/// Write the agent's MCP config, token and all, where `$HARMONIUM_MCP_CONFIG`
/// points, and the token alone where `$HARMONIUM_MCP_TOKEN_FILE` does,
/// readable by the user alone — the token is the agent's identity — and
/// stage the agent's [share](Paths::share), so a sandbox finds the same
/// files at the same paths.
fn write_config(agent: &AgentInfo, token: &str, paths: &Paths) -> anyhow::Result<()> {
    let path = |path: &Path| path.to_string_lossy().into_owned();
    let config = serde_json::json!({
        "mcpServers": {
            SERVER_NAME: {
                "command": path(&paths.binary),
                "args": ["--agent", agent.id, "--token", token, "--socket", path(&paths.socket)],
            }
        }
    });
    let config = config.to_string();
    let write =
        |to: PathBuf, contents: &[u8]| crate::fsutil::write_atomic(&to, contents, Some(0o600));
    write(paths.config(&agent.id), config.as_bytes())?;
    write(paths.token(&agent.id), token.as_bytes())?;
    // Only a sandbox needs it, and one without it says so when it starts.
    if let Err(error) = stage_share(&agent.id, config.as_bytes(), token, paths) {
        log::error(format!(
            "mcp: cannot stage {} for {}: {error:#}",
            paths.share(&agent.id).display(),
            agent.name
        ));
    }
    Ok(())
}

fn stage_share(agent: &str, config: &[u8], token: &str, paths: &Paths) -> anyhow::Result<()> {
    let share = paths.share(agent);
    let configs = share.join("agents");
    std::fs::create_dir_all(&configs)?;
    let write = |name: String, contents: &[u8]| {
        crate::fsutil::write_atomic(&configs.join(name), contents, Some(0o600))
    };
    write(format!("{agent}.json"), config)?;
    write(format!("{agent}.token"), token.as_bytes())?;
    // Linked anew each launch, to the binary this harmonium installed. That
    // must always be read-only (see `install_binary`): through a writable
    // mount, a link is the one binary every agent runs.
    let binary = share.join("harmonium-mcp");
    let _ = std::fs::remove_file(&binary);
    if std::fs::hard_link(&paths.binary, &binary).is_err() {
        std::fs::copy(&paths.binary, &binary)
            .with_context(|| format!("cannot copy {}", paths.binary.display()))?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(share.join("sock"))?;
    Ok(())
}

struct McpExtension {
    /// Held here rather than read off the hub: harmonium asks for them
    /// while the hub may be in the middle of an update of its own.
    paths: Paths,
    environment: ProvidedEnvironment,
    /// Shared with [`Hub`]: issued here, at launch, checked there.
    tokens: Rc<RefCell<HashMap<AgentId, String>>>,
}

impl Extension for McpExtension {
    fn environments(&self, _cx: &App) -> Vec<ProvidedEnvironment> {
        vec![self.environment.clone()]
    }

    fn former_names(&self) -> FormerNames {
        FormerNames {
            environments: vec![("collaboration", ENVIRONMENT)],
            variables: Vec::new(),
        }
    }

    fn launch(&self, agent: &AgentInfo, _cx: &App) -> LaunchAdditions {
        if !takes_part(agent) {
            return LaunchAdditions::default();
        }
        // New with every launch: whatever was running before is gone.
        let token = uuid::Uuid::new_v4().to_string();
        if let Err(error) = write_config(agent, &token, &self.paths) {
            log::error(format!(
                "mcp: cannot write the config for {}: {error:#}",
                agent.name
            ));
            return LaunchAdditions::default();
        }
        self.tokens.borrow_mut().insert(agent.id.clone(), token);
        LaunchAdditions::default()
    }
}

struct Conn {
    /// Set by a hello whose token checked out.
    agent: Option<AgentId>,
    writer: mpsc::Sender<AppMessage>,
    ready: bool,
    /// Answers each message with whether it reached the agent.
    confirms: bool,
    /// Answers [`AppMessage::FileRequest`]s.
    files: bool,
}

struct Hub {
    host: Host,
    paths: Paths,
    tokens: Rc<RefCell<HashMap<AgentId, String>>>,
    conns: HashMap<ConnId, Conn>,
    /// Messages waiting for their recipient's session to come up.
    undelivered: HashMap<AgentId, Vec<(ChannelMessage, Delivered)>>,
    /// Messages sent over a connection that confirms them, until it does.
    unconfirmed: HashMap<ConnId, Vec<(ChannelMessage, Delivered)>>,
    providers: Vec<Rc<dyn Tools>>,
    /// Which provider serves each tool, by name, as they were registered.
    tool_owners: HashMap<String, Rc<dyn Tools>>,
    /// File requests sent, by connection and id, until they are answered.
    files: HashMap<(ConnId, u64), FileDone>,
    /// File requests waiting for their agent's session to come up, by id.
    waiting_files: HashMap<AgentId, Vec<(u64, FileOp, FileDone)>>,
    /// The files each agent's server watches.
    watched: HashMap<AgentId, Vec<String>>,
    file_listeners: Vec<FileListener>,
    /// Methods answered that are not offered as tools, by name.
    internal: HashMap<String, Rc<dyn Tools>>,
    next_file: u64,
}

impl Hub {
    fn send(&self, conn: ConnId, message: AppMessage) {
        if let Some(conn) = self.conns.get(&conn) {
            let _ = conn.writer.send(message);
        }
    }

    fn answer<T: Serialize>(&self, reply: Reply, result: Result<T, String>) {
        let (result, error) = match result.map(serde_json::to_value) {
            Ok(Ok(value)) => (Some(value), None),
            Ok(Err(error)) => (None, Some(error.to_string())),
            Err(error) => (None, Some(error)),
        };
        self.send(
            reply.conn,
            AppMessage::Response {
                id: reply.id,
                result,
                error,
            },
        );
    }

    fn welcome(&self) -> Welcome {
        let mut instructions = INSTRUCTIONS.to_string();
        instructions.push_str("\n\n");
        instructions.push_str(&crate::thread::format_instructions());
        for provider in &self.providers {
            instructions.push_str("\n\n");
            instructions.push_str(&provider.instructions());
        }
        Welcome {
            instructions,
            tools: self.providers.iter().flat_map(|p| p.tools()).collect(),
        }
    }

    fn handle(&mut self, event: ServerEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            ServerEvent::Connected { conn, writer } => {
                self.conns.insert(
                    conn,
                    Conn {
                        agent: None,
                        writer,
                        ready: false,
                        confirms: false,
                        files: false,
                    },
                );
            }
            ServerEvent::Received { conn, message } => self.received(conn, message, window, cx),
            ServerEvent::Closed { conn } => self.closed(conn, window, cx),
        }
    }

    fn received(
        &mut self,
        conn: ConnId,
        message: ClientMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let agent = self.conns.get(&conn).and_then(|conn| conn.agent.clone());
        match (message, agent) {
            (
                ClientMessage::Hello {
                    agent,
                    token,
                    files,
                },
                None,
            ) => {
                if self.tokens.borrow().get(&agent) != Some(&token) {
                    log::error(format!(
                        "mcp: connection {conn} has no valid token for agent {agent}"
                    ));
                    self.conns.remove(&conn);
                    return;
                }
                if let Some(conn) = self.conns.get_mut(&conn) {
                    conn.agent = Some(agent.clone());
                    conn.files = files;
                }
                self.send(conn, AppMessage::Welcome(self.welcome()));
                if files {
                    if let Some(paths) = self.watched.get(&agent).filter(|paths| !paths.is_empty())
                    {
                        let paths = paths.clone();
                        self.send(conn, AppMessage::Watch { paths });
                    }
                    for (id, op, done) in self.waiting_files.remove(&agent).unwrap_or_default() {
                        self.send_file(conn, id, op, done, cx);
                    }
                }
            }
            (ClientMessage::Ready { confirms }, Some(agent)) => {
                if let Some(conn) = self.conns.get_mut(&conn) {
                    conn.ready = true;
                    conn.confirms = confirms;
                }
                cx.notify();
                self.flush(&agent, cx);
            }
            (ClientMessage::Delivered { msg_id, error }, Some(_)) => {
                let waiting = self.unconfirmed.get_mut(&conn);
                let Some(index) = waiting
                    .as_ref()
                    .and_then(|waiting| waiting.iter().position(|(m, _)| m.msg_id == msg_id))
                else {
                    return log::error(format!(
                        "mcp: connection {conn} confirmed {msg_id}, which it was not sent"
                    ));
                };
                let (_, done) = waiting.expect("found in it").remove(index);
                let result = error.map_or(Ok(()), Err);
                cx.defer(move |cx| done(result, cx));
            }
            (ClientMessage::Request { id, method, params }, Some(agent)) => {
                self.call(agent, Reply { conn, id }, method, params, window, cx);
            }
            (ClientMessage::FileChanged { path }, Some(agent)) => {
                let listeners = self.file_listeners.clone();
                cx.defer(move |cx| {
                    for listener in listeners {
                        listener(&agent, &path, cx);
                    }
                });
            }
            (ClientMessage::FileResponse { id, outcome }, Some(_)) => {
                let Some(done) = self.files.remove(&(conn, id)) else {
                    return log::error(format!(
                        "mcp: connection {conn} answered file request {id}, which it was not sent"
                    ));
                };
                cx.defer(move |cx| done(Ok(outcome), cx));
            }
            (_, _) => {
                log::error(format!("mcp: connection {conn}: out of order"));
            }
        }
    }

    fn call(
        &mut self,
        agent: AgentId,
        reply: Reply,
        tool: String,
        params: Option<Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(caller) = self.host.agent(&agent, cx) else {
            return self.answer::<()>(reply, Err("this agent is no longer in harmonium".into()));
        };
        let owner = (self.internal.get(&tool)).or_else(|| self.tool_owners.get(&tool));
        let Some(provider) = owner.cloned() else {
            return self.answer::<()>(reply, Err(format!("unknown tool: {tool}")));
        };
        let call = Call {
            caller,
            tool,
            params: params.unwrap_or_else(|| Value::Object(Default::default())),
            reply,
        };
        // Outside this update: the provider answers through the hub.
        window.defer(cx, move |window, cx| provider.call(call, window, cx));
    }

    fn closed(&mut self, conn: ConnId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(closed) = self.conns.remove(&conn) else {
            return;
        };
        let unconfirmed = self.unconfirmed.remove(&conn).unwrap_or_default();
        self.fail_files(|(of, _)| *of == conn, "the agent's session went away", cx);
        if let Some(agent) = closed.agent {
            if closed.ready {
                cx.notify();
            }
            // Whether they reached the agent is unknown: sent again, to the
            // next session that listens.
            if !unconfirmed.is_empty() {
                let waiting = self.undelivered.entry(agent.clone()).or_default();
                waiting.splice(0..0, unconfirmed);
                self.flush(&agent, cx);
            }
        }
        let providers = self.providers.clone();
        window.defer(cx, move |_, cx| {
            for provider in providers {
                provider.hung_up(conn, cx);
            }
        });
    }

    fn deliver(
        &mut self,
        to: &AgentInfo,
        message: ChannelMessage,
        done: Delivered,
        cx: &mut Context<Self>,
    ) {
        if !takes_part(to) {
            let error = format!(
                "{} cannot receive messages: it does not have the {ENVIRONMENT} environment",
                to.name
            );
            cx.defer(move |cx| done(Err(error), cx));
            return;
        }
        if self.listening(&to.id) {
            self.hand_over(&to.id, message, done, cx);
            return;
        }
        self.undelivered
            .entry(to.id.clone())
            .or_default()
            .push((message, done));
        let host = self.host.clone();
        let agent = to.id.clone();
        cx.defer(move |cx| host.ensure_running(&agent, cx));
    }

    fn watch(&mut self, agent: &AgentId, paths: Vec<String>) {
        if self.watched.get(agent) == Some(&paths) {
            return;
        }
        if let Some(conn) = self.file_conn(agent) {
            self.send(
                conn,
                AppMessage::Watch {
                    paths: paths.clone(),
                },
            );
        }
        self.watched.insert(agent.clone(), paths);
    }

    /// The connection `agent`'s files are read and written over: the
    /// newest that can, an older one may be a session on its way out.
    fn file_conn(&self, agent: &AgentId) -> Option<ConnId> {
        self.conns
            .iter()
            .filter(|(_, conn)| conn.files && conn.agent.as_ref() == Some(agent))
            .map(|(id, _)| *id)
            .max()
    }

    fn file(&mut self, agent: &AgentId, op: FileOp, done: FileDone, cx: &mut Context<Self>) {
        let id = self.next_file;
        self.next_file += 1;
        if let Some(conn) = self.file_conn(agent) {
            return self.send_file(conn, id, op, done, cx);
        }
        let Some(info) = self.host.agent(agent, cx).filter(takes_part) else {
            let error = format!(
                "the agent does not have the {ENVIRONMENT} environment, through which \
                 harmonium reads and writes its files"
            );
            cx.defer(move |cx| done(Err(error), cx));
            return;
        };
        // Started, as for a message, and asked once its server is up.
        self.waiting_files
            .entry(info.id.clone())
            .or_default()
            .push((id, op, done));
        let (host, waiting) = (self.host.clone(), info.id);
        cx.defer({
            let agent = waiting.clone();
            move |cx| host.ensure_running(&agent, cx)
        });
        cx.spawn(async move |hub, cx| {
            cx.background_executor()
                .timer(protocol::REQUEST_TIMEOUT)
                .await;
            hub.update(cx, |hub, cx| {
                let Some(queue) = hub.waiting_files.get_mut(&waiting) else {
                    return;
                };
                let Some(index) = queue.iter().position(|(queued, ..)| *queued == id) else {
                    return;
                };
                let (_, _, done) = queue.remove(index);
                let error = "the agent's session did not come up, or was started before \
                             harmonium could read and write files: restart it, then try again";
                cx.defer(move |cx| done(Err(error.into()), cx));
            })
            .ok();
        })
        .detach();
    }

    fn send_file(
        &mut self,
        conn: ConnId,
        id: u64,
        op: FileOp,
        done: FileDone,
        cx: &mut Context<Self>,
    ) {
        self.send(conn, AppMessage::FileRequest { id, op });
        self.files.insert((conn, id), done);
        cx.spawn(async move |hub, cx| {
            cx.background_executor()
                .timer(protocol::REQUEST_TIMEOUT)
                .await;
            hub.update(cx, |hub, cx| {
                hub.fail_files(
                    |key| *key == (conn, id),
                    "the agent's session did not answer",
                    cx,
                )
            })
            .ok();
        })
        .detach();
    }

    /// Give up on the file requests `which` picks, with `error`.
    fn fail_files(
        &mut self,
        which: impl Fn(&(ConnId, u64)) -> bool,
        error: &'static str,
        cx: &mut Context<Self>,
    ) {
        let keys: Vec<_> = self
            .files
            .keys()
            .filter(|key| which(key))
            .copied()
            .collect();
        for key in keys {
            if let Some(done) = self.files.remove(&key) {
                cx.defer(move |cx| done(Err(error.into()), cx));
            }
        }
    }

    fn listening(&self, agent: &AgentId) -> bool {
        self.receiver(agent).is_some()
    }

    /// The connection `agent`'s messages go to: of those listening, one that
    /// confirms them, the newest first.
    fn receiver(&self, agent: &AgentId) -> Option<ConnId> {
        self.conns
            .iter()
            .filter(|(_, conn)| conn.ready && conn.agent.as_ref() == Some(agent))
            .max_by_key(|(id, conn)| (conn.confirms, **id))
            .map(|(id, _)| *id)
    }

    /// Send what waits for `agent`, if anything listens for it now.
    fn flush(&mut self, agent: &AgentId, cx: &mut Context<Self>) {
        if !self.listening(agent) {
            return;
        }
        for (message, done) in self.undelivered.remove(agent).unwrap_or_default() {
            self.hand_over(agent, message, done, cx);
        }
    }

    fn hand_over(
        &mut self,
        to: &AgentId,
        message: ChannelMessage,
        done: Delivered,
        cx: &mut Context<Self>,
    ) {
        let Some(conn) = self.receiver(to) else {
            self.undelivered
                .entry(to.clone())
                .or_default()
                .push((message, done));
            return;
        };
        self.send(conn, AppMessage::Message(message.clone()));
        if self.conns.get(&conn).is_some_and(|conn| conn.confirms) {
            self.unconfirmed
                .entry(conn)
                .or_default()
                .push((message, done));
        } else {
            cx.defer(move |cx| done(Ok(()), cx));
        }
    }

    fn forget(&mut self, agent: &AgentId, cx: &mut Context<Self>) {
        let theirs: Vec<ConnId> = self
            .conns
            .iter()
            .filter(|(_, conn)| conn.agent.as_ref() == Some(agent))
            .map(|(id, _)| *id)
            .collect();
        let unconfirmed = theirs
            .iter()
            .flat_map(|conn| self.unconfirmed.remove(conn).unwrap_or_default());
        let waiting: Vec<_> = unconfirmed
            .chain(self.undelivered.remove(agent).unwrap_or_default())
            .collect();
        for (_, done) in waiting {
            cx.defer(move |cx| done(Err("the agent was removed".into()), cx));
        }
        for (_, _, done) in self.waiting_files.remove(agent).unwrap_or_default() {
            cx.defer(move |cx| done(Err("the agent was removed".into()), cx));
        }
        self.watched.remove(agent);
        self.tokens.borrow_mut().remove(agent);
        let _ = std::fs::remove_file(self.paths.config(agent));
        let _ = std::fs::remove_dir_all(self.paths.share(agent));
        let _ = std::fs::remove_file(self.paths.token(agent));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::state::{AgentRecord, ProjectRecord, StateFile};
    use crate::workspace::{WindowRoot, Workspace};
    use gpui::{TestAppContext, VisualTestContext};

    pub fn record(id: &str) -> AgentRecord {
        AgentRecord {
            id: id.into(),
            name: format!("agent-{id}"),
            description: String::new(),
            workdir: "/repos/p".into(),
            branch: None,
            preset: None,
            command: Some("claude".into()),
            resume_command: None,
            env: state::Env::default(),
            terminals: Vec::new(),
            tab_order: Vec::new(),
            panes: Vec::new(),
            env_presets: vec![ENVIRONMENT.into()],
            group: None,
            cli: Default::default(),
            setup: Default::default(),
        }
    }

    /// A workspace with `agents` in one project at `/repos/p`, the server
    /// on it holding the token `t-<id>` for each — and no socket: events
    /// go to the hub through [`Fixture::event`].
    pub struct Fixture {
        pub workspace: Entity<Workspace>,
        pub mcp: Mcp,
    }

    impl Fixture {
        pub fn new(
            agents: Vec<AgentRecord>,
            cx: &mut TestAppContext,
        ) -> (Self, &mut VisualTestContext) {
            Self::new_at("/repos/p".into(), agents, cx)
        }

        /// [`Self::new`] with the project at `path`, for a test that needs
        /// a real repository there.
        pub fn new_at(
            path: PathBuf,
            agents: Vec<AgentRecord>,
            cx: &mut TestAppContext,
        ) -> (Self, &mut VisualTestContext) {
            cx.update(|cx| {
                gpui_component::init(cx);
                crate::paging::init(cx);
            });
            let dir = state::data_dir().join(format!("mcp-{}", uuid::Uuid::new_v4().simple()));
            let (state_file, mut state) =
                StateFile::load_from(dir.join("state.json")).expect("a state file of its own");
            let mut project = ProjectRecord::new(path);
            project.agents = agents;
            let ids: Vec<AgentId> = project.agents.iter().map(|a| a.id.clone()).collect();
            state.projects = vec![project];
            // What a fresh state is seeded with depends on the agent modules
            // compiled in: a preset of its own instead.
            state.settings.presets = vec![state::PresetRecord {
                id: "claude-code".into(),
                name: "claude-code".into(),
                command: "claude".into(),
                ..Default::default()
            }];
            let holder = Rc::new(RefCell::new(None));
            let keep = holder.clone();
            let (_root, cx) = cx.add_window_view(move |window, cx| {
                let workspace = cx.new(|cx| {
                    let mut workspace = Workspace::new(state, state_file, window, cx);
                    // Messages start agents that are not running; the
                    // routing is what is tested, not the session.
                    workspace.unspawned_terminals = Some(Vec::new());
                    workspace
                });
                let host = Host::new(workspace.downgrade());
                let (mcp, extension) = new(&host, Paths::new(&dir), cx);
                extension
                    .tokens
                    .borrow_mut()
                    .extend(ids.iter().map(|id| (id.clone(), format!("t-{id}"))));
                host.register_extension(extension, cx);
                *keep.borrow_mut() = Some(Fixture {
                    workspace: workspace.clone(),
                    mcp,
                });
                let root = cx.new(|_| WindowRoot::new(workspace));
                gpui_component::Root::new(root, window, cx)
            });
            let fixture = holder.borrow_mut().take().expect("built");
            (fixture, cx)
        }

        fn event(&self, event: ServerEvent, cx: &mut VisualTestContext) {
            cx.update(|window, cx| {
                self.mcp
                    .hub
                    .update(cx, |hub, cx| hub.handle(event, window, cx))
            });
            cx.run_until_parked();
        }

        /// Connect as `agent` and say ready, returning what the app sends
        /// back from then on — the welcome taken off it.
        pub fn connect(
            &self,
            conn: ConnId,
            agent: &str,
            token: &str,
            cx: &mut VisualTestContext,
        ) -> mpsc::Receiver<AppMessage> {
            let received = self.hello(conn, agent, token, cx);
            if let Ok(message) = received.try_recv() {
                assert!(matches!(message, AppMessage::Welcome(_)), "{message:?}");
            }
            self.event(
                ServerEvent::Received {
                    conn,
                    message: ClientMessage::Ready { confirms: false },
                },
                cx,
            );
            received
        }

        pub fn hello(
            &self,
            conn: ConnId,
            agent: &str,
            token: &str,
            cx: &mut VisualTestContext,
        ) -> mpsc::Receiver<AppMessage> {
            let (writer, received) = mpsc::channel();
            self.event(ServerEvent::Connected { conn, writer }, cx);
            let hello = ClientMessage::Hello {
                agent: agent.into(),
                token: token.into(),
                files: true,
            };
            self.event(
                ServerEvent::Received {
                    conn,
                    message: hello,
                },
                cx,
            );
            received
        }

        pub fn call(
            &self,
            conn: ConnId,
            id: u64,
            method: &str,
            params: Value,
            cx: &mut VisualTestContext,
        ) {
            let message = ClientMessage::Request {
                id,
                method: method.into(),
                params: Some(params),
            };
            self.event(ServerEvent::Received { conn, message }, cx);
        }

        /// Answer the file request `id` sent over `conn`, as
        /// `harmonium-mcp` would.
        pub fn answer_file(
            &self,
            conn: ConnId,
            id: u64,
            outcome: FileOutcome,
            cx: &mut VisualTestContext,
        ) {
            let message = ClientMessage::FileResponse { id, outcome };
            self.event(ServerEvent::Received { conn, message }, cx);
        }

        pub fn close(&self, conn: ConnId, cx: &mut VisualTestContext) {
            self.event(ServerEvent::Closed { conn }, cx);
        }

        pub fn info(&self, agent: &str, cx: &mut VisualTestContext) -> AgentInfo {
            self.workspace.read_with(cx, |workspace, cx| {
                workspace
                    .agents(cx)
                    .into_iter()
                    .find(|info| info.id == agent)
                    .expect("the agent")
            })
        }
    }

    pub fn response(received: &mpsc::Receiver<AppMessage>) -> (u64, Result<Value, String>) {
        match received.try_recv().expect("an answer") {
            AppMessage::Response { id, result, error } => (
                id,
                error.map_or_else(|| Ok(result.unwrap_or_default()), Err),
            ),
            other => panic!("expected a response, got {other:?}"),
        }
    }

    /// Answers `echo` with its arguments, and `later` not at all.
    struct Echo;

    impl Tools for Echo {
        fn instructions(&self) -> String {
            "echo echoes.".into()
        }
        fn tools(&self) -> Vec<protocol::Tool> {
            ["echo", "later"]
                .map(|name| protocol::Tool {
                    name: name.into(),
                    description: String::new(),
                    input_schema: serde_json::json!({"type": "object"}),
                    waits_on_user: false,
                    file_params: Vec::new(),
                })
                .into()
        }
        fn call(&self, call: Call, _window: &mut Window, cx: &mut App) {
            let mcp = cx.global::<EchoMcp>().0.clone();
            if call.tool == "echo" {
                mcp.answer(call.reply, Ok(call.params), cx);
            }
        }
    }

    struct EchoMcp(Mcp);
    impl gpui::Global for EchoMcp {}

    fn with_echo(cx: &mut TestAppContext) -> (Fixture, &mut VisualTestContext) {
        let (fixture, cx) = Fixture::new(vec![record("a"), record("b")], cx);
        let mcp = fixture.mcp.clone();
        cx.update(|_, cx| {
            cx.set_global(EchoMcp(mcp.clone()));
            mcp.register(Rc::new(Echo), cx);
        });
        (fixture, cx)
    }

    #[gpui::test]
    fn a_hello_is_welcomed_with_the_registered_tools(cx: &mut TestAppContext) {
        let (fixture, cx) = with_echo(cx);
        let received = fixture.hello(1, "a", "t-a", cx);
        let Ok(AppMessage::Welcome(welcome)) = received.try_recv() else {
            panic!("no welcome");
        };
        let names: Vec<&str> = welcome.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["echo", "later"]);
        assert!(welcome.instructions.starts_with(INSTRUCTIONS));
        assert!(welcome.instructions.ends_with("echo echoes."));
    }

    #[gpui::test]
    fn calls_go_to_the_tools_that_offer_them(cx: &mut TestAppContext) {
        let (fixture, cx) = with_echo(cx);
        let a = fixture.connect(1, "a", "t-a", cx);
        fixture.call(1, 7, "echo", serde_json::json!({"x": 1}), cx);
        assert_eq!(response(&a), (7, Ok(serde_json::json!({"x": 1}))));
        let message = ClientMessage::Request {
            id: 8,
            method: "echo".into(),
            params: None,
        };
        fixture.event(ServerEvent::Received { conn: 1, message }, cx);
        assert_eq!(
            response(&a),
            (8, Ok(serde_json::json!({}))),
            "no params is {{}}"
        );
        fixture.call(1, 9, "nope", Value::Null, cx);
        assert_eq!(response(&a), (9, Err("unknown tool: nope".into())));
    }

    #[gpui::test]
    fn a_connection_without_the_agents_token_is_dropped(cx: &mut TestAppContext) {
        let (fixture, cx) = with_echo(cx);
        let forged = fixture.hello(1, "a", "t-b", cx);
        assert!(
            forged.try_recv().is_err(),
            "a forged connection was welcomed"
        );
        fixture.call(1, 1, "echo", serde_json::json!({}), cx);
        assert!(
            forged.try_recv().is_err(),
            "a forged connection was answered"
        );
        fixture.mcp.hub.read_with(cx, |hub, _| {
            assert!(!hub.conns.contains_key(&1));
        });
    }

    fn message(text: &str) -> ChannelMessage {
        ChannelMessage {
            msg_id: "m-1".into(),
            from: "a".into(),
            from_name: "agent-a".into(),
            text: text.into(),
            reply_to: None,
            to_name: None,
        }
    }

    fn deliver(
        fixture: &Fixture,
        to: &str,
        text: &str,
        cx: &mut VisualTestContext,
    ) -> Rc<RefCell<Option<Result<(), String>>>> {
        let outcome = Rc::new(RefCell::new(None));
        let heard = outcome.clone();
        let to = fixture.info(to, cx);
        let mcp = fixture.mcp.clone();
        cx.update(|_, cx| {
            mcp.deliver(
                &to,
                message(text),
                Box::new(move |result, _| *heard.borrow_mut() = Some(result)),
                cx,
            )
        });
        cx.run_until_parked();
        outcome
    }

    #[gpui::test]
    fn a_message_waits_until_its_recipient_is_ready(cx: &mut TestAppContext) {
        let (fixture, cx) = with_echo(cx);
        let b = fixture.hello(2, "b", "t-b", cx);
        let _welcome = b.try_recv();
        let outcome = deliver(&fixture, "b", "hello", cx);
        fixture.workspace.read_with(cx, |workspace, _| {
            assert_eq!(
                workspace.unspawned_terminals.as_deref(),
                Some(&["b".to_string()][..]),
                "the stopped recipient was not started"
            );
        });
        assert!(b.try_recv().is_err(), "sent before claude listens");
        assert_eq!(*outcome.borrow(), None);
        fixture.event(
            ServerEvent::Received {
                conn: 2,
                message: ClientMessage::Ready { confirms: false },
            },
            cx,
        );
        assert!(matches!(b.try_recv(), Ok(AppMessage::Message(m)) if m.text == "hello"));
        assert_eq!(*outcome.borrow(), Some(Ok(())));
    }

    /// An agent is connected once its server said ready, until the
    /// connection goes, and whoever listens hears both.
    #[gpui::test]
    fn connections_are_known_and_heard_as_they_come_and_go(cx: &mut TestAppContext) {
        let (fixture, cx) = with_echo(cx);
        let heard = Rc::new(RefCell::new(0));
        let count = heard.clone();
        let mcp = fixture.mcp.clone();
        let _listening =
            cx.update(|_, cx| mcp.on_connections_changed(cx, move |_| *count.borrow_mut() += 1));
        let connected = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| fixture.mcp.connected(&"a".to_string(), cx))
        };
        assert!(!connected(cx));
        let _a = fixture.hello(1, "a", "t-a", cx);
        assert!(!connected(cx), "not before it is ready");
        fixture.event(
            ServerEvent::Received {
                conn: 1,
                message: ClientMessage::Ready { confirms: false },
            },
            cx,
        );
        assert!(connected(cx));
        let after_ready = *heard.borrow();
        assert!(after_ready >= 1);
        fixture.close(1, cx);
        assert!(!connected(cx));
        assert!(*heard.borrow() > after_ready);
    }

    fn ready(fixture: &Fixture, conn: ConnId, confirms: bool, cx: &mut VisualTestContext) {
        let message = ClientMessage::Ready { confirms };
        fixture.event(ServerEvent::Received { conn, message }, cx);
    }

    fn confirm(fixture: &Fixture, conn: ConnId, error: Option<&str>, cx: &mut VisualTestContext) {
        let message = ClientMessage::Delivered {
            msg_id: "m-1".into(),
            error: error.map(String::from),
        };
        fixture.event(ServerEvent::Received { conn, message }, cx);
    }

    /// A plugin inside the agent hands messages to it and says whether that
    /// worked: of an agent's connections, it gets them, and a message counts
    /// as delivered only once it says so.
    #[gpui::test]
    fn a_connection_that_confirms_gets_the_messages_and_says_how_they_went(
        cx: &mut TestAppContext,
    ) {
        let (fixture, cx) = with_echo(cx);
        let plugin = fixture.hello(1, "b", "t-b", cx);
        let _welcome = plugin.try_recv();
        ready(&fixture, 1, true, cx);
        // Connected after it, as the MCP server may be.
        let server = fixture.connect(2, "b", "t-b", cx);

        let outcome = deliver(&fixture, "b", "hello", cx);
        assert!(matches!(plugin.try_recv(), Ok(AppMessage::Message(m)) if m.text == "hello"));
        assert!(server.try_recv().is_err(), "sent twice");
        assert_eq!(*outcome.borrow(), None, "delivered before it was confirmed");
        confirm(&fixture, 1, None, cx);
        assert_eq!(*outcome.borrow(), Some(Ok(())));

        let outcome = deliver(&fixture, "b", "again", cx);
        let _sent = plugin.try_recv();
        confirm(&fixture, 1, Some("no session"), cx);
        assert_eq!(*outcome.borrow(), Some(Err("no session".into())));
    }

    /// Whether a message reached the agent is unknown when the connection
    /// that was to confirm it goes: it is sent again, to the next one.
    #[gpui::test]
    fn an_unconfirmed_message_is_sent_again_when_its_connection_goes(cx: &mut TestAppContext) {
        let (fixture, cx) = with_echo(cx);
        let first = fixture.hello(1, "b", "t-b", cx);
        let _welcome = first.try_recv();
        ready(&fixture, 1, true, cx);
        let outcome = deliver(&fixture, "b", "hello", cx);
        assert!(matches!(first.try_recv(), Ok(AppMessage::Message(_))));
        fixture.close(1, cx);
        assert_eq!(*outcome.borrow(), None);

        let second = fixture.hello(2, "b", "t-b", cx);
        let _welcome = second.try_recv();
        ready(&fixture, 2, true, cx);
        assert!(matches!(second.try_recv(), Ok(AppMessage::Message(m)) if m.text == "hello"));
        confirm(&fixture, 2, None, cx);
        assert_eq!(*outcome.borrow(), Some(Ok(())));
    }

    fn file(
        fixture: &Fixture,
        agent: &str,
        cx: &mut VisualTestContext,
    ) -> Rc<RefCell<Option<Result<FileOutcome, String>>>> {
        let outcome = Rc::new(RefCell::new(None));
        let heard = outcome.clone();
        let mcp = fixture.mcp.clone();
        let op = FileOp::Read {
            path: "/repos/p/a.md".into(),
        };
        cx.update(|_, cx| {
            mcp.file(
                &agent.to_string(),
                op,
                Box::new(move |result, _| *heard.borrow_mut() = Some(result)),
                cx,
            )
        });
        cx.run_until_parked();
        outcome
    }

    /// A file is read or written by the agent's own `harmonium-mcp`, the
    /// newest that says it can, and never by a plugin that does not; with
    /// none, once the agent's session is up.
    #[gpui::test]
    fn a_file_request_goes_to_the_agents_server_and_comes_back(cx: &mut TestAppContext) {
        let (fixture, cx) = with_echo(cx);
        let server = fixture.connect(2, "b", "t-b", cx);
        // Newer, but a plugin, whose hello does not say `files`.
        let plugin = fixture.connect(4, "b", "t-b", cx);
        fixture.mcp.hub.update(cx, |hub, _| {
            hub.conns.get_mut(&4).expect("connected").files = false;
        });
        let _other = fixture.connect(3, "a", "t-a", cx);

        let outcome = file(&fixture, "b", cx);
        let Ok(AppMessage::FileRequest { id, op }) = server.try_recv() else {
            panic!("not asked");
        };
        assert!(matches!(op, FileOp::Read { path } if path == "/repos/p/a.md"));
        assert!(plugin.try_recv().is_err(), "asked the plugin");
        assert_eq!(*outcome.borrow(), None);
        let written = ClientMessage::FileResponse {
            id,
            outcome: FileOutcome::Written,
        };
        // Only the connection asked can answer.
        fixture.event(
            ServerEvent::Received {
                conn: 3,
                message: written.clone(),
            },
            cx,
        );
        assert_eq!(*outcome.borrow(), None, "answered by another agent");
        fixture.event(
            ServerEvent::Received {
                conn: 2,
                message: written,
            },
            cx,
        );
        assert_eq!(*outcome.borrow(), Some(Ok(FileOutcome::Written)));

        let outcome = file(&fixture, "b", cx);
        fixture.close(2, cx);
        assert_eq!(
            *outcome.borrow(),
            Some(Err("the agent's session went away".into()))
        );
        // No session: started, and asked once its server is up.
        let outcome = file(&fixture, "b", cx);
        assert_eq!(*outcome.borrow(), None);
        fixture.workspace.read_with(cx, |workspace, _| {
            let started = workspace.unspawned_terminals.as_deref().unwrap_or_default();
            assert!(started.contains(&"b".to_string()), "not started");
        });
        // Started with a token of its own.
        let token = fixture.mcp.hub.read_with(cx, |hub, _| {
            hub.tokens.borrow().get("b").cloned().expect("a token")
        });
        let again = fixture.connect(5, "b", &token, cx);
        let next = again.try_recv();
        assert!(
            matches!(next, Ok(AppMessage::FileRequest { .. })),
            "{next:?}"
        );
    }

    /// The files an agent's server watches go to it on every connection and
    /// whenever they change; what it says changed reaches the listeners.
    #[gpui::test]
    fn watched_files_are_named_to_the_server_and_changes_heard(cx: &mut TestAppContext) {
        let (fixture, cx) = with_echo(cx);
        let heard = Rc::new(RefCell::new(Vec::new()));
        let hears = heard.clone();
        let mcp = fixture.mcp.clone();
        cx.update(|_, cx| {
            mcp.on_file_changed(
                move |agent, path, _| hears.borrow_mut().push((agent.clone(), path.to_string())),
                cx,
            );
            mcp.watch(&"a".to_string(), vec!["/w/a.md".into()], cx);
        });
        let server = fixture.connect(1, "a", "t-a", cx);
        let watched = |paths: &[&str]| AppMessage::Watch {
            paths: paths.iter().map(|path| path.to_string()).collect(),
        };
        assert_eq!(server.try_recv().ok(), Some(watched(&["/w/a.md"])));
        cx.update(|_, cx| mcp.watch(&"a".to_string(), vec!["/w/b.md".into()], cx));
        assert_eq!(server.try_recv().ok(), Some(watched(&["/w/b.md"])));
        cx.update(|_, cx| mcp.watch(&"a".to_string(), vec!["/w/b.md".into()], cx));
        assert!(server.try_recv().is_err(), "named again unchanged");
        let changed = ClientMessage::FileChanged {
            path: "/w/b.md".into(),
        };
        fixture.event(
            ServerEvent::Received {
                conn: 1,
                message: changed,
            },
            cx,
        );
        assert_eq!(*heard.borrow(), [("a".to_string(), "/w/b.md".to_string())]);
    }

    /// A method registered as internal is answered, but not offered to the
    /// model as a tool.
    #[gpui::test]
    fn an_internal_method_is_answered_but_not_offered(cx: &mut TestAppContext) {
        let (fixture, cx) = Fixture::new(vec![record("a")], cx);
        let mcp = fixture.mcp.clone();
        cx.update(|_, cx| {
            cx.set_global(EchoMcp(mcp.clone()));
            mcp.register_internal("echo", Rc::new(Echo), cx);
        });
        let received = fixture.hello(1, "a", "t-a", cx);
        let Ok(AppMessage::Welcome(welcome)) = received.try_recv() else {
            panic!("no welcome");
        };
        assert!(welcome.tools.is_empty(), "{:?}", welcome.tools);
        fixture.call(1, 3, "echo", serde_json::json!({"x": 1}), cx);
        assert_eq!(response(&received), (3, Ok(serde_json::json!({"x": 1}))));
    }

    #[gpui::test]
    fn a_message_for_a_removed_agent_fails(cx: &mut TestAppContext) {
        let (fixture, cx) = with_echo(cx);
        let outcome = deliver(&fixture, "b", "hello", cx);
        let hub = fixture.mcp.hub.clone();
        cx.update(|_, cx| hub.update(cx, |hub, cx| hub.forget(&"b".to_string(), cx)));
        cx.run_until_parked();
        assert_eq!(*outcome.borrow(), Some(Err("the agent was removed".into())));
    }

    #[gpui::test]
    fn a_message_for_an_agent_without_the_environment_fails(cx: &mut TestAppContext) {
        let mut plain = record("c");
        plain.env_presets.clear();
        let (fixture, cx) = Fixture::new(vec![record("a"), plain], cx);
        let outcome = deliver(&fixture, "c", "hello", cx);
        let error = outcome.borrow().clone().unwrap().unwrap_err();
        assert!(error.contains(ENVIRONMENT), "{error}");
    }

    #[test]
    fn the_environment_points_at_the_config_a_launch_writes() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = state::data_dir().join(format!("mcp-cfg-{}", uuid::Uuid::new_v4().simple()));
        let paths = Paths::new(&dir);
        let agent = AgentInfo {
            id: "1".into(),
            name: "a".into(),
            project: "p".into(),
            project_path: "/p".into(),
            group: None,
            branch: None,
            workdir: "/p".into(),
            preset: None,
            command: "claude".into(),
            env: state::Env::default(),
            env_presets: Vec::new(),
            running: false,
            activity: None,
        };
        assert!(!takes_part(&agent));
        std::fs::create_dir_all(&paths.control).unwrap();
        std::fs::write(&paths.binary, "binary").unwrap();
        write_config(&agent, "t", &paths).unwrap();
        let config = paths.config("1");
        let mode = std::fs::metadata(&config).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "others can read the token");
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        let socket = paths.socket.to_string_lossy().into_owned();
        assert_eq!(
            written["mcpServers"]["harmonium"]["args"],
            serde_json::json!(["--agent", "1", "--token", "t", "--socket", socket])
        );
        let token = paths.token("1");
        let mode = std::fs::metadata(&token).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "others can read the token file");
        assert_eq!(std::fs::read_to_string(&token).unwrap(), "t");
        let provided = environment(&paths);
        let env = provided.with_additions(None).env;
        let names: Vec<&str> = env.vars().iter().map(|var| var.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "HARMONIUM_CONTROL_DIR",
                "HARMONIUM_MCP_CONFIG",
                TOKEN_FILE_VAR,
                SERVER_VAR,
                "HARMONIUM_MCP_SOCKET",
                SHARE_VAR,
            ]
        );
        // Resolved as a launch resolves them: each value evaluated with the
        // ones before it and the agent's own id.
        let vars = crate::launch::resolve_env(
            std::slice::from_ref(&env),
            &[("HARMONIUM_TASK_AGENT_ID".to_string(), "1".to_string())],
        );
        let vars: HashMap<String, String> = vars.env().into_iter().collect();
        let control = paths.control.to_string_lossy().into_owned();
        assert_eq!(Path::new(&vars[CONFIG_VAR]), config, "another config");
        assert_eq!(
            Path::new(&vars[TOKEN_FILE_VAR]),
            token,
            "the server is pointed at another token"
        );
        assert_eq!(vars[CONTROL_VAR], control);
        assert_eq!(Path::new(&vars[SHARE_VAR]), paths.share("1"));
        assert_eq!(vars[SOCKET_VAR], socket);
        // The share holds what the sandbox reads at the control
        // directory's paths, and nothing of any other agent's.
        let share = paths.share("1");
        let mut staged: Vec<String> = walkdir(&share);
        staged.sort();
        assert_eq!(
            staged,
            ["agents/1.json", "agents/1.token", "harmonium-mcp", "sock"]
        );
        assert_eq!(
            std::fs::read(share.join("agents/1.json")).unwrap(),
            std::fs::read(&config).unwrap()
        );
        assert_eq!(std::fs::read(share.join("sock")).unwrap(), b"");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The files under `dir`, by their path from it.
    fn walkdir(dir: &Path) -> Vec<String> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path
                .strip_prefix(dir)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if path.is_dir() {
                found.extend(
                    walkdir(&path)
                        .into_iter()
                        .map(|inner| format!("{name}/{inner}")),
                );
            } else {
                found.push(name);
            }
        }
        found
    }
}
