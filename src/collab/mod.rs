//! Agents messaging each other and asking for new agents.
//!
//! Each collaborating agent's claude runs `harmonium-mcp` as a Claude Code
//! channel; it connects here over a Unix socket (see [`protocol`]). This
//! module routes what arrives, asks the user where it has to, and reaches the
//! rest of harmonium only through [`crate::extension`].

pub mod protocol;
mod server;
mod store;
mod view;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;

use anyhow::Context as _;
use futures::StreamExt as _;
use gpui::{AppContext as _, App, Context, Entity, SharedString, Subscription, Window};
use serde::Serialize;

use crate::dialogs::{ConfirmDialog, ConfirmEvent};
use crate::extension::{
    self, Activity, AgentInfo, AutoAnswer, Extension, Host, LaunchAdditions, ProvidedEnvironment,
    RowDecoration, SpawnOutcome, SpawnRequest, TabContribution,
};
use crate::log;
use crate::state::{self, AgentId};
use crate::workspace::Workspace;

use protocol::{
    AppMessage, ChannelMessage, ClientMessage, ListAgentsResult, ListProjectsResult, Request,
    Scope, SendMessageResult, SpawnAgentResult,
};
use server::{ConnId, ServerEvent};
use store::{LoggedMessage, MessageLog, Parent, Store};
use view::MessagesView;

/// The MCP server's name, which is also the channel's `source`.
const SERVER_NAME: &str = "harmonium";

/// Claude asks whether to load a development channel on every start; this is
/// the option it preselects.
const CHANNEL_PROMPT: &str = "I am using this for local development";

const DECLINED: &str = "declined by user";

pub fn install(workspace: &Entity<Workspace>, window: &mut Window, cx: &mut App) {
    if let Err(error) = start(workspace, window, cx) {
        log::error(format!("collaboration is off: {error:#}"));
    }
}

fn start(workspace: &Entity<Workspace>, window: &mut Window, cx: &mut App) -> anyhow::Result<()> {
    let paths = Paths::new(&state::data_dir());
    std::fs::create_dir_all(&paths.control)?;
    install_binary(&paths.binary)?;
    let mut events = server::listen(&paths.socket)?;
    let tokens = Rc::new(RefCell::new(HashMap::new()));
    let host = Host::new(workspace.downgrade());
    let extension = CollabExtension::new(paths.clone(), tokens.clone());
    let collab = cx.new(|cx| Collab::new(host, paths, tokens, cx));
    workspace.update(cx, |workspace, _| {
        workspace.register_extension(Box::new(extension(collab.clone())))
    });
    let collab = collab.downgrade();
    window
        .spawn(cx, async move |cx| {
            while let Some(event) = events.next().await {
                let handled =
                    collab.update_in(cx, |collab, window, cx| collab.handle(event, window, cx));
                if handled.is_err() {
                    return;
                }
            }
        })
        .detach();
    Ok(())
}

#[derive(Clone)]
struct Paths {
    /// Mounted into sandboxed agents, so it holds everything they need: the
    /// socket and the binary.
    control: PathBuf,
    socket: PathBuf,
    binary: PathBuf,
    store: PathBuf,
    messages: PathBuf,
    /// Each agent's MCP config.
    configs: PathBuf,
}

impl Paths {
    fn new(data_dir: &Path) -> Self {
        let control = data_dir.join("control");
        let own = data_dir.join("collaboration");
        Self {
            socket: control.join("sock"),
            binary: control.join("harmonium-mcp"),
            configs: control.join("agents"),
            control,
            store: own.join("state.json"),
            messages: own.join("messages"),
        }
    }

    fn config(&self, agent: &str) -> PathBuf {
        self.configs.join(format!("{agent}.json"))
    }
}

/// Copy `harmonium-mcp` from beside this executable to where agents can
/// reach it. Through a rename, because an agent may be running the old one.
fn install_binary(to: &Path) -> anyhow::Result<()> {
    let from = std::env::current_exe()?.with_file_name("harmonium-mcp");
    let partial = to.with_extension("partial");
    std::fs::copy(&from, &partial)
        .with_context(|| format!("cannot copy {}", from.display()))?;
    std::fs::rename(&partial, to)?;
    Ok(())
}

/// The environment an agent takes part with. Ticking it does nothing to the
/// command: the user's command names the variables it provides.
const ENVIRONMENT: &str = "collaboration";

/// Every claude flag a session needs to take part, as one variable that
/// stands for all of them.
const FLAGS_VAR: &str = "HARMONIUM_COLLAB_CLAUDE_FLAGS";

/// claude-isol's flags that mount the control directory.
const SANDBOX_VAR: &str = "HARMONIUM_CLAUDE_ISOL_FLAGS";

/// What a command needs to say to take part: claude's flags, and for
/// claude-isol, its own in front of its `--`. Shown in the settings.
pub const AGENT_FLAGS: &str = "$HARMONIUM_COLLAB_CLAUDE_FLAGS";
pub const SANDBOX_FLAGS: &str = "$HARMONIUM_CLAUDE_ISOL_FLAGS";

/// The environment, the same for every agent: what differs between them is
/// filled in from their own `$HARMONIUM_TASK_AGENT_ID` when it is applied.
fn environment(paths: &Paths) -> ProvidedEnvironment {
    let var = |name: &str, value: String, bash: bool| state::EnvVar {
        name: name.into(),
        value,
        bash,
    };
    ProvidedEnvironment {
        name: ENVIRONMENT.into(),
        fixed: state::Env::from_vars([
            var(
                "HARMONIUM_CONTROL_DIR",
                paths.control.to_string_lossy().into_owned(),
                false,
            ),
            // Where `launch` writes it.
            var(
                "HARMONIUM_MCP_CONFIG",
                "$HARMONIUM_CONTROL_DIR/agents/$HARMONIUM_TASK_AGENT_ID.json".into(),
                false,
            ),
            // Each flag in `--flag=value` form: claude's options take any
            // number of values, and spaced out, the task after them would be
            // read as one more.
            var(
                FLAGS_VAR,
                format!(
                    "--mcp-config=$HARMONIUM_MCP_CONFIG \
                     --dangerously-load-development-channels=server:{SERVER_NAME} \
                     --allowedTools=mcp__{SERVER_NAME}"
                ),
                true,
            ),
        ]),
        // An addition rather than fixed: it is claude-isol's, and someone
        // sandboxing another way says something else.
        default_additions: state::Env::from_vars([var(
            SANDBOX_VAR,
            "-v $HARMONIUM_CONTROL_DIR:$HARMONIUM_CONTROL_DIR".into(),
            true,
        )]),
    }
}

fn takes_part(agent: &AgentInfo) -> bool {
    agent.env_presets.iter().any(|name| name == ENVIRONMENT)
}

/// Write the agent's MCP config, token and all, where `$HARMONIUM_MCP_CONFIG`
/// points: in the control directory, which a sandbox mounts anyway, and
/// readable by the user alone — the token is the agent's identity.
fn write_config(agent: &AgentInfo, token: &str, paths: &Paths) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let path = |path: &Path| path.to_string_lossy().into_owned();
    let config = serde_json::json!({
        "mcpServers": {
            SERVER_NAME: {
                "command": path(&paths.binary),
                "args": ["--agent", agent.id, "--token", token, "--socket", path(&paths.socket)],
            }
        }
    });
    std::fs::create_dir_all(&paths.configs)?;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(paths.config(&agent.id))?
        .write_all(config.to_string().as_bytes())
}

struct CollabExtension {
    collab: Entity<Collab>,
    /// Held here rather than read off `collab`: harmonium asks for them
    /// while collaboration may be in the middle of an update of its own —
    /// building a spawn form, say.
    paths: Paths,
    environment: ProvidedEnvironment,
    /// Shared with [`Collab`]: issued here, at launch, checked there.
    tokens: Rc<RefCell<HashMap<AgentId, String>>>,
}

impl CollabExtension {
    /// The extension, once the collaboration it serves exists.
    fn new(
        paths: Paths,
        tokens: Rc<RefCell<HashMap<AgentId, String>>>,
    ) -> impl FnOnce(Entity<Collab>) -> Self {
        move |collab| Self {
            collab,
            environment: environment(&paths),
            paths,
            tokens,
        }
    }
}

impl Extension for CollabExtension {
    fn environments(&self, _cx: &App) -> Vec<ProvidedEnvironment> {
        vec![self.environment.clone()]
    }

    fn launch(&self, agent: &AgentInfo, _cx: &App) -> LaunchAdditions {
        if !takes_part(agent) {
            return LaunchAdditions::default();
        }
        // New with every launch: whatever was running before is gone.
        let token = uuid::Uuid::new_v4().to_string();
        if let Err(error) = write_config(agent, &token, &self.paths) {
            log::error(format!(
                "collaboration: cannot write the config for {}: {error}",
                agent.name
            ));
            return LaunchAdditions::default();
        }
        self.tokens.borrow_mut().insert(agent.id.clone(), token);
        LaunchAdditions {
            auto_answers: vec![AutoAnswer {
                screen_contains: CHANNEL_PROMPT.into(),
                input: "\r".into(),
            }],
        }
    }

    fn agent_removed(&self, agent: &AgentId, cx: &mut App) {
        self.collab.update(cx, |collab, cx| collab.forget(agent, cx));
    }

    fn agent_tabs(&self, agent: &AgentId, cx: &App) -> Vec<TabContribution> {
        let Some(view) = self.collab.read(cx).views.get(agent) else {
            return Vec::new();
        };
        let waiting = view.read(cx).requests.len();
        vec![TabContribution {
            id: "messages".into(),
            title: if waiting == 0 {
                "Messages".into()
            } else {
                format!("Messages ({waiting})").into()
            },
            view: view.clone().into(),
        }]
    }

    fn agent_row(&self, agent: &AgentId, cx: &App) -> RowDecoration {
        let collab = self.collab.read(cx);
        RowDecoration {
            subtitle: collab
                .store
                .parents
                .get(agent)
                .map(|parent| SharedString::from(parent.name.clone())),
            attention: collab
                .views
                .get(agent)
                .is_some_and(|view| !view.read(cx).requests.is_empty()),
            ..RowDecoration::default()
        }
    }

    fn settings_section(
        &self,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<extension::SettingsSection> {
        let current = self.collab.read(cx).store.settings.clone();
        let section = cx.new(|cx| view::SettingsSection::new(&current, window, cx));
        let collab = self.collab.clone();
        Some(extension::SettingsSection {
            view: section.clone().into(),
            save: Box::new(move |cx| {
                let settings = section.read(cx).values(&current, cx);
                collab.update(cx, |collab, _| {
                    collab.store.settings = settings;
                    collab.save();
                });
            }),
        })
    }
}

struct Conn {
    /// Set by a hello whose token checked out.
    agent: Option<AgentId>,
    writer: mpsc::Sender<AppMessage>,
    ready: bool,
}

/// Where a request's answer goes.
#[derive(Clone, Copy, PartialEq)]
struct Reply {
    conn: ConnId,
    id: u64,
}

/// A request waiting on the user, shown in the requester's Messages tab.
struct Pending {
    requester: AgentId,
    reply: Reply,
    _subscription: Option<Subscription>,
}

/// A message waiting for its recipient's session to come up.
struct Undelivered {
    message: ChannelMessage,
    from_project: String,
    to_name: String,
    to_project: String,
    reply: Reply,
}

pub struct Collab {
    host: Host,
    paths: Paths,
    store: Store,
    log: MessageLog,
    tokens: Rc<RefCell<HashMap<AgentId, String>>>,
    conns: HashMap<ConnId, Conn>,
    /// Each agent's current connection.
    agents: HashMap<AgentId, ConnId>,
    undelivered: HashMap<AgentId, Vec<Undelivered>>,
    pending: HashMap<u64, Pending>,
    next_key: u64,
    views: HashMap<AgentId, Entity<MessagesView>>,
}

impl Collab {
    fn new(
        host: Host,
        paths: Paths,
        tokens: Rc<RefCell<HashMap<AgentId, String>>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = Store::load(&paths.store);
        let log = MessageLog::new(paths.messages.clone());
        let views = log
            .agents()
            .into_iter()
            .map(|agent| {
                let messages = log.read(&agent);
                let view =
                    cx.new(|_| MessagesView::new(agent.clone(), host.clone(), messages));
                (agent, view)
            })
            .collect();
        Self {
            host,
            paths,
            store,
            log,
            tokens,
            conns: HashMap::new(),
            agents: HashMap::new(),
            undelivered: HashMap::new(),
            pending: HashMap::new(),
            next_key: 0,
            views,
        }
    }

    fn save(&self) {
        if let Some(dir) = self.paths.store.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(error) = self.store.save(&self.paths.store) {
            log::error(format!("collaboration: cannot save its state: {error}"));
        }
    }

    /// Redraw harmonium: the tabs and rows read what changed here. Deferred,
    /// because this may run inside one of harmonium's own updates.
    fn refresh(&self, cx: &mut Context<Self>) {
        let host = self.host.clone();
        cx.defer(move |cx| host.notify(cx));
        cx.notify();
    }

    fn view(&mut self, agent: &AgentId, cx: &mut Context<Self>) -> Entity<MessagesView> {
        self.views
            .entry(agent.clone())
            .or_insert_with(|| {
                cx.new(|_| MessagesView::new(agent.clone(), self.host.clone(), Vec::new()))
            })
            .clone()
    }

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

    fn handle(&mut self, event: ServerEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            ServerEvent::Connected { conn, writer } => {
                self.conns.insert(
                    conn,
                    Conn {
                        agent: None,
                        writer,
                        ready: false,
                    },
                );
            }
            ServerEvent::Received { conn, message } => self.received(conn, message, window, cx),
            ServerEvent::Closed { conn } => self.closed(conn, cx),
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
            (ClientMessage::Hello { agent, token }, None) => {
                if self.tokens.borrow().get(&agent) != Some(&token) {
                    log::error(format!(
                        "collaboration: connection {conn} has no valid token for agent {agent}"
                    ));
                    self.conns.remove(&conn);
                    return;
                }
                if let Some(conn) = self.conns.get_mut(&conn) {
                    conn.agent = Some(agent.clone());
                }
                self.agents.insert(agent, conn);
            }
            (ClientMessage::Ready, Some(agent)) => {
                if let Some(conn) = self.conns.get_mut(&conn) {
                    conn.ready = true;
                }
                self.deliver_undelivered(&agent, cx);
            }
            (ClientMessage::Request { id, request }, Some(agent)) => {
                self.request(agent, Reply { conn, id }, request, window, cx);
            }
            (_, _) => {
                log::error(format!("collaboration: connection {conn}: out of order"));
            }
        }
    }

    fn closed(&mut self, conn: ConnId, cx: &mut Context<Self>) {
        let Some(closed) = self.conns.remove(&conn) else {
            return;
        };
        if let Some(agent) = closed.agent {
            if self.agents.get(&agent) == Some(&conn) {
                self.agents.remove(&agent);
            }
        }
        // Nobody is left to hear the answer.
        let gone: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.reply.conn == conn)
            .map(|(key, _)| *key)
            .collect();
        for key in gone {
            self.settle(key, cx);
        }
    }

    fn request(
        &mut self,
        agent: AgentId,
        reply: Reply,
        request: Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let agents = self.host.agents(cx);
        let Some(caller) = agents.iter().find(|info| info.id == agent).cloned() else {
            self.answer::<()>(reply, Err("this agent is no longer in harmonium".into()));
            return;
        };
        match request {
            Request::ListAgents(params) => {
                let all = params.scope == Some(Scope::All);
                let agents = agents
                    .iter()
                    .filter(|info| all || info.project_path == caller.project_path)
                    .map(|info| summary(info, &caller))
                    .collect();
                self.answer(reply, Ok(ListAgentsResult { agents }));
            }
            Request::ListProjects => {
                let projects = self
                    .host
                    .projects(cx)
                    .into_iter()
                    .map(|project| protocol::ProjectInfo {
                        name: project.name,
                        path: project.path.to_string_lossy().into_owned(),
                        default_branch: project.default_branch,
                        agent_count: project.agent_count,
                    })
                    .collect();
                self.answer(reply, Ok(ListProjectsResult { projects }));
            }
            Request::SendMessage(params) => {
                let recipient = match find_agent(&agents, &params.to) {
                    Ok(recipient) => recipient.clone(),
                    Err(error) => return self.answer::<()>(reply, Err(error)),
                };
                if recipient.id == caller.id {
                    return self.answer::<()>(reply, Err("that is this agent".into()));
                }
                if !takes_part(&recipient) {
                    return self.answer::<()>(
                        reply,
                        Err(format!(
                            "{} cannot receive messages: it does not have the {ENVIRONMENT} environment",
                            recipient.name
                        )),
                    );
                }
                let message = ChannelMessage {
                    msg_id: format!("m-{}", uuid::Uuid::new_v4().simple()),
                    from: caller.id.clone(),
                    from_name: caller.name.clone(),
                    text: params.text,
                    reply_to: params.reply_to,
                    to_name: Some(recipient.name.clone()),
                };
                if self.store.allowed(&caller.id, &recipient.id, store::now()) {
                    self.deliver(message, caller.project, &recipient, reply, cx);
                } else {
                    self.ask_to_send(message, caller.project, recipient, reply, cx);
                }
            }
            Request::SpawnAgent(params) => {
                let Some(project) = self
                    .host
                    .projects(cx)
                    .into_iter()
                    .find(|project| project.name == params.project)
                else {
                    return self.answer::<()>(
                        reply,
                        Err(format!("no project named {}", params.project)),
                    );
                };
                let workspace = match params.workspace {
                    None | Some(protocol::WorkspaceMode::Auto) => state::WorkspaceMode::Auto,
                    Some(protocol::WorkspaceMode::NewWorktree) => state::WorkspaceMode::NewWorktree,
                    Some(protocol::WorkspaceMode::RepoRoot) => state::WorkspaceMode::RepoRoot,
                };
                let base_branch = params
                    .base_branch
                    .map(|branch| branch.trim().to_string())
                    .unwrap_or_default();
                if !base_branch.is_empty() && workspace == state::WorkspaceMode::RepoRoot {
                    return self.answer::<()>(
                        reply,
                        Err("base_branch needs a new worktree; it cannot be combined with \
                             workspace \"repo_root\""
                            .into()),
                    );
                }
                let spawn = SpawnRequest {
                    project_path: project.path,
                    task: format!(
                        "{}\n\nStarted by agent {} (id {}); it can be reached with send_message.",
                        params.task, caller.name, caller.id
                    ),
                    workspace,
                    base_branch,
                    command: caller.command.clone(),
                    env: caller.env.clone(),
                    env_presets: caller.env_presets.clone(),
                    heading: Some(format!("{} asks for a new agent", caller.name)),
                };
                self.ask_to_spawn(spawn, caller, reply, window, cx);
            }
        }
    }

    fn add_request(
        &mut self,
        requester: &AgentId,
        reply: Reply,
        request: gpui::AnyView,
        subscription: Option<Subscription>,
        cx: &mut Context<Self>,
    ) -> u64 {
        let key = self.next_key;
        self.next_key += 1;
        self.pending.insert(
            key,
            Pending {
                requester: requester.clone(),
                reply,
                _subscription: subscription,
            },
        );
        self.view(requester, cx).update(cx, |view, cx| {
            view.requests.push(view::Request { key, view: request });
            cx.notify();
        });
        self.refresh(cx);
        key
    }

    /// Take a request off the screen, handing back where its answer goes.
    fn settle(&mut self, key: u64, cx: &mut Context<Self>) -> Option<Reply> {
        let pending = self.pending.remove(&key)?;
        if let Some(view) = self.views.get(&pending.requester) {
            view.update(cx, |view, cx| {
                view.requests.retain(|request| request.key != key);
                cx.notify();
            });
        }
        self.refresh(cx);
        Some(pending.reply)
    }

    fn ask_to_send(
        &mut self,
        message: ChannelMessage,
        from_project: String,
        recipient: AgentInfo,
        reply: Reply,
        cx: &mut Context<Self>,
    ) {
        let hours = self.store.settings.ask_again_hours;
        let detail = if hours == 0 {
            "You are asked for every message.".to_string()
        } else {
            format!("Allowing it lets {} message {} for {hours} hours.", message.from_name, recipient.name)
        };
        let dialog = cx.new(|cx| {
            ConfirmDialog::new(
                format!(
                    "{} wants to message {}:\n\n{}",
                    message.from_name, recipient.name, message.text
                ),
                Some(detail.into()),
                "Allow",
                None,
                cx,
            )
        });
        let key = self.next_key;
        let requester = message.from.clone();
        let subscription = cx.subscribe(&dialog, move |this, _, event: &ConfirmEvent, cx| {
            let Some(reply) = this.settle(key, cx) else {
                return;
            };
            match event {
                ConfirmEvent::Confirm => {
                    this.store.allow(&message.from, &recipient.id, store::now());
                    this.save();
                    this.deliver(message.clone(), from_project.clone(), &recipient, reply, cx);
                }
                ConfirmEvent::Cancel => {
                    this.answer::<()>(reply, Err(DECLINED.into()));
                    // Kept where the sender's messages are, marked, so it
                    // does not look as if it had never been written.
                    let logged = LoggedMessage {
                        at: store::now(),
                        msg_id: message.msg_id.clone(),
                        from: message.from.clone(),
                        from_name: message.from_name.clone(),
                        from_project: from_project.clone(),
                        to: recipient.id.clone(),
                        to_name: recipient.name.clone(),
                        to_project: recipient.project.clone(),
                        text: message.text.clone(),
                        rejected: true,
                    };
                    let sender = logged.from.clone();
                    this.record(logged, &[sender], cx);
                }
            }
        });
        self.add_request(&requester, reply, dialog.into(), Some(subscription), cx);
    }

    fn ask_to_spawn(
        &mut self,
        request: SpawnRequest,
        caller: AgentInfo,
        reply: Reply,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = self.next_key;
        let this = cx.entity().downgrade();
        let parent = Parent {
            id: caller.id.clone(),
            name: caller.name.clone(),
        };
        let done = Box::new(move |outcome: SpawnOutcome, cx: &mut App| {
            let _ = this.update(cx, |this, cx| this.spawned(key, parent, outcome, cx));
        });
        let Some(form) = self.host.spawn_form(request, done, window, cx) else {
            return self.answer::<()>(reply, Err("harmonium is shutting down".into()));
        };
        self.add_request(&caller.id, reply, form, None, cx);
    }

    fn spawned(&mut self, key: u64, parent: Parent, outcome: SpawnOutcome, cx: &mut Context<Self>) {
        let Some(reply) = self.settle(key, cx) else {
            return;
        };
        match outcome {
            SpawnOutcome::Spawned { agent, name } => {
                self.store.parents.insert(agent.clone(), parent);
                self.save();
                self.answer(reply, Ok(SpawnAgentResult { agent_id: agent, name }));
            }
            SpawnOutcome::Cancelled => self.answer::<()>(reply, Err(DECLINED.into())),
        }
    }

    /// Send now if the recipient is listening, otherwise start it and send
    /// once it is.
    fn deliver(
        &mut self,
        message: ChannelMessage,
        from_project: String,
        recipient: &AgentInfo,
        reply: Reply,
        cx: &mut Context<Self>,
    ) {
        let undelivered = Undelivered {
            message,
            from_project,
            to_name: recipient.name.clone(),
            to_project: recipient.project.clone(),
            reply,
        };
        let listening = self
            .agents
            .get(&recipient.id)
            .and_then(|conn| self.conns.get(conn))
            .is_some_and(|conn| conn.ready);
        if listening {
            self.hand_over(&recipient.id, undelivered, cx);
            return;
        }
        self.undelivered
            .entry(recipient.id.clone())
            .or_default()
            .push(undelivered);
        let host = self.host.clone();
        let agent = recipient.id.clone();
        cx.defer(move |cx| host.start_agent(&agent, cx));
    }

    fn deliver_undelivered(&mut self, agent: &AgentId, cx: &mut Context<Self>) {
        for undelivered in self.undelivered.remove(agent).unwrap_or_default() {
            self.hand_over(agent, undelivered, cx);
        }
    }

    fn hand_over(&mut self, to: &AgentId, undelivered: Undelivered, cx: &mut Context<Self>) {
        let Some(conn) = self.agents.get(to).copied() else {
            return;
        };
        let Undelivered {
            message,
            from_project,
            to_name,
            to_project,
            reply,
        } = undelivered;
        let logged = LoggedMessage {
            at: store::now(),
            msg_id: message.msg_id.clone(),
            from: message.from.clone(),
            from_name: message.from_name.clone(),
            from_project,
            to: to.clone(),
            to_name,
            to_project,
            text: message.text.clone(),
            rejected: false,
        };
        let msg_id = message.msg_id.clone();
        self.send(conn, AppMessage::Message(message));
        self.answer(reply, Ok(SendMessageResult { msg_id }));
        let agents = [logged.from.clone(), logged.to.clone()];
        self.record(logged, &agents, cx);
    }

    /// Write a message into these agents' logs and Messages tabs.
    fn record(&mut self, logged: LoggedMessage, agents: &[AgentId], cx: &mut Context<Self>) {
        for agent in agents {
            if let Err(error) = self.log.append(agent, &logged) {
                log::error(format!("collaboration: cannot log a message: {error}"));
            }
            let logged = logged.clone();
            self.view(agent, cx).update(cx, |view, cx| {
                view.log.push(logged);
                cx.notify();
            });
        }
        self.refresh(cx);
    }

    fn forget(&mut self, agent: &AgentId, cx: &mut Context<Self>) {
        let theirs: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, pending)| &pending.requester == agent)
            .map(|(key, _)| *key)
            .collect();
        for key in theirs {
            self.settle(key, cx);
        }
        for undelivered in self.undelivered.remove(agent).unwrap_or_default() {
            self.answer::<()>(undelivered.reply, Err("the agent was removed".into()));
        }
        self.tokens.borrow_mut().remove(agent);
        let _ = std::fs::remove_file(self.paths.config(agent));
        self.views.remove(agent);
        self.log.remove(agent);
        self.store.forget(agent);
        self.save();
        self.refresh(cx);
    }
}

/// An agent by id, or by a name only one agent has.
/// An agent as `list_agents` reports it to `caller`.
fn summary(info: &AgentInfo, caller: &AgentInfo) -> protocol::AgentInfo {
    protocol::AgentInfo {
        id: info.id.clone(),
        name: info.name.clone(),
        project: info.project.clone(),
        branch: info.branch.clone(),
        status: Some(if info.running { "running" } else { "stopped" }.into()),
        activity: info.activity.map(|activity| match activity {
            Activity::Working => protocol::Activity::Working,
            Activity::Waiting => protocol::Activity::Waiting,
            Activity::Done => protocol::Activity::Done,
        }),
        is_self: info.id == caller.id,
    }
}

fn find_agent<'a>(agents: &'a [AgentInfo], wanted: &str) -> Result<&'a AgentInfo, String> {
    if let Some(agent) = agents.iter().find(|agent| agent.id == wanted) {
        return Ok(agent);
    }
    let named: Vec<&AgentInfo> = agents.iter().filter(|agent| agent.name == wanted).collect();
    match named.as_slice() {
        [agent] => Ok(agent),
        [] => Err(format!("no agent {wanted}; list_agents has their ids")),
        _ => Err(format!("several agents are named {wanted}; use the id")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialogs::{NewAgentDialog, NewAgentEvent};
    use crate::state::{AgentRecord, ProjectRecord, StateFile};
    use crate::workspace::WindowRoot;
    use gpui::{TestAppContext, VisualTestContext};
    use protocol::{SendMessageParams, SpawnAgentParams};

    struct Fixture {
        workspace: Entity<Workspace>,
        collab: Entity<Collab>,
    }

    fn record(id: &str) -> AgentRecord {
        AgentRecord {
            id: id.into(),
            name: format!("agent-{id}"),
            description: String::new(),
            workdir: "/repos/p".into(),
            branch: None,
            command: Some("claude".into()),
            resume_command: None,
            env: state::Env::default(),
            terminals: Vec::new(),
            env_presets: vec![ENVIRONMENT.into()],
            group: None,
        }
    }

    /// A window with agents `a` and `b` in one project, collaboration
    /// registered on it, and both agents holding the token `t-<id>`. No
    /// socket: events are handed to [`Collab::handle`] directly.
    fn fixture(cx: &mut TestAppContext) -> (Fixture, &mut VisualTestContext) {
        cx.update(|cx| gpui_component::init(cx));
        let dir = state::data_dir().join(format!("collab-{}", uuid::Uuid::new_v4().simple()));
        let (state_file, mut state) =
            StateFile::load_from(dir.join("state.json")).expect("a state file of its own");
        let mut project = ProjectRecord::new("/repos/p".into());
        project.agents = vec![record("a"), record("b")];
        state.projects = vec![project];
        let holder = Rc::new(RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let workspace = cx.new(|cx| Workspace::new(state, state_file, window, cx));
            let tokens = Rc::new(RefCell::new(HashMap::from([
                ("a".to_string(), "t-a".to_string()),
                ("b".to_string(), "t-b".to_string()),
            ])));
            let host = Host::new(workspace.downgrade());
            let paths = Paths::new(&dir);
            let extension = CollabExtension::new(paths.clone(), tokens.clone());
            let collab = cx.new(|cx| Collab::new(host, paths, tokens, cx));
            workspace.update(cx, |workspace, _| {
                workspace.register_extension(Box::new(extension(collab.clone())))
            });
            *keep.borrow_mut() = Some(Fixture {
                workspace: workspace.clone(),
                collab,
            });
            let root = cx.new(|_| WindowRoot::new(workspace));
            gpui_component::Root::new(root, window, cx)
        });
        let fixture = holder.borrow_mut().take().expect("built");
        (fixture, cx)
    }

    fn event(fixture: &Fixture, event: ServerEvent, cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            fixture
                .collab
                .update(cx, |collab, cx| collab.handle(event, window, cx))
        });
        cx.run_until_parked();
    }

    fn connect(
        fixture: &Fixture,
        conn: ConnId,
        agent: &str,
        token: &str,
        cx: &mut VisualTestContext,
    ) -> mpsc::Receiver<AppMessage> {
        let (writer, received) = mpsc::channel();
        event(fixture, ServerEvent::Connected { conn, writer }, cx);
        let hello = ClientMessage::Hello {
            agent: agent.into(),
            token: token.into(),
        };
        event(fixture, ServerEvent::Received { conn, message: hello }, cx);
        event(
            fixture,
            ServerEvent::Received {
                conn,
                message: ClientMessage::Ready,
            },
            cx,
        );
        received
    }

    fn request(fixture: &Fixture, conn: ConnId, id: u64, request: Request, cx: &mut VisualTestContext) {
        let message = ClientMessage::Request { id, request };
        event(fixture, ServerEvent::Received { conn, message }, cx);
    }

    fn say(to: &str, text: &str) -> Request {
        Request::SendMessage(SendMessageParams {
            to: to.into(),
            text: text.into(),
            reply_to: None,
        })
    }

    /// The approval waiting in `agent`'s Messages tab.
    fn waiting(fixture: &Fixture, agent: &str, cx: &mut VisualTestContext) -> Option<gpui::AnyView> {
        fixture.collab.read_with(cx, |collab, cx| {
            let view = collab.views.get(agent)?;
            view.read(cx).requests.first().map(|request| request.view.clone())
        })
    }

    fn answer(fixture: &Fixture, agent: &str, confirm: bool, cx: &mut VisualTestContext) {
        let dialog = waiting(fixture, agent, cx)
            .expect("a request waiting")
            .downcast::<ConfirmDialog>()
            .expect("a message approval");
        dialog.update(cx, |_, cx| {
            cx.emit(if confirm {
                ConfirmEvent::Confirm
            } else {
                ConfirmEvent::Cancel
            })
        });
        cx.run_until_parked();
    }

    fn response(received: &mpsc::Receiver<AppMessage>) -> (u64, Result<serde_json::Value, String>) {
        match received.try_recv().expect("an answer") {
            AppMessage::Response { id, result, error } => {
                (id, error.map_or_else(|| Ok(result.unwrap_or_default()), Err))
            }
            other => panic!("expected a response, got {other:?}"),
        }
    }

    #[gpui::test]
    fn a_first_message_waits_for_the_user_and_later_ones_do_not(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        let a = connect(&fixture, 1, "a", "t-a", cx);
        let b = connect(&fixture, 2, "b", "t-b", cx);

        request(&fixture, 1, 7, say("b", "hello"), cx);
        assert!(a.try_recv().is_err(), "answered before the user was asked");
        assert!(b.try_recv().is_err(), "delivered before the user was asked");
        let row = fixture
            .workspace
            .read_with(cx, |workspace, cx| workspace.extension_row(&"a".to_string(), cx));
        assert!(row.attention, "the asking agent's row does not say so");

        answer(&fixture, "a", true, cx);
        let (id, result) = response(&a);
        assert_eq!(id, 7);
        let msg_id = result.expect("delivered")["msg_id"].as_str().unwrap().to_string();
        match b.try_recv().expect("the message") {
            AppMessage::Message(message) => {
                assert_eq!((message.from.as_str(), message.text.as_str()), ("a", "hello"));
                assert_eq!(message.msg_id, msg_id);
            }
            other => panic!("expected a message, got {other:?}"),
        }
        assert!(waiting(&fixture, "a", cx).is_none(), "the approval stayed up");

        request(&fixture, 1, 8, say("agent-b", "again"), cx);
        assert_eq!(response(&a).0, 8, "a second message asked again");
        assert!(matches!(b.try_recv(), Ok(AppMessage::Message(_))));
        // The reverse direction is a pair of its own.
        request(&fixture, 2, 9, say("a", "back"), cx);
        assert!(waiting(&fixture, "b", cx).is_some());
        fixture.collab.read_with(cx, |collab, cx| {
            assert_eq!(collab.views["b"].read(cx).log.len(), 2, "b's log has both of a's");
        });
    }

    #[gpui::test]
    fn a_declined_message_is_an_error_and_is_not_delivered(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        let a = connect(&fixture, 1, "a", "t-a", cx);
        let b = connect(&fixture, 2, "b", "t-b", cx);
        request(&fixture, 1, 1, say("b", "hello"), cx);
        answer(&fixture, "a", false, cx);
        assert_eq!(response(&a), (1, Err(DECLINED.to_string())));
        assert!(b.try_recv().is_err());
        fixture.collab.read_with(cx, |collab, cx| {
            let log = &collab.views["a"].read(cx).log;
            assert_eq!(log.len(), 1, "the sender's tab keeps it");
            assert!(log[0].rejected);
            assert_eq!(log[0].text, "hello");
            assert_eq!(log[0].to_project, "p", "the project it was meant for is kept");
            assert!(
                collab.views.get("b").is_none_or(|view| view.read(cx).log.is_empty()),
                "it never reached b"
            );
            assert_eq!(collab.log.read("a"), log.clone(), "and it outlasts the run");
        });
        // Declining is for this message only.
        request(&fixture, 1, 2, say("b", "hello?"), cx);
        assert!(waiting(&fixture, "a", cx).is_some());
    }

    #[gpui::test]
    fn a_connection_without_the_agents_token_is_dropped(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        let forged = connect(&fixture, 1, "a", "t-b", cx);
        request(&fixture, 1, 1, Request::ListProjects, cx);
        assert!(forged.try_recv().is_err(), "a forged connection was answered");
        fixture.collab.read_with(cx, |collab, _| {
            assert!(!collab.agents.contains_key("a"));
        });
    }

    #[gpui::test]
    fn an_answer_nobody_waits_for_any_more_is_taken_down(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        let _a = connect(&fixture, 1, "a", "t-a", cx);
        request(&fixture, 1, 1, say("b", "hello"), cx);
        event(&fixture, ServerEvent::Closed { conn: 1 }, cx);
        assert!(waiting(&fixture, "a", cx).is_none());
    }

    #[gpui::test]
    fn a_spawn_request_is_the_spawn_form_with_the_callers_command(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        let a = connect(&fixture, 1, "a", "t-a", cx);
        let spawn = Request::SpawnAgent(SpawnAgentParams {
            project: "p".into(),
            task: "write the tests".into(),
            workspace: Some(protocol::WorkspaceMode::NewWorktree),
            base_branch: Some("session-collaboration".into()),
        });
        request(&fixture, 1, 3, spawn, cx);
        let form = waiting(&fixture, "a", cx)
            .expect("the form in a's tab")
            .downcast::<NewAgentDialog>()
            .expect("the spawn form");
        form.read_with(cx, |form, cx| {
            assert!(form.task(cx).starts_with("write the tests"));
            assert!(form.task(cx).contains("agent-a"), "the task does not say who asked");
            assert_eq!(form.overrides(cx).0, "claude");
            assert_eq!(form.workspace_mode, state::WorkspaceMode::NewWorktree);
            assert_eq!(form.base_branch(cx).as_deref(), Some("session-collaboration"));
            assert_eq!(form.preset, None);
        });
        assert!(a.try_recv().is_err());
        form.update(cx, |_, cx| cx.emit(NewAgentEvent::Cancel));
        cx.run_until_parked();
        assert_eq!(response(&a), (3, Err(DECLINED.to_string())));
        assert!(waiting(&fixture, "a", cx).is_none());
    }

    #[gpui::test]
    fn a_base_branch_in_the_repository_root_is_refused(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        let a = connect(&fixture, 1, "a", "t-a", cx);
        let spawn = Request::SpawnAgent(SpawnAgentParams {
            project: "p".into(),
            task: "write the tests".into(),
            workspace: Some(protocol::WorkspaceMode::RepoRoot),
            base_branch: Some("session-collaboration".into()),
        });
        request(&fixture, 1, 3, spawn, cx);
        let (id, result) = response(&a);
        assert_eq!(id, 3);
        assert!(result.unwrap_err().contains("repo_root"));
        assert!(waiting(&fixture, "a", cx).is_none(), "no form for a refused request");
    }

    #[gpui::test]
    fn agents_are_listed_from_the_callers_project_by_default(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        let a = connect(&fixture, 1, "a", "t-a", cx);
        request(&fixture, 1, 1, Request::ListAgents(Default::default()), cx);
        let (_, result) = response(&a);
        let listed: ListAgentsResult = serde_json::from_value(result.unwrap()).unwrap();
        let ids: Vec<(&str, bool)> = listed
            .agents
            .iter()
            .map(|agent| (agent.id.as_str(), agent.is_self))
            .collect();
        assert_eq!(ids, [("a", true), ("b", false)]);
    }

    #[test]
    fn only_agents_with_the_environment_take_part() {
        let mut agent = agent("1", "a", "claude");
        assert!(!takes_part(&agent));
        agent.env_presets = vec!["gpu".into(), ENVIRONMENT.into()];
        assert!(takes_part(&agent));
    }

    fn agent(id: &str, name: &str, command: &str) -> AgentInfo {
        AgentInfo {
            id: id.into(),
            name: name.into(),
            project: "p".into(),
            project_path: "/p".into(),
            branch: None,
            command: command.into(),
            env: state::Env::default(),
            env_presets: Vec::new(),
            running: false,
            activity: None,
        }
    }

    #[test]
    fn list_agents_reports_activity_beside_status() {
        let caller = agent("1", "a", "claude");
        let mut other = agent("2", "b", "claude");
        other.running = true;
        let summary_of = |other: &AgentInfo| summary(other, &caller);
        assert_eq!(summary_of(&other).status.as_deref(), Some("running"));
        assert_eq!(summary_of(&other).activity, None, "cannot tell");
        for (activity, reported) in [
            (Activity::Working, protocol::Activity::Working),
            (Activity::Waiting, protocol::Activity::Waiting),
            (Activity::Done, protocol::Activity::Done),
        ] {
            other.activity = Some(activity);
            assert_eq!(summary_of(&other).activity, Some(reported));
        }
        assert!(summary(&caller, &caller).is_self);
        assert!(!summary_of(&other).is_self);
    }

    #[test]
    fn agents_are_found_by_id_or_by_a_unique_name() {
        let agents = [agent("1", "a", "claude"), agent("2", "b", "claude"), agent("3", "b", "claude")];
        assert_eq!(find_agent(&agents, "1").unwrap().id, "1");
        assert_eq!(find_agent(&agents, "a").unwrap().id, "1");
        assert!(find_agent(&agents, "b").is_err());
        assert!(find_agent(&agents, "c").is_err());
    }

    #[test]
    fn the_environment_points_at_the_config_a_launch_writes() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = state::data_dir().join(format!("collab-cfg-{}", uuid::Uuid::new_v4().simple()));
        let paths = Paths::new(&dir);
        write_config(&agent("1", "a", "claude"), "t", &paths).unwrap();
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
        let provided = environment(&paths);
        let env = provided.with_additions(None).env;
        let names: Vec<&str> = env.vars().iter().map(|var| var.name.as_str()).collect();
        assert_eq!(
            names,
            ["HARMONIUM_CONTROL_DIR", "HARMONIUM_MCP_CONFIG", FLAGS_VAR, SANDBOX_VAR]
        );
        assert_eq!(provided.fixed.bash_names(), [FLAGS_VAR]);
        assert_eq!(provided.default_additions.bash_names(), [SANDBOX_VAR]);
        assert_eq!(AGENT_FLAGS, format!("${FLAGS_VAR}"));
        assert_eq!(SANDBOX_FLAGS, format!("${SANDBOX_VAR}"));
        assert_eq!(
            env.vars()[3].value,
            "-v $HARMONIUM_CONTROL_DIR:$HARMONIUM_CONTROL_DIR"
        );
        // Run as harmonium runs it, with the program printing what it was
        // given in its place: values filled in against the ones before them
        // and the agent's own id, the flags written into the command, bash
        // reading it.
        let control = paths.control.to_string_lossy().into_owned();
        let config_path = env.vars()[1]
            .value
            .replace("$HARMONIUM_CONTROL_DIR", &control)
            .replace("$HARMONIUM_TASK_AGENT_ID", "1");
        assert_eq!(Path::new(&config_path), config, "the environment names another file");
        let vars: Vec<(String, String)> = vec![
            ("HARMONIUM_CONTROL_DIR".into(), control),
            ("HARMONIUM_MCP_CONFIG".into(), config_path),
            (FLAGS_VAR.into(), env.vars()[2].value.clone()),
        ];
        let (program, args) = crate::workspace::bash_command(
            &format!("printf '%s\\n' {AGENT_FLAGS}"),
            &[FLAGS_VAR.to_string()],
            &vars,
        );
        let output = std::process::Command::new(program)
            .args(args)
            .arg("--continue")
            .envs(vars)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().lines().collect::<Vec<_>>(),
            [
                format!("--mcp-config={}", config.display()),
                "--dangerously-load-development-channels=server:harmonium".into(),
                "--allowedTools=mcp__harmonium".into(),
                "--continue".to_string(),
            ]
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
