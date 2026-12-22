//! Agents messaging each other and asking for new agents.
//!
//! Built on [`crate::mcp`]: the tools in [`tools`] are served to every agent
//! with its environment, and messages go out through it. This module asks
//! the user where it has to and reaches the rest of harmonium only through
//! [`crate::extension`].

mod merged;
mod store;
mod tools;
mod view;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::{App, AppContext as _, Context, Entity, SharedString, Subscription, Window};

use crate::extension::{
    self, AgentInfo, AgentTabKind, ConfirmDialog, ConfirmEvent, Extension, Host, RowDecoration,
    SpawnOutcome, SpawnRequest, TabLabel, TabView, WorkspaceEvent,
};
use crate::log;
use crate::mcp::{self, protocol::ChannelMessage, Call, ConnId, Mcp, Reply};
use crate::state::{self, AgentId};

use store::{EntryKind, LoggedMessage, MessageLog, Parent, Store};
use tools::{
    CloseAfterMergeResult, ListAgentsResult, ListProjectsResult, Request, Scope, SendMessageResult,
    SpawnAgentResult,
};
use view::MessagesView;

const DECLINED: &str = "declined by user";

/// The id of the Messages tab, see [`Host::select_tab`].
const MESSAGES_TAB: &str = "messages";

pub fn install(host: &Host, mcp: &Mcp, cx: &mut App) {
    let collab = new(host, mcp, Paths::new(&state::data_dir()), cx);
    host.register_extension(CollabExtension::new(collab, host.clone()), cx);
}

fn new(host: &Host, mcp: &Mcp, paths: Paths, cx: &mut App) -> Entity<Collab> {
    let collab = cx.new(|cx| Collab::new(host.clone(), mcp.clone(), paths, cx));
    let forgets = collab.clone();
    host.subscribe(cx, move |event, cx| match event {
        WorkspaceEvent::AgentRemoved { agent } => {
            forgets.update(cx, |collab, cx| collab.forget(agent, cx));
        }
        WorkspaceEvent::ProjectRemoved { path } => forgets.update(cx, |collab, _| {
            collab.store.forget_project(path);
            collab.save();
        }),
        WorkspaceEvent::GroupRemoved { group } => forgets.update(cx, |collab, _| {
            collab.store.forget_group(group);
            collab.save();
        }),
        _ => {}
    })
    .detach();
    mcp.register(
        Rc::new(CollabTools {
            collab: collab.clone(),
        }),
        cx,
    );
    collab
}

#[derive(Clone)]
struct Paths {
    store: PathBuf,
    messages: PathBuf,
}

impl Paths {
    fn new(data_dir: &Path) -> Self {
        let own = data_dir.join("collaboration");
        Self {
            store: own.join("state.json"),
            messages: own.join("messages"),
        }
    }
}

struct CollabTools {
    collab: Entity<Collab>,
}

impl mcp::Tools for CollabTools {
    fn instructions(&self) -> String {
        tools::INSTRUCTIONS.into()
    }

    fn tools(&self) -> Vec<mcp::protocol::Tool> {
        tools::tools()
    }

    fn call(&self, call: Call, window: &mut Window, cx: &mut App) {
        self.collab
            .update(cx, |collab, cx| collab.request(call, window, cx));
    }

    fn hung_up(&self, conn: ConnId, cx: &mut App) {
        self.collab
            .update(cx, |collab, cx| collab.hung_up(conn, cx));
    }
}

struct CollabExtension {
    collab: Entity<Collab>,
    host: Host,
}

impl CollabExtension {
    fn new(collab: Entity<Collab>, host: Host) -> Self {
        Self { collab, host }
    }
}

impl Extension for CollabExtension {
    fn agent_tab_kinds(&self) -> Vec<AgentTabKind> {
        let (labels, opens) = (self.collab.clone(), self.collab.clone());
        vec![AgentTabKind {
            id: MESSAGES_TAB.into(),
            // Only an agent that has sent or received something, or has a
            // request waiting, has the tab.
            label: Box::new(move |agent, cx| {
                let waiting = labels.read(cx).views.get(agent)?.read(cx).requests.len();
                Some(TabLabel {
                    title: "Messages".into(),
                    badge: (waiting > 0).then(|| u32::try_from(waiting).unwrap_or(u32::MAX)),
                    attention: waiting > 0,
                })
            }),
            open: Box::new(move |agent, _window, cx| {
                let view = opens.update(cx, |collab, cx| collab.view(agent, cx));
                TabView {
                    focus: Some(view.read(cx).focus.clone()),
                    view: view.into(),
                    edits: None,
                    search: None,
                }
            }),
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
        }
    }

    fn agent_form_section(
        &self,
        form: &extension::AgentForm,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<extension::FormSection> {
        // Nothing of this extension is read here: an agent's spawn request
        // opens its form while this extension is busy with the request.
        let me = store::Member {
            agent: store::Target::Agent {
                id: form.agent.clone(),
                project: form.project_path.clone(),
            },
            group: form.group.clone(),
        };
        let (host, collab) = (self.host.clone(), self.collab.clone());
        let project = form.project_path.clone();
        let view = cx.new(|cx| view::PermissionsView::new(&host, collab, me, project, window, cx));
        Some(extension::FormSection {
            title: "Messaging".into(),
            view: view.clone().into(),
            save: Rc::new(move |_, cx| view.update(cx, |view, cx| view.save(cx))),
        })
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
            title: "Collaboration".into(),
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

/// A request waiting on the user, shown in the requester's Messages tab.
struct Pending {
    requester: AgentId,
    reply: Reply,
    _subscription: Option<Subscription>,
}

pub struct Collab {
    host: Host,
    mcp: Mcp,
    paths: Paths,
    store: Store,
    log: MessageLog,
    pending: HashMap<u64, Pending>,
    next_key: u64,
    views: HashMap<AgentId, Entity<MessagesView>>,
}

impl LoggedMessage {
    /// `message`, from `from_project`, as delivered to `recipient` now.
    fn new(message: &ChannelMessage, from_project: String, recipient: &AgentInfo) -> Self {
        Self {
            at: store::now(),
            msg_id: message.msg_id.clone(),
            from: message.from.clone(),
            from_name: message.from_name.clone(),
            from_project,
            to: recipient.id.clone(),
            to_name: recipient.name.clone(),
            to_project: recipient.project.clone(),
            text: message.text.clone(),
            reply_to: message.reply_to.clone(),
            rejected: false,
            kind: EntryKind::Message,
        }
    }

    /// An entry from `agent` to no one yet, for what is not a message.
    fn from_agent(agent: &AgentInfo) -> Self {
        Self {
            at: store::now(),
            msg_id: String::new(),
            from: agent.id.clone(),
            from_name: agent.name.clone(),
            from_project: agent.project.clone(),
            to: AgentId::new(),
            to_name: String::new(),
            to_project: String::new(),
            text: String::new(),
            reply_to: None,
            rejected: false,
            kind: EntryKind::Message,
        }
    }
}

impl Collab {
    fn new(host: Host, mcp: Mcp, paths: Paths, cx: &mut Context<Self>) -> Self {
        let store = Store::load(&paths.store);
        let log = MessageLog::new(paths.messages.clone());
        let views = log
            .agents()
            .into_iter()
            .map(|agent| {
                let messages = log.read(&agent);
                let view =
                    cx.new(|cx| MessagesView::new(agent.clone(), host.clone(), messages, cx));
                (agent, view)
            })
            .collect();
        Self {
            host,
            mcp,
            paths,
            store,
            log,
            pending: HashMap::new(),
            next_key: 0,
            views,
        }
    }

    fn save(&self) {
        if let Err(error) = self.store.save(&self.paths.store) {
            log::error(format!("collaboration: cannot save its state: {error:#}"));
        }
    }

    /// Redraw harmonium: the tabs and rows read what changed here.
    fn refresh(&self, cx: &mut Context<Self>) {
        self.host.notify(cx);
        cx.notify();
    }

    fn view(&mut self, agent: &AgentId, cx: &mut Context<Self>) -> Entity<MessagesView> {
        self.views
            .entry(agent.clone())
            .or_insert_with(|| {
                cx.new(|cx| MessagesView::new(agent.clone(), self.host.clone(), Vec::new(), cx))
            })
            .clone()
    }

    fn answer<T: serde::Serialize>(
        &self,
        reply: Reply,
        result: Result<T, String>,
        cx: &mut Context<Self>,
    ) {
        self.mcp.answer(reply, result, cx);
    }

    /// Nobody is left to hear the answers to what came in over `conn`.
    fn hung_up(&mut self, conn: ConnId, cx: &mut Context<Self>) {
        self.settle_where(|pending| pending.reply.conn == conn, cx);
    }

    /// Take every request `which` picks off the screen, unanswered.
    fn settle_where(&mut self, which: impl Fn(&Pending) -> bool, cx: &mut Context<Self>) {
        let keys: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, pending)| which(pending))
            .map(|(key, _)| *key)
            .collect();
        for key in keys {
            self.settle(key, cx);
        }
    }

    fn request(&mut self, call: Call, window: &mut Window, cx: &mut Context<Self>) {
        let Call {
            caller,
            tool,
            params,
            reply,
        } = call;
        let request = match Request::parse(&tool, params) {
            Ok(request) => request,
            Err(error) => return self.answer::<()>(reply, Err(error), cx),
        };
        match request {
            Request::ListAgents(params) => {
                let all = params.scope == Some(Scope::All);
                let agents = self
                    .host
                    .agents(cx)
                    .iter()
                    .filter(|info| all || info.project_path == caller.project_path)
                    .map(|info| summary(info, &caller))
                    .collect();
                self.answer(reply, Ok(ListAgentsResult { agents }), cx);
            }
            Request::ListProjects => {
                let projects = self.host.projects(cx).into_iter().map(Into::into).collect();
                self.answer(reply, Ok(ListProjectsResult { projects }), cx);
            }
            Request::SendMessage(params) => {
                let recipient = match find_agent(&self.host.agents(cx), &params.to) {
                    Ok(recipient) => recipient.clone(),
                    Err(error) => return self.answer::<()>(reply, Err(error), cx),
                };
                if recipient.id == caller.id {
                    return self.answer::<()>(reply, Err("that is this agent".into()), cx);
                }
                let message = ChannelMessage {
                    msg_id: format!("m-{}", uuid::Uuid::new_v4().simple()),
                    from: caller.id.clone(),
                    from_name: caller.name.clone(),
                    text: params.text,
                    reply_to: params.reply_to,
                    to_name: Some(recipient.name.clone()),
                };
                if !mcp::takes_part(&recipient) {
                    // Said now rather than after asking the user to allow
                    // a message that cannot be delivered.
                    return self.deliver(message, caller.project, &recipient, None, reply, cx);
                }
                let permission =
                    self.store
                        .take_permission(&member(&caller), &member(&recipient), store::now());
                match permission {
                    Some(used) => {
                        if used.is_some() {
                            self.save();
                        }
                        self.deliver(message, caller.project, &recipient, used, reply, cx);
                    }
                    None => self.ask_to_send(message, &caller, recipient, reply, cx),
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
                        cx,
                    );
                };
                let workspace = params.workspace.map(Into::into).unwrap_or_default();
                let base_branch = params
                    .base_branch
                    .map(|branch| branch.trim().to_string())
                    .unwrap_or_default();
                if !base_branch.is_empty() && workspace == state::WorkspaceMode::RepoRoot {
                    return self.answer::<()>(
                        reply,
                        Err(
                            "base_branch needs a new worktree; it cannot be combined with \
                             workspace \"repo_root\""
                                .into(),
                        ),
                        cx,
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
                    preset: caller.preset.clone(),
                    command: caller.command.clone(),
                    env: caller.env.clone(),
                    env_presets: caller.env_presets.clone(),
                    heading: Some(format!("{} asks for a new agent", caller.name)),
                };
                // What the log keeps of it should the user decline: the task
                // as the agent wrote it, without what is added above.
                let entry = LoggedMessage {
                    msg_id: format!("s-{}", uuid::Uuid::new_v4().simple()),
                    to_project: params.project,
                    text: params.task,
                    rejected: true,
                    kind: EntryKind::SpawnRequest,
                    ..LoggedMessage::from_agent(&caller)
                };
                self.ask_to_spawn(spawn, caller, entry, reply, window, cx);
            }
            Request::CloseAfterMerge(params) => {
                let agents = self.host.agents(cx);
                let into = match find_agent(&agents, &params.merged_into) {
                    Ok(into) => into,
                    Err(error) => return self.answer::<()>(reply, Err(error), cx),
                };
                // No user to ask: git has said the work is safe elsewhere,
                // and the removal makes every check the user's × makes.
                let closed = merged::merged_into(&caller, into).and_then(|commit| {
                    self.host.remove_agent(&caller.id, cx)?;
                    log::info(format!(
                        "agent {}: closed itself, its work merged into {} at {commit}",
                        caller.name, into.name
                    ));
                    Ok(CloseAfterMergeResult {
                        merged_into_commit: commit,
                        merged_into_name: into.name.clone(),
                    })
                });
                self.answer(reply, closed, cx);
            }
        }
    }

    /// Put a request in the requester's Messages tab until it is settled.
    /// `build` makes its view, given the key [`Self::settle`] takes it down
    /// by — reserved here, so the two cannot disagree.
    fn add_request(
        &mut self,
        requester: &AgentId,
        reply: Reply,
        build: impl FnOnce(
            u64,
            &mut Self,
            &mut Context<Self>,
        ) -> Option<(gpui::AnyView, Option<Subscription>)>,
        cx: &mut Context<Self>,
    ) {
        let key = self.next_key;
        self.next_key += 1;
        let Some((request, subscription)) = build(key, self, cx) else {
            return;
        };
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
        caller: &AgentInfo,
        recipient: AgentInfo,
        reply: Reply,
        cx: &mut Context<Self>,
    ) {
        let from_project = caller.project.clone();
        let (sender, receiver) = (member(caller).agent, member(&recipient).agent);
        let collab = cx.entity();
        let allowance = cx.new(|_| {
            view::Allowance::new(
                collab,
                sender.clone(),
                message.from_name.clone().into(),
                recipient.name.clone().into(),
                recipient.project_path.clone(),
            )
        });
        let dialog = cx.new(|cx| {
            ConfirmDialog::new(
                format!(
                    "{} wants to message {}:\n\n{}",
                    message.from_name, recipient.name, message.text
                ),
                None,
                "Allow",
                None,
                cx,
            )
            .with_extra(allowance.clone().into())
        });
        let requester = message.from.clone();
        self.add_request(
            &requester,
            reply,
            move |key, _, cx| {
                let subscription =
                    cx.subscribe(&dialog, move |this, _, event: &ConfirmEvent, cx| {
                        let Some(reply) = this.settle(key, cx) else {
                            return;
                        };
                        match event {
                            ConfirmEvent::Confirm => {
                                let picked = allowance.read(cx);
                                let (direction, lasts) = (picked.direction, picked.lasts);
                                this.store.allow(
                                    &sender,
                                    &receiver,
                                    direction,
                                    lasts,
                                    store::now(),
                                );
                                this.save();
                                this.deliver(
                                    message.clone(),
                                    from_project.clone(),
                                    &recipient,
                                    None,
                                    reply,
                                    cx,
                                );
                            }
                            ConfirmEvent::Cancel => {
                                this.answer::<()>(reply, Err(DECLINED.into()), cx);
                                // Kept where the sender's messages are, marked, so
                                // it does not look as if it had never been written.
                                let logged = LoggedMessage {
                                    rejected: true,
                                    ..LoggedMessage::new(&message, from_project.clone(), &recipient)
                                };
                                let sender = logged.from.clone();
                                this.record(logged, &[sender], cx);
                            }
                        }
                    });
                Some((dialog.into(), Some(subscription)))
            },
            cx,
        );
    }

    fn ask_to_spawn(
        &mut self,
        request: SpawnRequest,
        caller: AgentInfo,
        declined: LoggedMessage,
        reply: Reply,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let requester = caller.id.clone();
        self.add_request(
            &requester,
            reply,
            move |key, this, cx| {
                let entity = cx.entity().downgrade();
                let parent = Parent {
                    id: caller.id.clone(),
                    name: caller.name.clone(),
                };
                let done = Box::new(move |outcome: SpawnOutcome, cx: &mut App| {
                    let _ = entity.update(cx, |this, cx| {
                        this.spawned(key, parent, declined, outcome, cx)
                    });
                });
                match this.host.spawn_form(request, done, window, cx) {
                    Some(form) => Some((form, None)),
                    None => {
                        this.answer::<()>(reply, Err("harmonium is shutting down".into()), cx);
                        None
                    }
                }
            },
            cx,
        );
    }

    fn spawned(
        &mut self,
        key: u64,
        parent: Parent,
        mut declined: LoggedMessage,
        outcome: SpawnOutcome,
        cx: &mut Context<Self>,
    ) {
        let Some(reply) = self.settle(key, cx) else {
            return;
        };
        match outcome {
            SpawnOutcome::Spawned { agent, name } => {
                self.store.parents.insert(agent.clone(), parent);
                self.save();
                self.answer(
                    reply,
                    Ok(SpawnAgentResult {
                        agent_id: agent,
                        name,
                    }),
                    cx,
                );
            }
            SpawnOutcome::Cancelled => {
                self.answer::<()>(reply, Err(DECLINED.into()), cx);
                declined.at = store::now();
                let requester = declined.from.clone();
                self.record(declined, &[requester], cx);
            }
        }
    }

    /// Hand the message to the server, and once it is in the recipient's
    /// session, log it and tell the sender. `used`, the permission for one
    /// message it went by, is given back if it does not arrive.
    fn deliver(
        &mut self,
        message: ChannelMessage,
        from_project: String,
        recipient: &AgentInfo,
        used: Option<store::Used>,
        reply: Reply,
        cx: &mut Context<Self>,
    ) {
        let logged = LoggedMessage::new(&message, from_project, recipient);
        let this = cx.entity().downgrade();
        let done = Box::new(move |result: Result<(), String>, cx: &mut App| {
            let _ = this.update(cx, |this, cx| {
                if let (Err(_), Some(used)) = (&result, used) {
                    used.give_back(&mut this.store);
                    this.save();
                }
                this.delivered(logged, reply, result, cx)
            });
        });
        self.mcp.deliver(recipient, message, done, cx);
    }

    fn delivered(
        &mut self,
        mut logged: LoggedMessage,
        reply: Reply,
        result: Result<(), String>,
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = result {
            return self.answer::<()>(reply, Err(error), cx);
        }
        logged.at = store::now();
        let msg_id = logged.msg_id.clone();
        self.answer(reply, Ok(SendMessageResult { msg_id }), cx);
        let agents = [logged.from.clone(), logged.to.clone()];
        self.record(logged, &agents, cx);
    }

    /// Write a message into these agents' logs and Messages tabs, declined
    /// ones included — `delivered` for a message that arrived, and the
    /// decline handler for one that did not.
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
        self.settle_where(|pending| &pending.requester == agent, cx);
        self.views.remove(agent);
        self.log.remove(agent);
        self.store.forget(agent);
        self.save();
        self.refresh(cx);
    }
}

/// An agent as `list_agents` reports it to `caller`.
fn summary(info: &AgentInfo, caller: &AgentInfo) -> tools::AgentInfo {
    tools::AgentInfo {
        id: info.id.clone(),
        name: info.name.clone(),
        project: info.project.clone(),
        branch: info.branch.clone(),
        status: Some(if info.running { "running" } else { "stopped" }.into()),
        activity: info.activity.map(Into::into),
        is_self: info.id == caller.id,
    }
}

/// An agent as a standing permission's target is matched against.
fn member(info: &AgentInfo) -> store::Member {
    store::Member {
        agent: store::Target::Agent {
            id: info.id.clone(),
            project: info.project_path.clone(),
        },
        group: info.group.clone(),
    }
}

/// An agent by id, or by a name only one agent has.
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
    use crate::dialogs::{NewAgentEvent, NewAgentForm};
    use crate::extension::Activity;
    use crate::mcp::protocol::AppMessage;
    use crate::mcp::tests::{record, response, Fixture as Server};
    use gpui::{TestAppContext, VisualTestContext};
    use serde_json::json;

    struct Fixture {
        server: Server,
        collab: Entity<Collab>,
    }

    /// Agents `a` and `b` in one project, collaboration on the server.
    fn fixture(cx: &mut TestAppContext) -> (Fixture, &mut VisualTestContext) {
        fixture_with(vec![record("a"), record("b")], cx)
    }

    fn fixture_with(
        agents: Vec<state::AgentRecord>,
        cx: &mut TestAppContext,
    ) -> (Fixture, &mut VisualTestContext) {
        let (server, cx) = Server::new(agents, cx);
        let dir = state::data_dir().join(format!("collab-{}", uuid::Uuid::new_v4().simple()));
        let collab = cx.update(|_, cx| {
            let host = Host::new(server.workspace.downgrade());
            let collab = new(&host, &server.mcp, Paths::new(&dir), cx);
            host.register_extension(CollabExtension::new(collab.clone(), host.clone()), cx);
            collab
        });
        (Fixture { server, collab }, cx)
    }

    fn say(to: &str, text: &str) -> serde_json::Value {
        json!({"to": to, "text": text})
    }

    /// The approval waiting in `agent`'s Messages tab.
    fn waiting(
        fixture: &Fixture,
        agent: &str,
        cx: &mut VisualTestContext,
    ) -> Option<gpui::AnyView> {
        fixture.collab.read_with(cx, |collab, cx| {
            let view = collab.views.get(agent)?;
            view.read(cx)
                .requests
                .first()
                .map(|request| request.view.clone())
        })
    }

    fn answer(fixture: &Fixture, agent: &str, confirm: bool, cx: &mut VisualTestContext) {
        answer_for(fixture, agent, confirm, None, cx);
    }

    /// Answers the request waiting for `agent`, allowing it the ways and
    /// for as long as `picked` says, else as the dialog offers.
    fn answer_for(
        fixture: &Fixture,
        agent: &str,
        confirm: bool,
        picked: Option<(store::Direction, store::Lasts)>,
        cx: &mut VisualTestContext,
    ) {
        let dialog = waiting(fixture, agent, cx)
            .expect("a request waiting")
            .downcast::<ConfirmDialog>()
            .expect("a message approval");
        if let Some((direction, lasts)) = picked {
            let picker = dialog
                .read_with(cx, |dialog, _| dialog.extra_for_test())
                .expect("how long it lasts, to pick")
                .downcast::<view::Allowance>()
                .expect("the lasts picker");
            picker.update(cx, |picker, _| {
                picker.direction = direction;
                picker.lasts = lasts;
            });
        }
        dialog.update(cx, |_, cx| {
            cx.emit(if confirm {
                ConfirmEvent::Confirm
            } else {
                ConfirmEvent::Cancel
            })
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn a_message_waits_for_the_user_and_later_ones_as_long_as_allowed(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        let server = &fixture.server;
        let a = server.connect(1, "a", "t-a", cx);
        let b = server.connect(2, "b", "t-b", cx);

        server.call(1, 7, "send_message", say("b", "hello"), cx);
        assert!(a.try_recv().is_err(), "answered before the user was asked");
        assert!(b.try_recv().is_err(), "delivered before the user was asked");
        let row = server.workspace.read_with(cx, |workspace, cx| {
            workspace.extension_row(&"a".to_string(), cx)
        });
        assert!(row.attention, "the asking agent's row does not say so");

        answer(&fixture, "a", true, cx);
        let (id, result) = response(&a);
        assert_eq!(id, 7);
        let msg_id = result.expect("delivered")["msg_id"]
            .as_str()
            .unwrap()
            .to_string();
        match b.try_recv().expect("the message") {
            AppMessage::Message(message) => {
                assert_eq!(
                    (message.from.as_str(), message.text.as_str()),
                    ("a", "hello")
                );
                assert_eq!(message.msg_id, msg_id);
            }
            other => panic!("expected a message, got {other:?}"),
        }
        assert!(
            waiting(&fixture, "a", cx).is_none(),
            "the approval stayed up"
        );

        // Allowed for one message, the one sent: the next asks again.
        server.call(1, 8, "send_message", say("agent-b", "again"), cx);
        assert!(a.try_recv().is_err(), "one message was allowed, not two");
        let day = store::Lasts::For(store::Period::Hours(24));
        answer_for(&fixture, "a", true, Some((store::Direction::To, day)), cx);
        assert_eq!(response(&a).0, 8);
        assert!(matches!(b.try_recv(), Ok(AppMessage::Message(_))));
        server.call(1, 9, "send_message", say("b", "and again"), cx);
        assert_eq!(response(&a).0, 9, "a third message waited for the user");
        assert!(matches!(b.try_recv(), Ok(AppMessage::Message(_))));
        // The way back keeps its own: one message, from the first answer.
        server.call(2, 10, "send_message", say("a", "back"), cx);
        assert_eq!(response(&b).0, 10, "b's answer waited for the user");
        server.call(2, 11, "send_message", say("a", "back again"), cx);
        assert!(b.try_recv().is_err(), "b's second answer did not wait");
        assert!(waiting(&fixture, "b", cx).is_some());
        fixture.collab.read_with(cx, |collab, cx| {
            assert_eq!(
                collab.views["b"].read(cx).log.len(),
                4,
                "b's log has all of a's and its answer"
            );
        });
    }

    /// A permission picked in the form editing `b`, both ways with `a`,
    /// lets each message the other without the user being asked.
    #[gpui::test]
    fn a_permission_picked_in_the_agent_form_sends_without_asking(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        let server = &fixture.server;
        let a = server.connect(1, "a", "t-a", cx);
        let b = server.connect(2, "b", "t-b", cx);
        let host = fixture
            .collab
            .read_with(cx, |collab, _| collab.host.clone());
        let extension = CollabExtension::new(fixture.collab.clone(), host.clone());
        let project_path =
            cx.update(|_, cx| host.agent(&"b".to_string(), cx).unwrap().project_path);
        let section = cx.update(|window, cx| {
            let form = extension::AgentForm {
                project_path: project_path.clone(),
                agent: "b".into(),
                group: None,
            };
            extension
                .agent_form_section(&form, window, cx)
                .expect("a section")
        });
        let view = section
            .view
            .clone()
            .downcast::<view::PermissionsView>()
            .unwrap();
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                let row = extension::PickerRow::Agent {
                    id: "a".into(),
                    project: project_path.clone(),
                };
                view.toggle(&row, store::Direction::Both, cx);
            });
            (section.save)(&"b".to_string(), cx);
        });

        server.call(1, 7, "send_message", say("b", "hello"), cx);
        assert_eq!(response(&a).0, 7, "a was asked to be allowed");
        assert!(matches!(b.try_recv(), Ok(AppMessage::Message(_))));
        server.call(2, 8, "send_message", say("a", "back"), cx);
        assert_eq!(response(&b).0, 8, "the other way was asked to be allowed");
        assert!(matches!(a.try_recv(), Ok(AppMessage::Message(_))));
        assert!(waiting(&fixture, "a", cx).is_none() && waiting(&fixture, "b", cx).is_none());

        // a's form shows the same permission, and saving it keeps it once.
        let section = cx.update(|window, cx| {
            let form = extension::AgentForm {
                project_path: project_path.clone(),
                agent: "a".into(),
                group: None,
            };
            extension.agent_form_section(&form, window, cx).unwrap()
        });
        let view = section
            .view
            .clone()
            .downcast::<view::PermissionsView>()
            .unwrap();
        let kept = |cx: &mut VisualTestContext| {
            fixture
                .collab
                .read_with(cx, |collab, _| collab.store.permissions.clone())
        };
        let before = kept(cx);
        assert_eq!(before.len(), 1, "one link for the pair");
        let target = |id: &str| store::Target::Agent {
            id: id.into(),
            project: project_path.clone(),
        };
        let a_form = cx.update(|_, cx| {
            let store = &fixture.collab.read(cx).store;
            view.read(cx)
                .edits
                .over(store)
                .picked(&target("a"), &target("b"), store::now())
        });
        assert_eq!(a_form, Some(store::Direction::Both));
        cx.update(|_, cx| (section.save)(&"a".to_string(), cx));
        assert_eq!(kept(cx), before, "saving without edits changes nothing");
    }

    /// The Messages tab of `agent`, as the tab row would label it.
    fn messages_tab(
        fixture: &Fixture,
        agent: &str,
        cx: &mut VisualTestContext,
    ) -> Option<TabLabel> {
        let host = fixture
            .collab
            .read_with(cx, |collab, _| collab.host.clone());
        let kinds = CollabExtension::new(fixture.collab.clone(), host).agent_tab_kinds();
        assert_eq!(kinds.len(), 1);
        cx.update(|_, cx| (kinds[0].label)(&agent.to_string(), cx))
    }

    #[gpui::test]
    fn the_messages_tab_shows_waiting_requests_as_its_badge(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        let server = &fixture.server;
        let _a = server.connect(1, "a", "t-a", cx);
        let _b = server.connect(2, "b", "t-b", cx);
        assert_eq!(
            messages_tab(&fixture, "a", cx),
            None,
            "a tab before anything was sent"
        );

        server.call(1, 7, "send_message", say("b", "hello"), cx);
        let waiting_label = TabLabel {
            title: "Messages".into(),
            badge: Some(1),
            attention: true,
        };
        assert_eq!(messages_tab(&fixture, "a", cx), Some(waiting_label));

        answer(&fixture, "a", true, cx);
        let quiet = TabLabel {
            title: "Messages".into(),
            badge: None,
            attention: false,
        };
        assert_eq!(messages_tab(&fixture, "a", cx), Some(quiet.clone()));
        assert_eq!(
            messages_tab(&fixture, "b", cx),
            Some(quiet),
            "the recipient has a log now"
        );
    }

    #[gpui::test]
    fn a_declined_message_is_an_error_and_is_not_delivered(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        let server = &fixture.server;
        let a = server.connect(1, "a", "t-a", cx);
        let b = server.connect(2, "b", "t-b", cx);
        server.call(1, 1, "send_message", say("b", "hello"), cx);
        answer(&fixture, "a", false, cx);
        assert_eq!(response(&a), (1, Err(DECLINED.to_string())));
        assert!(b.try_recv().is_err());
        fixture.collab.read_with(cx, |collab, cx| {
            let log = &collab.views["a"].read(cx).log;
            assert_eq!(log.len(), 1, "the sender's tab keeps it");
            assert!(log[0].rejected);
            assert_eq!(log[0].text, "hello");
            assert_eq!(
                log[0].to_project, "p",
                "the project it was meant for is kept"
            );
            assert!(
                collab
                    .views
                    .get("b")
                    .is_none_or(|view| view.read(cx).log.is_empty()),
                "it never reached b"
            );
            assert_eq!(collab.log.read("a"), log.clone(), "and it outlasts the run");
        });
        // Declining is for this message only.
        server.call(1, 2, "send_message", say("b", "hello?"), cx);
        assert!(waiting(&fixture, "a", cx).is_some());
    }

    #[gpui::test]
    fn an_answer_nobody_waits_for_any_more_is_taken_down(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        let _a = fixture.server.connect(1, "a", "t-a", cx);
        fixture
            .server
            .call(1, 1, "send_message", say("b", "hello"), cx);
        assert!(waiting(&fixture, "a", cx).is_some());
        fixture.server.close(1, cx);
        assert!(waiting(&fixture, "a", cx).is_none());
    }

    #[gpui::test]
    fn wrong_arguments_are_an_error_without_asking_anybody(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        let a = fixture.server.connect(1, "a", "t-a", cx);
        fixture
            .server
            .call(1, 1, "send_message", json!({"text": "to nobody"}), cx);
        let (_, result) = response(&a);
        assert!(result
            .unwrap_err()
            .starts_with("invalid arguments for send_message"));
        assert!(waiting(&fixture, "a", cx).is_none());
    }

    #[gpui::test]
    fn a_spawn_request_is_the_spawn_form_with_the_callers_command(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        let a = fixture.server.connect(1, "a", "t-a", cx);
        let spawn = json!({"project": "p", "task": "write the tests",
                           "workspace": "new_worktree", "base_branch": "session-collaboration"});
        fixture.server.call(1, 3, "spawn_agent", spawn, cx);
        let form = waiting(&fixture, "a", cx)
            .expect("the form in a's tab")
            .downcast::<NewAgentForm>()
            .expect("the spawn form");
        form.read_with(cx, |form, cx| {
            assert!(form.task(cx).starts_with("write the tests"));
            assert!(
                form.task(cx).contains("agent-a"),
                "the task does not say who asked"
            );
            assert_eq!(
                form.overrides(cx).0,
                crate::state::Runs::Own {
                    command: "claude".into(),
                    env: state::Env::default(),
                    cli: Default::default(),
                    setup: Default::default(),
                }
            );
            assert_eq!(form.workspace_mode, state::WorkspaceMode::NewWorktree);
            assert_eq!(
                form.base_branch(cx).as_deref(),
                Some("session-collaboration")
            );
            assert_eq!(form.preset, None);
        });
        assert!(a.try_recv().is_err());
        form.update(cx, |_, cx| cx.emit(NewAgentEvent::Cancel));
        cx.run_until_parked();
        assert_eq!(response(&a), (3, Err(DECLINED.to_string())));
        assert!(waiting(&fixture, "a", cx).is_none());
        fixture.collab.read_with(cx, |collab, cx| {
            let log = &collab.views["a"].read(cx).log;
            assert_eq!(log.len(), 1, "the declined request stays in a's tab");
            assert_eq!(log[0].kind, EntryKind::SpawnRequest);
            assert!(log[0].rejected);
            assert_eq!(log[0].text, "write the tests", "the task as a wrote it");
            assert_eq!(log[0].to_project, "p");
            assert_eq!(collab.log.read("a"), log.clone(), "and it outlasts the run");
        });
    }

    /// An agent that follows a preset asks for one that follows it too —
    /// not for a copy of what the preset says today, which an edit to the
    /// preset would then leave behind.
    #[gpui::test]
    fn a_spawn_request_follows_the_callers_preset(cx: &mut TestAppContext) {
        // The fixture's state has this one.
        let mut caller = record("a");
        caller.preset = Some("claude-code".into());
        caller.command = None;
        let (fixture, cx) = fixture_with(vec![caller, record("b")], cx);
        let a = fixture.server.connect(1, "a", "t-a", cx);
        fixture.server.call(
            1,
            3,
            "spawn_agent",
            json!({"project": "p", "task": "t"}),
            cx,
        );
        let form = waiting(&fixture, "a", cx)
            .expect("the form in a's tab")
            .downcast::<NewAgentForm>()
            .expect("the spawn form");
        form.read_with(cx, |form, cx| {
            assert_eq!(
                form.overrides(cx).0,
                crate::state::Runs::Preset("claude-code".into())
            );
        });
        form.update(cx, |_, cx| cx.emit(NewAgentEvent::Cancel));
        cx.run_until_parked();
        assert_eq!(response(&a), (3, Err(DECLINED.to_string())));
    }

    #[gpui::test]
    fn a_base_branch_in_the_repository_root_is_refused(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        let a = fixture.server.connect(1, "a", "t-a", cx);
        let spawn = json!({"project": "p", "task": "write the tests",
                           "workspace": "repo_root", "base_branch": "session-collaboration"});
        fixture.server.call(1, 3, "spawn_agent", spawn, cx);
        let (id, result) = response(&a);
        assert_eq!(id, 3);
        assert!(result.unwrap_err().contains("repo_root"));
        assert!(
            waiting(&fixture, "a", cx).is_none(),
            "no form for a refused request"
        );
    }

    #[gpui::test]
    fn agents_are_listed_from_the_callers_project_by_default(cx: &mut TestAppContext) {
        let (fixture, cx) = fixture(cx);
        let a = fixture.server.connect(1, "a", "t-a", cx);
        fixture.server.call(1, 1, "list_agents", json!({}), cx);
        let (_, result) = response(&a);
        let listed: ListAgentsResult = serde_json::from_value(result.unwrap()).unwrap();
        let ids: Vec<(&str, bool)> = listed
            .agents
            .iter()
            .map(|agent| (agent.id.as_str(), agent.is_self))
            .collect();
        assert_eq!(ids, [("a", true), ("b", false)]);
    }

    /// Run git in `dir`, which has to work.
    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A repository with agent `a` on `feature`, which has a commit of its
    /// own, `b` on `lead` and `c` on `other`, all forked from `main`, and
    /// `m` in the repository's own checkout.
    fn merge_fixture(cx: &mut TestAppContext) -> (Fixture, PathBuf, &mut VisualTestContext) {
        let root = state::data_dir().join(format!("merge-{}", uuid::Uuid::new_v4().simple()));
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "start"]);
        let mut agents = Vec::new();
        for (id, branch) in [("a", "feature"), ("b", "lead"), ("c", "other")] {
            let workdir = root.join(branch);
            git(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    branch,
                    &workdir.to_string_lossy(),
                ],
            );
            agents.push(state::AgentRecord {
                branch: Some(branch.into()),
                workdir,
                ..record(id)
            });
        }
        agents.push(state::AgentRecord {
            workdir: repo.clone(),
            ..record("m")
        });
        git(
            &root.join("feature"),
            &["commit", "-q", "--allow-empty", "-m", "the work"],
        );
        let (server, cx) = Server::new_at(repo, agents, cx);
        let dir = state::data_dir().join(format!("collab-{}", uuid::Uuid::new_v4().simple()));
        let collab = cx.update(|_, cx| {
            let host = Host::new(server.workspace.downgrade());
            let collab = new(&host, &server.mcp, Paths::new(&dir), cx);
            host.register_extension(CollabExtension::new(collab.clone(), host.clone()), cx);
            collab
        });
        (Fixture { server, collab }, root, cx)
    }

    /// Ask, over `conn`'s connection, to be closed as merged into `into`.
    fn close(
        fixture: &Fixture,
        conn: &std::sync::mpsc::Receiver<AppMessage>,
        into: &str,
        cx: &mut VisualTestContext,
    ) -> Result<serde_json::Value, String> {
        fixture
            .server
            .call(1, 9, "close_after_merge", json!({"merged_into": into}), cx);
        response(conn).1
    }

    fn has(fixture: &Fixture, agent: &str, cx: &mut VisualTestContext) -> bool {
        fixture.server.workspace.read_with(cx, |workspace, cx| {
            workspace.agents(cx).iter().any(|info| info.id == agent)
        })
    }

    #[gpui::test]
    fn an_agent_closes_itself_only_once_git_finds_its_work_merged(cx: &mut TestAppContext) {
        let (fixture, root, cx) = merge_fixture(cx);
        let a = fixture.server.connect(1, "a", "t-a", cx);

        let error = close(&fixture, &a, "b", cx).unwrap_err();
        assert!(error.contains("not merged into agent-b"), "{error}");
        assert!(has(&fixture, "a", cx));

        git(&root.join("lead"), &["merge", "-q", "--no-edit", "feature"]);
        // Merged into b, but not into c, whatever a says.
        let error = close(&fixture, &a, "c", cx).unwrap_err();
        assert!(error.contains("not merged into agent-c"), "{error}");
        // Nor are uncommitted changes thrown away.
        std::fs::write(root.join("feature/later"), "more").unwrap();
        let error = close(&fixture, &a, "b", cx).unwrap_err();
        assert!(error.contains("uncommitted"), "{error}");
        assert!(has(&fixture, "a", cx));
        std::fs::remove_file(root.join("feature/later")).unwrap();

        let closed: CloseAfterMergeResult =
            serde_json::from_value(close(&fixture, &a, "b", cx).unwrap()).unwrap();
        assert_eq!(closed.merged_into_name, "agent-b");
        assert!(!has(&fixture, "a", cx), "the agent is still there");
        assert!(
            !root.join("feature").exists(),
            "its worktree is still there"
        );
        git(
            &root.join("repo"),
            &["rev-parse", "--verify", "refs/heads/feature"],
        );
    }

    #[gpui::test]
    fn an_agent_in_the_repository_checkout_has_nothing_to_be_merged(cx: &mut TestAppContext) {
        let (fixture, _root, cx) = merge_fixture(cx);
        let m = fixture.server.connect(1, "m", "t-m", cx);
        let error = close(&fixture, &m, "b", cx).unwrap_err();
        assert!(error.contains("own checkout"), "{error}");
        assert!(has(&fixture, "m", cx));
    }

    fn agent(id: &str, name: &str) -> AgentInfo {
        AgentInfo {
            id: id.into(),
            name: name.into(),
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
        }
    }

    #[test]
    fn list_agents_reports_activity_beside_status() {
        let caller = agent("1", "a");
        let mut other = agent("2", "b");
        other.running = true;
        let summary_of = |other: &AgentInfo| summary(other, &caller);
        assert_eq!(summary_of(&other).status.as_deref(), Some("running"));
        assert_eq!(summary_of(&other).activity, None, "cannot tell");
        for (activity, reported) in [
            (Activity::Working, tools::Activity::Working),
            (Activity::Waiting, tools::Activity::Waiting),
            (Activity::Done, tools::Activity::Done),
        ] {
            other.activity = Some(activity);
            assert_eq!(summary_of(&other).activity, Some(reported));
        }
        assert!(summary(&caller, &caller).is_self);
        assert!(!summary_of(&other).is_self);
    }

    #[test]
    fn agents_are_found_by_id_or_by_a_unique_name() {
        let agents = [agent("1", "a"), agent("2", "b"), agent("3", "b")];
        assert_eq!(find_agent(&agents, "1").unwrap().id, "1");
        assert_eq!(find_agent(&agents, "a").unwrap().id, "1");
        assert!(find_agent(&agents, "b").is_err());
        assert!(find_agent(&agents, "c").is_err());
    }
}
