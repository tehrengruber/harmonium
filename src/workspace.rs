//! Root view: project/agent sidebar on the left, terminal pane on the right.
//! The modal dialogs are views of their own in [`crate::dialogs`]; this view
//! opens them and reacts to the events they emit, and gpui-component draws
//! them over it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    div, px, svg, AnyElement, App, AppContext as _, Bounds, ClickEvent, Context, Div, ElementId, Entity,
    FocusHandle, Focusable, Hsla, InteractiveElement as _, IntoElement, ParentElement as _, Pixels,
    Point, Render, ScrollHandle, SharedString, Stateful, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, WeakEntity, Window,
};

use gpui_component::input::{InputEvent, InputState, SelectAll, TextareaState};
use gpui_component::WindowExt as _;

use crate::dialogs::{
    AgentDialog, AgentEvent,
    NewAgentDialog, NewAgentEvent, SearchDialog, SearchEvent, SettingsDialog, SettingsEvent,
    SettingsValues,
};
use crate::dialogs;
use crate::extension::{
    self, Activity, AgentInfo, Extension, ProjectInfo, ProvidedEnvironment, RowDecoration,
    SettingsSection, SpawnDone,
    SpawnOutcome, SpawnRequest, TabContribution,
};
use crate::log;
use crate::planner;
use crate::state::{
    AgentGroup, AgentId, AgentRecord, AppState, PendingAgentMove, PresetRecord, ProjectRecord,
    SaveError, StateFile, TerminalTabRecord, is_var_name,
};
use crate::state;
use crate::terminal::view::TerminalView;
use crate::terminal::{Terminal, TerminalEvent};
use crate::theme;
use crate::ui;

/// How often live scrollback is written out. Long enough that a chatty build
/// log isn't rewriting its file continuously, short enough that a session
/// killed without warning loses seconds of scrollback rather than all of it.
/// Lines the log field grows to before it scrolls. The buffer it shows
/// holds 500 entries, and a wrapped one costs more than a row — so this is
/// generous rather than exact, and the panel scrolls either way.
const LOG_MAX_ROWS: usize = 2000;

const HISTORY_AUTOSAVE: std::time::Duration = std::time::Duration::from_secs(15);

/// Marks a tab id as one an extension contributed, so it can never collide
/// with a shell tab's.
const EXTENSION_TAB_PREFIX: &str = "ext:";

const MIN_SIDEBAR_WIDTH: f32 = 180.;
const MAX_SIDEBAR_WIDTH: f32 = 600.;

/// Sidebar/tab drag payloads. Each is its own type so gpui only offers a
/// drop to rows of the same kind.
#[derive(Clone)]
struct ProjectDrag {
    index: usize,
}

#[derive(Clone)]
struct AgentDrag {
    /// Reordering is within one project: an agent's worktree belongs to its
    /// repository, so a drop onto another project's rows is ignored.
    project: usize,
    id: AgentId,
}

#[derive(Clone)]
struct GroupDrag {
    /// Groups belong to a project, like the agents in them: a run dragged
    /// onto another project's rows is ignored.
    project: usize,
    index: usize,
}

#[derive(Clone)]
struct TabDrag {
    agent: AgentId,
    id: String,
}

/// gpui wants a view for the item under the pointer, but the drop is
/// previewed by reordering the list in place, so this renders nothing.
struct DragGhost;

impl Render for DragGhost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// The move a hovering drag would make, applied to the rendered order so the
/// list shows its final state before the drop.
#[derive(Clone, PartialEq)]
enum DragTarget {
    Project {
        from: usize,
        to: usize,
    },
    Agent {
        project_index: usize,
        from: AgentId,
        /// Row the dragged agent takes the place of. `None` when the pointer
        /// is on a group header: there may be no row there to aim at.
        to: Option<AgentId>,
        /// Group the row lands in — the target row's, or the header's.
        group: Option<String>,
    },
    Group {
        project: usize,
        from: usize,
        to: usize,
    },
    Tab {
        agent: AgentId,
        from: String,
        to: String,
    },
}

/// One row under an expanded project, in the order they are drawn.
enum SidebarItem {
    /// Index into the project's `agents`.
    Agent(usize),
    /// Index into the project's `groups`.
    Header(usize),
    NewGroup,
}

/// A resolved command line for a terminal: the program to exec, its
/// arguments, and any `KEY=value` prefixes that came with it.
struct Spawn {
    program: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
}

/// What an inline edit is renaming.
#[derive(Clone, PartialEq, Debug)]
enum EditTarget {
    Agent(AgentId),
    /// A group header. Groups have no id of their own, so this is positional;
    /// the edit is transient enough that nothing gets to reorder underneath
    /// it, and the paths that could — removing a project or a group — end it.
    Group { project: usize, group: usize },
    /// A terminal tab, named by the agent that owns it and the tab's own id.
    /// Both are stable, so — unlike a group — dragging tabs around under an
    /// open rename still renames the tab the user opened.
    Tab { agent: AgentId, tab: String },
}

/// Inline editing of a name in place: an agent or group in the sidebar,
/// or a terminal tab in the tab bar.
struct InlineEdit {
    target: EditTarget,
    input: Entity<InputState>,
    _subscription: Subscription,
}

/// A sidebar row that reveals its actions under the pointer.
#[derive(PartialEq, Eq, Clone, Debug)]
enum HoveredRow {
    Project(usize),
    Agent(AgentId),
    Group { project: usize, group: usize },
}

pub struct Workspace {
    state: AppState,
    /// Where `state` came from and where it goes back to.
    state_file: StateFile,
    /// Set once the state file has been found changed underneath us. Saving
    /// stays refused from then on; this only keeps the log from filling with
    /// the same complaint on every later save.
    save_conflict: bool,
    /// Live terminals, keyed by terminal id: the agent's own terminal uses
    /// the agent id, extra shell tabs use their tab id.
    terminals: HashMap<String, Entity<TerminalView>>,
    terminal_subscriptions: HashMap<String, Subscription>,
    /// Per agent: terminal id of the currently shown tab (defaults to the
    /// agent id, i.e. the first tab).
    active_tabs: HashMap<AgentId, String>,
    /// Agent terminals that have been superseded by a resume: shut down, but
    /// still rendered until the replacement emits its first output so the
    /// previous screen doesn't flash blank. Presence here *is* the "not yet
    /// painted" state — an entry is removed the moment the new terminal for
    /// the same id emits an event. Only agent terminals appear here; shell
    /// tabs are restarted from their history file instead, because a live and
    /// an outgoing terminal would otherwise fight over one history file.
    outgoing_terminals: HashMap<String, Entity<TerminalView>>,
    /// Agents whose saved terminals have been spawned in this session.
    /// Restoration is lazy: nothing is spawned until an agent is selected.
    restored: HashSet<AgentId>,
    selected: Option<AgentId>,
    /// The open search dialog, if any — held weakly for the reopen path:
    /// ctrl-shift-f while it is already up must reuse it, not stack a second
    /// panel. Not a record of openness — gpui-component's dialog layer holds
    /// the only strong handle, so this upgrades exactly as long as that layer
    /// shows the dialog, and nothing has to remember to clear it.
    search_dialog: Option<WeakEntity<SearchDialog>>,
    inline_edit: Option<InlineEdit>,
    resizing_sidebar: bool,
    status: Option<(String, bool)>,
    /// Pending drag, previewed in the list until the drop lands.
    drag_target: Option<DragTarget>,
    /// The sidebar row the pointer is over, if any. Kept in view state
    /// rather than left to gpui's `group_hover`, because these rows *reflow*
    /// on hover — the name or the rule gives up the width the actions take —
    /// and group styles are applied during paint, after layout has already
    /// run, so a width set there is silently ignored.
    hovered_row: Option<HoveredRow>,
    /// Scroll position of the project/agent list, kept across renders so the
    /// list does not jump back to the top every time a row redraws.
    sidebar_scroll: ScrollHandle,
    /// Narrows the list to what matches it. Not saved: a filter is where you
    /// are looking right now, not how the sidebar is set up.
    filter: Entity<InputState>,
    /// The log panel's contents, held in a field so they can be selected.
    /// Rewritten only when something is actually logged, so a selection
    /// survives for as long as nothing new arrives.
    log_text: Entity<TextareaState>,
    _filter_subscription: Subscription,
    /// Scroll position of the log panel, so new output can pin to the bottom.
    log_scroll: ScrollHandle,
    /// Log version last rendered, and the task polling for more output while
    /// the panel is open.
    log_version: usize,
    log_task: Option<Task<()>>,
    /// Timer writing live terminal scrollback out; see [`HISTORY_AUTOSAVE`].
    history_task: Option<Task<()>>,
    /// See [`crate::extension`].
    extensions: Vec<Box<dyn Extension>>,
    /// What each agent's session is doing, as extensions set it. An entry
    /// means the session is running *now*: [`Self::set_activity`] refuses
    /// one for any other, and it is dropped whenever the session starts,
    /// exits or is torn down. Never saved — a session's activity does not
    /// outlive it.
    activities: HashMap<AgentId, Activity>,
    /// Prompts an extension asked to have answered, per freshly launched
    /// agent terminal, with when it was launched.
    auto_answers: HashMap<String, (std::time::Instant, Vec<extension::AutoAnswer>)>,
    focus_handle: FocusHandle,
    /// How many times it has rendered, for the test that keeps it cached.
    #[cfg(test)]
    renders: usize,
    /// Set by tests that only need a terminal *asked for*: its id is
    /// recorded here and no process is started.
    #[cfg(test)]
    pub(crate) unspawned_terminals: Option<Vec<String>>,
}

impl Workspace {
    /// Takes the loaded state rather than reading it: a state file that can't
    /// be read stops harmonium before the window opens (see `main`), so by
    /// here there is always a session to show. The handle it was read through
    /// comes along, because saving needs to know what the file held then.
    pub fn new(
        state: AppState,
        state_file: StateFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.set_global(theme::FontSettings {
            base: state.settings.font_size,
        });
        theme::set_mode(state.settings.theme, cx);
        theme::set_fonts(&state.settings.ui_font, &state.settings.terminal_font);
        let filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter projects and agents…")
        });
        // The log is a field rather than a column of labels so it can be
        // selected and copied. Multi-line and wrapping, because the lines
        // that matter are the long ones.
        let log_text = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, LOG_MAX_ROWS)
                .soft_wrap(true)
        });
        // Filtering is live, so every keystroke has to redraw the list; the
        // input owns no part of the saved state, which is why nothing here
        // persists.
        let filter_subscription = cx.subscribe(&filter, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let mut workspace = Self {
            state,
            state_file,
            save_conflict: false,
            terminals: HashMap::new(),
            terminal_subscriptions: HashMap::new(),
            active_tabs: HashMap::new(),
            outgoing_terminals: HashMap::new(),
            restored: HashSet::new(),
            selected: None,
            search_dialog: None,
            inline_edit: None,
            resizing_sidebar: false,
            status: None,
            drag_target: None,
            hovered_row: None,
            sidebar_scroll: ScrollHandle::new(),
            filter,
            _filter_subscription: filter_subscription,
            log_scroll: ScrollHandle::new(),
            log_version: log::version(),
            log_text,
            log_task: None,
            history_task: None,
            extensions: Vec::new(),
            activities: HashMap::new(),
            auto_answers: HashMap::new(),
            focus_handle: cx.focus_handle(),
            #[cfg(test)]
            renders: 0,
            #[cfg(test)]
            unspawned_terminals: None,
        };
        if workspace.state.settings.log_panel_open {
            workspace.sync_log_text(window, cx);
            workspace.start_log_polling(window, cx);
        }
        workspace.start_history_autosave(cx);
        cx.on_app_quit(|this, cx| {
            this.persist(cx);
            std::future::ready(())
        })
        .detach();
        workspace
    }

    pub fn register_extension(&mut self, extension: Box<dyn Extension>) {
        // Not saved here: it is redone on every start until something else
        // saves, and finds nothing left to do after.
        let former = extension.former_names();
        for (old, new) in former.environments {
            if self.state.rename_environment(old, new) {
                log::info(format!("renamed the environment `{old}` to `{new}`"));
            }
        }
        for (old, new) in former.variables {
            if self.state.rename_variable(old, new) {
                log::info(format!("renamed ${old} to ${new} in commands and environments"));
            }
        }
        self.extensions.push(extension);
    }

    /// The environments extensions offer, as they define them. One named
    /// like one of the user's is left out: the user's is the one their
    /// agents mean.
    fn extension_environments(&self, cx: &App) -> Vec<ProvidedEnvironment> {
        let own = &self.state.settings.env_presets;
        self.extensions
            .iter()
            .flat_map(|extension| extension.environments(cx))
            .filter(|provided| !own.iter().any(|preset| preset.name == provided.name))
            .collect()
    }

    /// The environments extensions offer, with what the user added to them.
    fn provided_environments(&self, cx: &App) -> Vec<state::EnvPresetRecord> {
        let additions = &self.state.settings.env_additions;
        self.extension_environments(cx)
            .iter()
            .map(|provided| provided.with_additions(additions.get(&provided.name)))
            .collect()
    }

    /// The user's environments followed by those extensions offer: what
    /// the dialogs list to tick, and what an agent's are looked up in.
    fn offered_environments(&self, cx: &App) -> Vec<state::EnvPresetRecord> {
        let mut offered = self.state.settings.env_presets.clone();
        offered.extend(self.provided_environments(cx));
        offered
    }

    fn extension_tabs(&self, agent: &AgentId, cx: &App) -> Vec<TabContribution> {
        self.extensions
            .iter()
            .flat_map(|extension| extension.agent_tabs(agent, cx))
            .collect()
    }

    pub(crate) fn extension_row(&self, agent: &AgentId, cx: &App) -> RowDecoration {
        let mut row = RowDecoration::default();
        for extension in &self.extensions {
            let more = extension.agent_row(agent, cx);
            row.subtitle = row.subtitle.or(more.subtitle);
            row.attention |= more.attention;
        }
        row
    }

    /// See [`Host::set_activity`].
    pub(crate) fn set_activity(
        &mut self,
        agent: &AgentId,
        activity: Option<Activity>,
        cx: &mut Context<Self>,
    ) {
        // Late word from a session that has already gone — a hook that
        // fired on its way out — is not what anything is doing.
        let activity = activity.filter(|_| self.session_running(agent, cx));
        let before = match activity {
            Some(activity) => self.activities.insert(agent.clone(), activity),
            None => self.activities.remove(agent),
        };
        if before != activity {
            cx.notify();
        }
    }

    fn session_running(&self, id: &str, cx: &App) -> bool {
        self.terminals
            .get(id)
            .is_some_and(|view| !view.read(cx).terminal.read(cx).exited)
    }

    pub(crate) fn agent_infos(&self, cx: &App) -> Vec<AgentInfo> {
        let presets = &self.state.settings.presets;
        self.state
            .projects
            .iter()
            .flat_map(|project| {
                project.agents.iter().map(move |agent| {
                    // One whose preset has gone has no command to report;
                    // it will not start until it is given one.
                    let launch = agent.launch(presets).ok();
                    AgentInfo {
                        id: agent.id.clone(),
                        name: agent.name.clone(),
                        project: project.name.clone(),
                        project_path: project.path.clone(),
                        branch: agent.branch.clone(),
                        preset: agent.preset.clone(),
                        command: launch.as_ref().map(|l| l.start.clone()).unwrap_or_default(),
                        env: launch.map(|l| l.env).unwrap_or_default(),
                        env_presets: agent.env_presets.clone(),
                        running: self.session_running(&agent.id, cx),
                        activity: self.activities.get(&agent.id).copied(),
                    }
                })
            })
            .collect()
    }

    pub(crate) fn project_infos(&self) -> Vec<ProjectInfo> {
        self.state
            .projects
            .iter()
            .map(|project| ProjectInfo {
                name: project.name.clone(),
                path: project.path.clone(),
                default_branch: planner::default_branch(&project.path),
                agent_count: project.agents.len(),
            })
            .collect()
    }

    /// Bring an agent's session up if it isn't: restored if it was never
    /// started in this run, resumed if it has exited.
    pub(crate) fn ensure_running(&mut self, id: &AgentId, cx: &mut Context<Self>) {
        if self.state.agent(id).is_none() || self.session_running(id, cx) {
            return;
        }
        if self.restored.contains(id) {
            self.resume_agent(id.clone(), false, cx);
        } else {
            self.restore_agent(id, cx);
        }
        cx.notify();
    }

    pub(crate) fn spawn_form(
        &mut self,
        request: SpawnRequest,
        done: SpawnDone,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyView {
        let environments = self.offered_environments(cx);
        let dialog = cx.new(|cx| {
            let mut dialog = NewAgentDialog::new(
                request.project_path.clone(),
                None,
                &self.state.settings,
                environments,
                window,
                cx,
            );
            dialog.prefill(&request, window, cx);
            dialog
        });
        // Shared by both ways out: a spawn that fails to plan leaves the form
        // up for another try, so the answer is only taken once it is final.
        let done = std::rc::Rc::new(std::cell::RefCell::new(Some(done)));
        cx.subscribe_in(&dialog, window, move |this, dialog, event, window, cx| {
            let done = done.clone();
            match event {
                NewAgentEvent::Spawn => this.spawn_agent(
                    dialog,
                    Some(Box::new(move |outcome, cx| {
                        if let Some(done) = done.borrow_mut().take() {
                            done(outcome, cx);
                        }
                    })),
                    window,
                    cx,
                ),
                NewAgentEvent::Cancel => {
                    if let Some(done) = done.borrow_mut().take() {
                        done(SpawnOutcome::Cancelled, cx);
                    }
                }
            }
        })
        .detach();
        dialog.into()
    }

    /// Type the answer to any prompt an extension is waiting for on this
    /// terminal, once it shows.
    fn answer_prompts(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(terminal) = self.terminals.get(id).map(|view| view.read(cx).terminal.clone())
        else {
            return;
        };
        let Some((launched, answers)) = self.auto_answers.get_mut(id) else {
            return;
        };
        if launched.elapsed() <= extension::AUTO_ANSWER_WINDOW {
            let screen = terminal.read(cx).screen_text();
            answers.retain(|answer| {
                if !screen.contains(&answer.screen_contains) {
                    return true;
                }
                log::info(format!(
                    "terminal {id}: answering the prompt showing “{}”",
                    answer.screen_contains
                ));
                terminal.read(cx).write(answer.input.clone().into_bytes());
                false
            });
            if !answers.is_empty() {
                return;
            }
        }
        self.auto_answers.remove(id);
    }

    /// Write scrollback history for every live terminal and persist state.
    /// Called from the window's should-close hook, which is the only signal
    /// delivered on a window-manager close (i3 `kill`) before teardown.
    pub fn save_session(&mut self, cx: &mut Context<Self>) {
        for terminal in self.live_terminals(cx) {
            terminal.update(cx, |terminal, _| terminal.save_history());
        }
        self.persist(cx);
    }

    /// The terminal entities behind the live tabs, collected so the caller can
    /// take `cx` mutably to update each one.
    fn live_terminals(&self, cx: &App) -> Vec<Entity<Terminal>> {
        self.terminals
            .values()
            .map(|view| view.read(cx).terminal.clone())
            .collect()
    }

    /// Keep the saved scrollback close behind the live grid. Shutdown is the
    /// only other time it gets written, and shutdown is exactly what a power
    /// cut skips. Tab working directories ride along for the same reason —
    /// they change with no other event to hang a save off.
    fn start_history_autosave(&mut self, cx: &mut Context<Self>) {
        self.history_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(HISTORY_AUTOSAVE).await;
                let updated = this.update(cx, |this, cx| {
                    for terminal in this.live_terminals(cx) {
                        terminal.update(cx, |terminal, _| terminal.autosave_history());
                    }
                    if this.capture_cwds(cx) {
                        this.persist(cx);
                    }
                });
                if updated.is_err() {
                    return;
                }
            }
        }));
    }

    /// An agent's environment as its processes get it: the environments it
    /// extends, with its own laid over them — what was typed into this one
    /// agent beats the shared floor.
    ///
    /// Resolved here rather than read off the record: editing an
    /// environment is meant to reach the agents built on it on their next
    /// start, and so is editing the preset an agent runs. One whose preset
    /// has gone gets only the environments it extends — it is never
    /// started, but its shell tabs are, and they are no worse off for it.
    fn agent_env(&self, record: &AgentRecord, cx: &App) -> state::Env {
        let own = record
            .launch(&self.state.settings.presets)
            .map(|launch| launch.env)
            .unwrap_or_default();
        self.environment_with(&record.env_presets, &own, cx)
    }

    /// The environments named in `ticked`, the user's and extensions' alike,
    /// in the order they are offered, with `own` laid over them.
    fn environment_with(&self, ticked: &[String], own: &state::Env, cx: &App) -> state::Env {
        let offered = self.offered_environments(cx);
        let ordered: Vec<String> = offered
            .iter()
            .map(|preset| preset.name.clone())
            .filter(|name| ticked.contains(name))
            .collect();
        let mut env = state::resolve_env_presets(&ordered, &offered);
        env.merge(own);
        env
    }

    /// The variables for a saved agent's processes: the `HARMONIUM_TASK_*`
    /// ones, then [`Self::agent_env`] expanded against them. Resolved from
    /// state at spawn time so resume and lazy restore see the same values as
    /// the first spawn — including the owning project's path, which the agent
    /// record doesn't store.
    fn agent_task_env(&self, id: &str, cx: &App) -> Vec<(String, String)> {
        self.agent_launch_env(id, cx).0
    }

    /// [`Self::agent_task_env`], and the names of the variables bash reads.
    fn agent_launch_env(&self, id: &str, cx: &App) -> (Vec<(String, String)>, Vec<String>) {
        let Some(project) = self.state.project_for_agent(id) else {
            return (Vec::new(), Vec::new());
        };
        let Some(record) = project.agents.iter().find(|a| a.id == id) else {
            return (Vec::new(), Vec::new());
        };
        let mut vars = task_env(
            Some(&record.id),
            &project.name,
            &project.path,
            &record.workdir,
            record.branch.as_deref(),
        );
        let env = self.agent_env(record, cx);
        let own = expand_env(&env, &vars);
        vars.extend(own);
        (vars, env.bash_names())
    }

    /// What this agent would start, as a dialog over the one that asked.
    ///
    /// Everything here is resolved the way a launch resolves it — the same
    /// `launch`, `agent_launch_env` and `bash_command` the spawn goes
    /// through — so what is shown is what would run, not a second rendering
    /// of it that could drift. The setup scripts are listed, never run.
    ///
    /// Note that resolving runs any `$(…)` in an environment value, exactly
    /// as a start does: a value that asks a password manager will ask it,
    /// and the secret it returns is then displayed. Opening this panel is a
    /// deliberate act with that consequence — see
    /// [`dialogs::ResolvedLaunch`] — which is why nothing opens it but the
    /// button.
    fn show_resolved(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.state.agent(id).map(|record| record.name.clone()) else {
            return;
        };
        let Some(launch) = self.resolved_launch(id, cx) else {
            return;
        };
        let dialog = cx.new(|cx| dialogs::ResolvedDialog::new(name, launch, cx));
        cx.subscribe_in(&dialog, window, |this, _, event, window, cx| match event {
            dialogs::ConfirmEvent::Confirm | dialogs::ConfirmEvent::Cancel => {
                this.close_dialog(window, cx)
            }
        })
        .detach();
        self.present_dialog(dialog, dialogs::AGENT_WIDTH, window, cx);
    }

    /// The argv an agent is spawned with, and the environment it is given.
    ///
    /// The single place that decides either, so "Show resolved" cannot
    /// drift from what runs: both the launch and the panel call this, and a
    /// change to the override, the quoting or the appended arguments moves
    /// them together. Empty argv means there is no command to run.
    fn agent_argv(
        &self,
        id: &str,
        command: &str,
        extra_args: &[String],
        cx: &App,
    ) -> (Vec<String>, Vec<(String, String)>) {
        // Test/debug override: replaces the preset command entirely. Scoped
        // to agent terminals so it can't hijack shell tabs.
        let command = std::env::var("HARMONIUM_AGENT_BIN").unwrap_or_else(|_| command.to_string());
        let (task_env, bash_vars) = self.agent_launch_env(id, cx);
        if command.trim().is_empty() {
            return (Vec::new(), task_env);
        }
        let (program, mut args) = bash_command(&command, &bash_vars, &task_env);
        args.extend(extra_args.iter().cloned());
        let mut argv = vec![program];
        argv.append(&mut args);
        (argv, task_env)
    }

    /// What an agent would start, resolved exactly as a launch resolves it.
    ///
    /// Separate from [`Self::show_resolved`] so the answer can be checked
    /// without a dialog: what this returns is what that shows.
    ///
    /// **Resolving runs the `$(…)` substitutions and returns what they
    /// produced**, so calling this executes commands — a value defined as
    /// `$(secret-tool lookup …)` prompts the keyring and the secret is in
    /// the result. See [`dialogs::ResolvedLaunch`] for what may be done
    /// with it; the short version is that it is for the screen and nothing
    /// else. Call it when the user asked to see this, not to answer some
    /// other question about an agent.
    fn resolved_launch(&self, id: &str, cx: &App) -> Option<dialogs::ResolvedLaunch> {
        let record = self.state.agent(id)?.clone();
        // The command the *next* start uses: a session that has run before
        // resumes, which is every saved agent and the common case for this
        // panel. A first spawn also appends the task, which cannot be known
        // here and is the one difference the heading names.
        let (argv, env, problem) = match record.launch(&self.state.settings.presets) {
            Ok(launch) => {
                let (argv, env) = self.agent_argv(id, &launch.resume, &[], cx);
                (argv, env, None)
            }
            Err(problem) => (Vec::new(), self.agent_launch_env(id, cx).0, Some(problem)),
        };
        Some(dialogs::ResolvedLaunch {
            argv,
            env,
            setups: state::resolve_env_setups(&record.env_presets, &self.offered_environments(cx)),
            problem,
        })
    }

    /// Run the setup scripts of the environments this agent holds, in the
    /// order [`state::resolve_env_setups`] gives, before anything is
    /// launched.
    ///
    /// A failure stops the start and is returned for the status line: the
    /// scripts exist to make what the variables point at real, so launching
    /// into a half-made setup only moves the error somewhere less obvious.
    fn run_env_setups(
        &self,
        id: &str,
        task_env: &[(String, String)],
        cx: &App,
    ) -> Result<(), String> {
        let Some(record) = self.state.agent(id) else {
            return Ok(());
        };
        let scripts = state::resolve_env_setups(&record.env_presets, &self.offered_environments(cx));
        let workdir = record.workdir.clone();
        for (name, script) in scripts {
            crate::log::info(format!("environment `{name}`: running its setup"));
            run_setup(&name, &script, task_env, &workdir)?;
        }
        Ok(())
    }

    /// Respawn the live processes for a saved agent: the agent session with
    /// its stored resume command, plus one shell per saved tab replaying that
    /// tab's history. Done lazily on first selection rather than for every
    /// saved agent at startup, which would mean dozens of PTYs before the
    /// first frame. A no-op once the agent has been restored this session.
    fn restore_agent(&mut self, id: &AgentId, cx: &mut Context<Self>) {
        if self.restored.contains(id) {
            return;
        }
        let Some(record) = self.state.agent(id).cloned() else {
            return;
        };
        self.restored.insert(id.clone());
        if !self.terminals.contains_key(id) {
            match record.launch(&self.state.settings.presets) {
                Ok(launch) => self.start_agent_terminal(
                    id,
                    launch.resume,
                    Vec::new(),
                    record.workdir.clone(),
                    cx,
                ),
                Err(message) => {
                    log::error(message.clone());
                    self.set_status(message, true, cx);
                }
            }
        }
        let task_env = self.agent_task_env(id, cx);
        for tab in &record.terminals {
            // Guard against restoring a tab that was just spawned by hand.
            if !self.terminals.contains_key(&tab.id) {
                // Back where the shell was left, as long as that is still a
                // directory — a worktree removed since, or a path inside one,
                // falls back to the agent's own workdir rather than failing
                // to spawn.
                let workdir = tab
                    .cwd
                    .as_deref()
                    .filter(|cwd| cwd.is_dir())
                    .unwrap_or(&record.workdir);
                self.start_shell_tab(&tab.id, workdir, task_env.clone(), cx);
            }
        }
        self.active_tabs
            .entry(id.clone())
            .or_insert_with(|| id.clone());
    }

    /// Spawn a shell tab, replaying any saved history file into the PTY first.
    /// Shell tabs get the same environment as the agent — the `HARMONIUM_TASK_*`
    /// variables and the preset's own, since a shell sitting in the agent's
    /// workdir wants the same mounts, paths and settings — but no `$VAR`
    /// expansion: their command line isn't user-configured.
    fn start_shell_tab(
        &mut self,
        id: &str,
        workdir: &Path,
        task_env: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let history_path = state::terminal_history_path(id);
        let (program, args) = if replayable_history(&history_path) {
            let quote = |s: &str| {
                shlex::try_quote(s)
                    .map(|q| q.into_owned())
                    .unwrap_or_else(|_| s.to_string())
            };
            let path = quote(&history_path.to_string_lossy());
            let shell = quote(&shell);
            // `;` rather than `&&`: a `cat` that fails or is interrupted must
            // not take the whole tab down with it — always exec the shell.
            (
                "/bin/sh".to_string(),
                vec![
                    "-c".to_string(),
                    format!("cat {path} 2>/dev/null; exec {shell}"),
                ],
            )
        } else {
            // Passed as the program, never word-split: $SHELL is a path, not
            // a command line.
            (shell, Vec::new())
        };
        let spawn = Spawn {
            program,
            args,
            env: task_env,
        };
        self.start_terminal(id, spawn, workdir.to_path_buf(), true, cx);
    }

    fn set_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        let new_size = (theme::base_font_size(cx) + delta)
            .clamp(theme::MIN_FONT_SIZE, theme::MAX_FONT_SIZE);
        cx.set_global(theme::FontSettings { base: new_size });
        // The corner radius the library's widgets round by is a fraction of
        // the rem resolved to pixels, so it has to be re-resolved whenever
        // the rem moves.
        theme::sync_component_theme(cx);
        self.state.settings.font_size = new_size;
        self.persist(cx);
        // Terminals re-measure their cell size on next paint; wake them up.
        let views: Vec<_> = self.terminals.values().cloned().collect();
        for view in views {
            view.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }

    fn set_theme(&mut self, mode: theme::ThemeMode, cx: &mut Context<Self>) {
        theme::set_mode(mode, cx);
        self.state.settings.theme = mode;
        self.persist(cx);
        let views: Vec<_> = self.terminals.values().cloned().collect();
        for view in views {
            view.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }

    /// Note where each live shell tab's shell is sitting, so restoring the
    /// tab puts it back there instead of at the agent's workdir — a shell that
    /// came back two directories up from where it was left still showed the
    /// old prompt, replayed out of its scrollback, which made the mismatch
    /// worse than obvious. Returns whether any of them moved.
    ///
    /// Read from the terminals rather than tracked as it happens: a `cd` is
    /// invisible from out here, and polling one symlink per tab at save time
    /// costs nothing.
    fn capture_cwds(&mut self, cx: &App) -> bool {
        let live: HashMap<&String, PathBuf> = self
            .terminals
            .iter()
            .filter_map(|(id, view)| Some((id, view.read(cx).terminal.read(cx).cwd()?)))
            .collect();
        let mut moved = false;
        for project in &mut self.state.projects {
            for agent in &mut project.agents {
                for tab in &mut agent.terminals {
                    // A dead tab keeps its last known directory: nothing can
                    // be read from a process that has exited, and where it was
                    // is still the best place to restart it.
                    let Some(cwd) = live.get(&tab.id) else {
                        continue;
                    };
                    if tab.cwd.as_ref() != Some(cwd) {
                        tab.cwd = Some(cwd.clone());
                        moved = true;
                    }
                }
            }
        }
        moved
    }

    fn persist(&mut self, cx: &mut Context<Self>) {
        self.capture_cwds(cx);
        match self.state_file.save(&self.state) {
            Ok(()) => {}
            // Somebody else wrote the state file. Nothing was lost — this
            // session is parked next to it — but there is no way back from
            // here in this process, so the banner is re-raised on every later
            // save while the log keeps just the first one.
            Err(error @ SaveError::Conflict { .. }) => {
                let message = error.to_string();
                if !self.save_conflict {
                    self.save_conflict = true;
                    log::error(message.clone());
                }
                self.status = Some((message, true));
                cx.notify();
            }
            Err(error) => self.set_status(format!("Failed to save state: {error}"), true, cx),
        }
    }

    /// Take the status line down. The message is in the log either way —
    /// `set_status` writes it there — so dismissing loses nothing.
    fn dismiss_status(&mut self, cx: &mut Context<Self>) {
        self.status = None;
        cx.notify();
    }

    fn set_status(&mut self, message: String, is_error: bool, cx: &mut Context<Self>) {
        if is_error {
            log::error(message.clone());
        } else {
            log::info(message.clone());
        }
        self.status = Some((message, is_error));
        cx.notify();
    }

    // ---- Log panel ----

    fn toggle_log_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = !self.state.settings.log_panel_open;
        self.state.settings.log_panel_open = open;
        if open {
            self.log_version = log::version();
            self.sync_log_text(window, cx);
            self.log_scroll.scroll_to_bottom();
            self.start_log_polling(window, cx);
        } else {
            self.log_task = None;
        }
        self.persist(cx);
        cx.notify();
    }

    /// Put the log into the field that displays it. Called only when the
    /// log has actually changed: rewriting a field drops whatever was
    /// selected in it, and a panel that cleared your selection every tick
    /// would be a panel you cannot copy out of.
    fn sync_log_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = log::entries()
            .into_iter()
            .map(|entry| match entry.level {
                // The level has to survive in the text: one field is one
                // colour, so there is no red line to scan for any more.
                log::Level::Error => format!("{}  error: {}", entry.time, entry.message),
                log::Level::Info => format!("{}  {}", entry.time, entry.message),
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.log_text
            .update(cx, |state, cx| state.set_value(text, window, cx));
    }

    /// Writers to the log have no handle to the UI, so while the panel is
    /// open we poll its version and repaint when it changes.
    fn start_log_polling(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.log_task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(400))
                    .await;
                let keep_polling = this
                    .update_in(cx, |this, window, cx| {
                        if !this.state.settings.log_panel_open {
                            return false;
                        }
                        let version = log::version();
                        if version != this.log_version {
                            this.log_version = version;
                            this.sync_log_text(window, cx);
                            this.log_scroll.scroll_to_bottom();
                            cx.notify();
                        }
                        true
                    })
                    .unwrap_or(false);
                if !keep_polling {
                    break;
                }
            }
        }));
    }

    fn render_log_panel(&self, cx: &Context<Self>) -> gpui::AnyElement {
        let empty = log::entries().is_empty();
        let body = div()
            .p_2()
            .font_family(theme::terminal_font().family.clone())
            .text_size(px(theme::base_font_size(cx) - 1.))
            .when(empty, |body| {
                body.text_color(theme::fg_dim()).child("Nothing logged yet.")
            })
            // One field holding the whole log, so a selection can run across
            // entries and `ctrl-shift-c` takes the lot. The cost is colour:
            // a field is one colour throughout, so the level is written into
            // the line instead of shown in red.
            .when(!empty, |body| {
                body.text_color(theme::fg())
                    .child(ui::readonly_field(&self.log_text))
            });

        let button = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .px_2()
                .py_0p5()
                .rounded(theme::CORNER_RADIUS)
                .text_xs()
                .text_color(theme::fg_dim())
                .cursor_pointer()
                .hover(|s| s.bg(theme::hover_bg()).text_color(theme::fg()))
                .child(label)
        };

        div()
            .flex()
            .flex_col()
            .flex_none()
            .h(px(180.))
            .bg(theme::panel_bg())
            .border_t_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(theme::border())
                    .child(div().text_color(theme::fg_dim()).text_xs().child("Log"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(button("log-clear", "Clear").on_click(cx.listener(
                                |this, _, window, cx| {
                                    log::clear();
                                    this.log_version = log::version();
                                    this.sync_log_text(window, cx);
                                    cx.notify();
                                },
                            )))
                            .child(button("log-close", "×").on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.toggle_log_panel(window, cx);
                                },
                            ))),
                    ),
            )
            .child(
                div()
                    .id("log-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.log_scroll)
                    .child(body),
            )
            .into_any_element()
    }

    // ---- Projects ----

    fn add_project_via_picker(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Add project".into()),
        });
        cx.spawn(async move |this, cx| {
            let picked = match receiver.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                Ok(Ok(None)) => None, // user cancelled
                Ok(Err(error)) => {
                    this.update(cx, |this, cx| {
                        this.set_status(format!("File picker failed: {error}"), true, cx);
                    })
                    .ok();
                    None
                }
                Err(_) => None,
            };
            if let Some(path) = picked {
                this.update(cx, |this, cx| {
                    this.add_project(path.to_string_lossy().into_owned(), cx);
                })
                .ok();
            }
        })
        .detach();
    }

    fn add_project(&mut self, path: String, cx: &mut Context<Self>) {
        if path.is_empty() {
            return;
        }
        let path = PathBuf::from(shellexpand_home(&path));
        if !path.is_dir() {
            self.set_status(format!("Not a directory: {}", path.display()), true, cx);
            return;
        }
        if !planner::is_git_repo(&path) {
            self.set_status(
                format!("Not a git repository: {}", path.display()),
                true,
                cx,
            );
            return;
        }
        if self.state.projects.iter().any(|p| p.path == path) {
            self.set_status("Project already added".into(), true, cx);
            return;
        }
        log::info(format!("project added: {}", path.display()));
        self.state.projects.push(ProjectRecord::new(path));
        self.status = None;
        self.persist(cx);
        cx.notify();
    }

    /// Remove a project — but only once nothing is working in it.
    ///
    /// A project with tasks under it used to go anyway, taking their
    /// terminals and scrollback with it and leaving their worktrees on disk
    /// with nothing referring to them. That also walked straight past the
    /// check [`Self::remove_agent`] makes: one task at a time cannot be
    /// removed while its worktree is dirty, and removing the project did
    /// twenty of them without looking.
    fn remove_project(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(project) = self.state.projects.get(index) else {
            return;
        };
        let tasks = project.agents.len();
        if tasks > 0 {
            let name = project.name.clone();
            self.set_status(
                format!(
                    "{name}: still has {tasks} task{} — remove {} first",
                    if tasks == 1 { "" } else { "s" },
                    if tasks == 1 { "it" } else { "them" }
                ),
                true,
                cx,
            );
            return;
        }
        // An inline edit is positional for groups: the indices behind this
        // project have just shifted out from under it.
        self.inline_edit = None;
        let project = self.state.projects.remove(index);
        for agent in &project.agents {
            let tab_ids: Vec<String> =
                agent.terminals.iter().map(|t| t.id.clone()).collect();
            self.teardown_agent(&agent.id, &tab_ids, cx);
        }
        self.persist(cx);
        cx.notify();
    }

    // ---- Reordering ----

    /// Move `from` to sit where `to` currently is, the usual list-drag
    /// behaviour. Returns the moved element's new index.
    fn reorder<T>(items: &mut Vec<T>, from: usize, to: usize) {
        if from == to || from >= items.len() || to >= items.len() {
            return;
        }
        let item = items.remove(from);
        items.insert(to, item);
    }

    /// A drag only tracks the axis it moves along: leaving the row sideways —
    /// out of the sidebar, or below the tab bar — should not stop the list
    /// from following the pointer.
    fn spans_row(bounds: Bounds<Pixels>, position: Point<Pixels>) -> bool {
        position.y >= bounds.origin.y && position.y < bounds.origin.y + bounds.size.height
    }

    fn spans_column(bounds: Bounds<Pixels>, position: Point<Pixels>) -> bool {
        position.x >= bounds.origin.x && position.x < bounds.origin.x + bounds.size.width
    }

    /// A row/tab claims the drag once the pointer is past its middle, rather
    /// than clear of it: half a row of travel is enough to land in the slot,
    /// and the remaining half is the hysteresis that stops it oscillating.
    fn past_middle(shown_before: bool, middle: Pixels, position: Pixels) -> bool {
        if shown_before {
            position <= middle
        } else {
            position >= middle
        }
    }

    /// Whether `hovered` currently renders before `dragged` — which half of
    /// the hovered row counts depends on the direction of travel, and the
    /// preview, not the stored order, is what the user sees.
    fn shown_before(
        len: usize,
        pending: Option<(usize, usize)>,
        hovered: usize,
        dragged: usize,
    ) -> bool {
        let order = Self::preview_order(len, pending.map(|p| p.0), pending.map(|p| p.1));
        let position = |item: usize| order.iter().position(|&i| i == item).unwrap_or(item);
        position(hovered) < position(dragged)
    }

    /// Display order for a list of `len` items with the pending move applied,
    /// as indices into the real list.
    fn preview_order(len: usize, from: Option<usize>, to: Option<usize>) -> Vec<usize> {
        let mut order: Vec<usize> = (0..len).collect();
        if let (Some(from), Some(to)) = (from, to) {
            Self::reorder(&mut order, from, to);
        }
        order
    }

    /// Commit the previewed move. The preview is authoritative: once the list
    /// has reordered on screen the row under the pointer is the dragged item
    /// itself, so recomputing from the drop target would be a no-op.
    fn apply_drag_target(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(target) = self.drag_target.clone() else {
            return false;
        };
        match target {
            DragTarget::Project { from, to } => self.move_project(from, to, cx),
            DragTarget::Agent {
                project_index,
                from,
                to,
                group,
            } => self.move_agent(project_index, &from, to.as_ref(), group, cx),
            DragTarget::Group { project, from, to } => self.move_group(project, from, to, cx),
            DragTarget::Tab { agent, from, to } => self.move_tab(&agent, &from, &to, cx),
        }
        true
    }

    /// The chrome every row in the sidebar shares — projects, agents, group
    /// headers and the two "new …" rows alike: one line high, its own hover
    /// highlight, and a click target spanning the panel. What tells the kinds
    /// apart is behaviour, not shape, so the caller adds the drag, drop and
    /// click handling and any indentation of its own.
    fn sidebar_row(id: impl Into<ElementId>) -> Stateful<Div> {
        div()
            .id(id)
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .rounded(theme::CORNER_RADIUS)
            .cursor_pointer()
            .hover(|s| s.bg(theme::hover_bg()))
    }

    /// An action at the right end of a sidebar row. Rendered only while its
    /// row is hovered — see [`Workspace::hovered_row`] — so a row at rest is
    /// just its name, with the full width to show it in.
    ///
    /// The tints reach a text glyph through the inherited text style. An
    /// `svg` icon is not text: gpui paints one from its *own* computed
    /// `text.color` and inherits nothing, so an svg passed here has to carry
    /// its colour, and the hover tint reaches only the background behind it.
    fn row_action(
        id: impl Into<ElementId>,
        tint: Hsla,
        hover_tint: Hsla,
        icon: impl IntoElement,
        action: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .flex_none()
            .px_1()
            .rounded(theme::CORNER_RADIUS)
            // The same size as the label beside it, so a glyph action sits
            // on the row's text metrics instead of the panel's default.
            .text_sm()
            .text_color(tint)
            .hover(move |s| s.bg(theme::selected_bg()).text_color(hover_tint))
            .on_click(cx.listener(move |this, _, window, cx| {
                // Without this the row underneath also selects, folds, or
                // opens its own editor.
                cx.stop_propagation();
                action(this, window, cx);
            }))
            .child(icon)
    }

    /// An icon for a sidebar action. Sized in rems like the text beside it,
    /// so both grow together with the font-size setting and keep sharing the
    /// row's baseline — an icon needs no nudging to sit level, and a nudge is
    /// only ever right at the one size it was measured at.
    /// The colour is the svg's own: gpui paints one from its computed text
    /// colour and inherits nothing from the element around it, so an icon
    /// tinted by its container comes out invisible.
    fn row_icon(path: &'static str, color: Hsla) -> gpui::Svg {
        svg().path(path).size_3().text_color(color)
    }

    /// The name a sidebar row carries: one line, taking whatever width the
    /// actions leave it and clipping rather than wrapping.
    fn row_label(text: impl Into<SharedString>, color: Hsla) -> Div {
        div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .child(
                div()
                    .text_color(color)
                    .text_sm()
                    .whitespace_nowrap()
                    .child(text.into()),
            )
    }

    /// What leads an agent's row: a dot for whether its session is up — dim
    /// before it is started, red once it has died — and, while it runs, what
    /// it is doing if an extension can tell.
    fn session_indicator(started: bool, exited: bool, activity: Option<Activity>) -> AnyElement {
        let dot = |color: Hsla| div().text_color(color).text_xs().child("●").into_any_element();
        let indicator = match activity {
            _ if !started => dot(theme::fg_dim()),
            _ if exited => dot(theme::error()),
            None => dot(theme::ok()),
            Some(Activity::Working) => {
                Self::row_icon("icons/hourglass.svg", theme::fg_dim()).into_any_element()
            }
            Some(Activity::Waiting) => {
                Self::row_icon("icons/question.svg", theme::warn()).into_any_element()
            }
            Some(Activity::Done) => Self::row_icon("icons/check.svg", theme::ok()).into_any_element(),
        };
        // As wide as the widest, so the name does not move when it changes.
        div()
            .flex_none()
            .w_3()
            .flex()
            .justify_center()
            .child(indicator)
            .into_any_element()
    }

    /// An agent's name, with what extensions add to it on the same line, so
    /// the row keeps its height.
    fn agent_label(name: String, decoration: RowDecoration) -> Div {
        div()
            .flex()
            .items_center()
            .gap_1()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .child(
                div()
                    .flex_none()
                    .text_color(theme::fg())
                    .text_sm()
                    .whitespace_nowrap()
                    .child(SharedString::from(name)),
            )
            .children(decoration.subtitle.map(|subtitle| {
                div()
                    .min_w_0()
                    .text_color(theme::fg_dim())
                    .text_xs()
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .child(SharedString::from(format!("↳ {subtitle}")))
            }))
            .when(decoration.attention, |label| {
                label.child(div().flex_none().text_color(theme::accent()).text_xs().child("●"))
            })
    }

    /// Record (or clear) the row under the pointer. A row's leave arrives
    /// after the next row's enter, so a leave only clears the state when it
    /// still names the row that set it.
    fn set_hovered_row(&mut self, row: HoveredRow, hovered: bool, cx: &mut Context<Self>) {
        let next = if hovered {
            Some(row)
        } else if self.hovered_row.as_ref() == Some(&row) {
            None
        } else {
            return;
        };
        if self.hovered_row != next {
            self.hovered_row = next;
            cx.notify();
        }
    }

    fn set_drag_target(&mut self, target: DragTarget, cx: &mut Context<Self>) {
        if self.drag_target.as_ref() != Some(&target) {
            self.drag_target = Some(target);
            cx.notify();
        }
    }

    /// Reorder a project's runs. The agents come with it without being
    /// touched: a row belongs to a group by *name*, and the list is drawn
    /// group by group, so moving the header moves everything under it.
    fn move_group(&mut self, project: usize, from: usize, to: usize, cx: &mut Context<Self>) {
        self.drag_target = None;
        if let Some(project) = self.state.projects.get_mut(project) {
            Self::reorder(&mut project.groups, from, to);
        }
        self.persist(cx);
        cx.notify();
    }

    fn move_project(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        self.drag_target = None;
        Self::reorder(&mut self.state.projects, from, to);
        self.persist(cx);
        cx.notify();
    }

    /// Drop an agent onto `to` — or, when `to` is `None`, at the top of
    /// `group`, which is what dropping on a header means. The row adopts the
    /// group it lands in, so one gesture both reorders and regroups.
    fn move_agent(
        &mut self,
        project_index: usize,
        from: &AgentId,
        to: Option<&AgentId>,
        group: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.drag_target = None;
        let Some(project) = self.state.projects.get_mut(project_index) else {
            return;
        };
        let index = |agents: &[AgentRecord], id: &AgentId| {
            agents.iter().position(|agent| &agent.id == id)
        };
        let Some(from) = index(&project.agents, from) else {
            return;
        };
        // Before any move: setting the group doesn't shift indices.
        project.agents[from].group = group.clone();
        match to {
            Some(to) => {
                let Some(to) = index(&project.agents, to) else {
                    return;
                };
                Self::reorder(&mut project.agents, from, to);
            }
            None => {
                let record = project.agents.remove(from);
                let head = project
                    .agents
                    .iter()
                    .position(|agent| agent.group == group)
                    .unwrap_or(project.agents.len());
                project.agents.insert(head, record);
                // Landing in a folded group would put the row somewhere the
                // user can't see it.
                if let Some(index) = group.as_deref().and_then(|g| project.group_index(g)) {
                    project.groups[index].expanded = true;
                }
            }
        }
        // A drop at a run's edge is ambiguous about which side it lands on;
        // this settles it without disturbing the order inside the run.
        project.normalize_agent_order();
        self.persist(cx);
        cx.notify();
    }

    /// The drag currently hovering `project_index`'s agent rows, in the shape
    /// [`ProjectRecord::previewed_agents`] wants.
    fn pending_agent_move(&self, project_index: usize) -> Option<PendingAgentMove<'_>> {
        match &self.drag_target {
            Some(DragTarget::Agent {
                project_index: project,
                from,
                to,
                group,
            }) if *project == project_index => Some(PendingAgentMove {
                from,
                to: to.as_ref(),
                group: group.as_deref(),
            }),
            _ => None,
        }
    }

    fn move_tab(&mut self, agent: &AgentId, from: &str, to: &str, cx: &mut Context<Self>) {
        self.drag_target = None;
        let Some(record) = self.state.agent_mut(agent) else {
            return;
        };
        let index = |id: &str| record.terminals.iter().position(|tab| tab.id == id);
        let (Some(from), Some(to)) = (index(from), index(to)) else {
            return;
        };
        Self::reorder(&mut record.terminals, from, to);
        self.persist(cx);
        cx.notify();
    }

    // ---- Agents ----

    fn open_new_agent_dialog(
        &mut self,
        project_path: PathBuf,
        group: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let environments = self.offered_environments(cx);
        let dialog = cx.new(|cx| {
            NewAgentDialog::new(project_path, group, &self.state.settings, environments, window, cx)
        });
        // Detached rather than stored: the subscription lives no longer than
        // the dialog entity, which the dialog layer drops on close.
        cx.subscribe_in(&dialog, window, |this, dialog, event, window, cx| match event {
            NewAgentEvent::Spawn => this.spawn_agent(dialog, None, window, cx),
            NewAgentEvent::Cancel => this.close_dialog(window, cx),
        })
        .detach();
        let focus = dialog.read(cx).first_focus(cx);
        self.present_dialog(
            dialog,
            dialogs::NEW_AGENT_WIDTH,
            window,
            cx,
        );
        // After presenting, never before: opening the dialog layer focuses
        // the dialog itself, which would take the keyboard off the field.
        window.focus(&focus, cx);
    }

    // ---- Settings ----

    fn open_settings_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<SettingsDialog> {
        let sections: Vec<SettingsSection> = self
            .extensions
            .iter()
            .filter_map(|extension| extension.settings_section(window, cx))
            .collect();
        let (views, saves): (Vec<_>, Vec<_>) = sections
            .into_iter()
            .map(|section| (section.view, section.save))
            .unzip();
        let saves = std::cell::RefCell::new(saves);
        let provided = self.extension_environments(cx);
        let dialog = cx.new(|cx| {
            let mut dialog = SettingsDialog::new(&self.state.settings, window, cx);
            dialog.extra_sections = views;
            dialog.show_provided_environments(
                &provided,
                &self.state.settings.env_additions,
                window,
                cx,
            );
            dialog
        });
        cx.subscribe_in(&dialog, window, move |this, dialog, event, window, cx| match event {
            SettingsEvent::Save => {
                for save in saves.borrow_mut().drain(..) {
                    save(cx);
                }
                let values = dialog.read(cx).values(cx);
                this.save_settings(values, window, cx);
            }
            SettingsEvent::Cancel => this.close_dialog(window, cx),
            // Font size and theme apply immediately, not on save: the state
            // they change is the workspace's (and the theme globals'), which
            // is why the dialog only asks for the change.
            SettingsEvent::AdjustFontSize(delta) => this.set_font_size(*delta, cx),
            SettingsEvent::SetTheme(mode) => this.set_theme(*mode, cx),
        })
        .detach();
        // The dialog is modal, so it has to take the keyboard: without this
        // the terminal keeps focus and typing goes into the PTY behind the
        // dialog.
        let focus = dialog.read(cx).first_focus(cx);
        self.present_dialog(
            dialog.clone(),
            dialogs::SETTINGS_WIDTH,
            window,
            cx,
        );
        window.focus(&focus, cx);
        // Handed back for the focus test; every in-app caller drops it.
        dialog
    }

    /// Dismiss the open dialog and hand the keyboard back to the selected
    /// agent's terminal — otherwise focus dies with the dialog's inputs and
    /// typing goes nowhere until the terminal is clicked. Escape and the
    /// backdrop never come through here: the dialog layer closes itself and
    /// restores the focus it took when it opened.
    fn close_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.close_dialog(cx);
        self.focus_active_terminal(window, cx);
    }

    /// Put the keyboard back in the selected agent's terminal, where it was
    /// before a dialog took it. Separate from closing one, because a dialog
    /// answered on top of another must leave the keyboard to the panel it
    /// uncovers instead.
    fn focus_active_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.selected.clone() {
            if let Some(view) = self.active_terminal(&id) {
                let handle = view.focus_handle(cx);
                window.focus(&handle, cx);
            }
        }
        cx.notify();
    }

    fn save_settings(
        &mut self,
        values: SettingsValues,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let SettingsValues {
            planner_command,
            planner_model,
            terminal_font,
            ui_font,
            presets,
            env_presets,
            env_additions,
            planner_preset,
            planner_env_presets,
            preset_renames,
        } = values;
        self.state.settings.presets = presets;
        // Agents follow presets by name, so a renamed one takes its agents
        // with it. A removed one does not hand them to anything: they keep
        // its name and refuse to start, saying so, until they are given
        // another — not quietly run a different command than yesterday.
        self.state.rename_presets(&preset_renames);
        for (name, additions) in env_additions {
            match additions {
                Some(additions) => self.state.settings.env_additions.insert(name, additions),
                None => self.state.settings.env_additions.remove(&name),
            };
        }
        // Agents and presets hold these by name, so a renamed or deleted one
        // has to stop being referenced rather than silently resolving to
        // nothing on the next start.
        let provided: Vec<String> = self
            .provided_environments(cx)
            .into_iter()
            .map(|provided| provided.name)
            .collect();
        let kept: Vec<&str> = env_presets
            .iter()
            .map(|p| p.name.as_str())
            .chain(provided.iter().map(String::as_str))
            .collect();
        for project in &mut self.state.projects {
            for agent in &mut project.agents {
                agent.env_presets.retain(|name| kept.contains(&name.as_str()));
            }
        }
        for preset in &mut self.state.settings.presets {
            preset.env_presets.retain(|name| kept.contains(&name.as_str()));
        }
        let mut planner_env_presets = planner_env_presets;
        planner_env_presets.retain(|name| kept.contains(&name.as_str()));
        self.state.settings.planner_env_presets = planner_env_presets;
        self.state.settings.env_presets = env_presets;
        self.state.settings.planner_preset = planner_preset;
        self.state.settings.last_preset = self
            .state
            .settings
            .last_preset
            .min(self.state.settings.presets.len().saturating_sub(1));
        self.state.settings.planner_command = planner_command;
        self.state.settings.planner_model = planner_model;
        self.state.settings.terminal_font = terminal_font;
        self.state.settings.ui_font = ui_font;
        self.apply_fonts(cx);
        self.close_dialog(window, cx);
        self.persist(cx);
        cx.notify();
    }

    /// Push the configured font families into the theme and wake every
    /// terminal so it re-measures its cell size, like a font-size change.
    fn apply_fonts(&mut self, cx: &mut Context<Self>) {
        theme::set_fonts(
            &self.state.settings.ui_font,
            &self.state.settings.terminal_font,
        );
        let views: Vec<_> = self.terminals.values().cloned().collect();
        for view in views {
            view.update(cx, |_, cx| cx.notify());
        }
    }

    /// Plan and spawn what the form describes. `done` is for a form that
    /// isn't the modal dialog: it hears of the spawn instead of the dialog
    /// being closed.
    fn spawn_agent(
        &mut self,
        dialog: &Entity<NewAgentDialog>,
        done: Option<SpawnDone>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (project_path, task, group, preset_index, workspace_mode, base, fetch, overrides) = {
            let dialog = dialog.read(cx);
            if dialog.planning {
                return;
            }
            (
                dialog.project_path.clone(),
                dialog.task(cx),
                dialog.group.clone(),
                dialog.preset,
                dialog.workspace_mode,
                dialog.base_branch(cx),
                dialog.fetch,
                dialog.overrides(cx),
            )
        };
        if task.is_empty() {
            return;
        }
        dialog.update(cx, |dialog, cx| {
            dialog.planning = true;
            dialog.error = None;
            cx.notify();
        });
        let (runs, env_presets) = overrides;
        let runs = match runs {
            // Followed by name, and resolved at every start from then on.
            dialogs::Runs::Preset(name) => AgentRuns::Preset(name),
            // A command of its own: flattened here, once, from the preset it
            // was customized from, and nothing downstream knows which preset
            // — let alone which chain of them — that was.
            dialogs::Runs::Own { command, env } => {
                let mut preset = preset_index
                    .and_then(|index| self.state.settings.presets.get(index))
                    .map(|preset| preset.resolved(&self.state.settings.presets))
                    .unwrap_or_else(|| PresetRecord {
                        name: "claude".into(),
                        command: "claude".into(),
                        resume_command: None,
                        env: state::Env::default(),
                        parent: None,
                        template: false,
                        env_presets: Vec::new(),
                    });
                apply_overrides(&mut preset, command, env);
                AgentRuns::Own { command: preset.command, env: preset.env }
            }
        };
        if let Some(index) = preset_index {
            self.state.settings.last_preset = index;
        }
        self.persist(cx);
        cx.notify();

        let repo = project_path.clone();
        let planner_settings = self.planner_settings(&project_path, cx);
        // Weak: escape may close the dialog while the planner runs, and a
        // dead handle is how the completion learns the error has nowhere to
        // go but the status line.
        let dialog = dialog.downgrade();
        cx.spawn_in(window, async move |this, cx| {
            let repo_for_bg = repo.clone();
            let task_for_bg = task.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    // Before the planner, not alongside it: the planner
                    // picks the base branch, and the whole point is that what
                    // it picks is compared against a current remote. A
                    // failure here stops the spawn rather than quietly
                    // measuring against a stale ref — the box exists for
                    // working offline.
                    if fetch {
                        planner::fetch_origin(&repo_for_bg)?;
                    }
                    // Checked before the planner is paid for: a typo here
                    // is the user's to fix, not the LLM's to guess around.
                    if let Some(base) = &base {
                        planner::base_start_point(&repo_for_bg, base)?;
                    }
                    // No fallback: if the planner fails (e.g. usage limit
                    // reached), report it instead of inventing a branch. It
                    // runs even when the workspace is already decided — the
                    // agent's name comes from the task in every mode.
                    let mut plan = planner::plan_task(
                        &repo_for_bg,
                        &task_for_bg,
                        base.as_deref(),
                        &planner_settings,
                    )?;
                    planner::apply_workspace_mode(&mut plan, workspace_mode, &task_for_bg);
                    planner::resolve_workspace(&repo_for_bg, &plan, &task_for_bg)
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                // One task per worktree: git allows one worktree per branch,
                // so a plan naming a branch that is already checked out lands
                // in the directory another agent is working in. Refused here
                // rather than in the planner, because "taken" is a fact about
                // harmonium's agents, not about the repository.
                let outcome = match result {
                    Ok(workspace) => match this.occupant_of(&workspace) {
                        Some(existing) => {
                            // The way out differs by where the collision is.
                            // On a branch, "New worktree" is no help: it keeps
                            // the branch the planner named and would land here
                            // again, so the description has to change. In the
                            // repository root, a worktree is exactly the fix.
                            let (place, advice) = match &workspace.branch {
                                Some(branch) => (
                                    format!("on `{branch}` in {}", workspace.workdir.display()),
                                    "describe this one so it lands on a different branch",
                                ),
                                None => (
                                    format!(
                                        "in the repository root {}",
                                        workspace.workdir.display()
                                    ),
                                    "spawn this one with New worktree instead of Repository root",
                                ),
                            };
                            Err(format!(
                                "`{}` is already working {place} — resume that task, or {advice}",
                                existing.name
                            ))
                        }
                        None => Ok(workspace),
                    },
                    Err(spawn_error) => Err(format!("{spawn_error:#}")),
                };
                match outcome {
                    Ok(workspace) => {
                        if done.is_none() {
                            window.close_dialog(cx);
                        }
                        let spawned = this.finish_spawn(
                            repo, group, task, workspace, runs, env_presets, window, cx,
                        );
                        if let (Some(done), Some((agent, name))) = (done, spawned) {
                            done(SpawnOutcome::Spawned { agent, name }, cx);
                        }
                    }
                    Err(message) => {
                        // Keep the dialog open so the task text isn't lost;
                        // show the error inline for a retry.
                        log::error(message.clone());
                        match dialog.upgrade() {
                            Some(dialog) => dialog.update(cx, |dialog, cx| {
                                dialog.planning = false;
                                dialog.error = Some(message);
                                cx.notify();
                            }),
                            None => this.set_status(message, true, cx),
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The preset the planner runs through, if one is selected and still
    /// exists. Matched by name rather than index so reordering or editing the
    /// list around it doesn't silently repoint the planner at another agent.
    fn planner_preset(&self) -> Option<PresetRecord> {
        let name = self.state.settings.planner_preset.as_deref()?;
        let presets = &self.state.settings.presets;
        presets
            .iter()
            .find(|preset| preset.name == name)
            // Flattened like a spawn's, so planning runs through the same
            // wrapper and environment the work will.
            .map(|preset| preset.resolved(presets))
    }

    fn planner_settings(&self, repo: &Path, cx: &App) -> planner::PlannerSettings {
        let model = self.state.settings.planner_model.clone();
        // The project's own name, not the directory's, so a renamed project
        // is called the same thing while planning as it is once the agent is
        // running — a preset that names a directory after it would otherwise
        // get two.
        let name = self
            .state
            .projects
            .iter()
            .find(|project| project.path == repo)
            .map(|project| project.name.clone())
            .unwrap_or_else(|| state::project_name_from_path(repo));
        let task_vars = planner_task_env(&name, repo);
        // The planner is a one-shot run of the same agent, so it runs with
        // the preset's environment the way an agent would: the user's
        // environments the preset extends — an extension's are for agents —
        // those ticked for the planner, and the preset's own over them.
        let (preset_argv, env) = match self.planner_preset() {
            Some(preset) => {
                let own = &self.state.settings.env_presets;
                let ticked: Vec<String> = preset
                    .env_presets
                    .iter()
                    .filter(|name| own.iter().any(|env| &env.name == *name))
                    .chain(&self.state.settings.planner_env_presets)
                    .cloned()
                    .collect();
                // What an extension itself has bash read sets up an agent's
                // session, so the planner goes without it even where its
                // environment is ticked.
                let agents_only: Vec<String> = self
                    .extension_environments(cx)
                    .iter()
                    .flat_map(|provided| provided.fixed.bash_names())
                    .collect();
                let env = self
                    .environment_with(&ticked, &preset.env, cx)
                    .without(&agents_only);
                let mut vars = task_vars.clone();
                vars.extend(expand_env(&env, &task_vars));
                // All of them, the task variables too: bash fills in what the
                // command names from the planner's environment.
                (planner_argv(&preset, &model, &env.bash_names(), &vars), vars)
            }
            None => (Vec::new(), Vec::new()),
        };
        planner::PlannerSettings {
            command: self.state.settings.planner_command.clone(),
            preset_argv,
            env,
            model,
        }
    }

    /// The agent already working in `workspace`, if any. One task per
    /// directory, the project's own checkout included: two agents editing the
    /// same files is the hazard, and it doesn't get safer just because the
    /// directory happens to be the repository root rather than a worktree.
    fn occupant_of(&self, workspace: &planner::Workspace) -> Option<&AgentRecord> {
        self.state
            .projects
            .iter()
            .flat_map(|project| project.agents.iter())
            .find(|agent| agent.workdir == workspace.workdir)
    }

    fn finish_spawn(
        &mut self,
        project_path: PathBuf,
        group: Option<String>,
        task: String,
        workspace: planner::Workspace,
        runs: AgentRuns,
        env_presets: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(AgentId, String)> {
        let id = uuid::Uuid::new_v4().to_string();
        let record = new_agent_record(id.clone(), &task, &workspace, runs, env_presets);
        // Resolved the way every later start resolves it, so the first one
        // is not the odd one out.
        let launch = record.launch(&self.state.settings.presets);
        let Some(project) = self
            .state
            .projects
            .iter_mut()
            .find(|p| p.path == project_path)
        else {
            self.set_status("Project disappeared while planning".into(), true, cx);
            return None;
        };
        log::info(format!(
            "agent {}: created on {} in {}",
            workspace.agent_name,
            workspace.branch.as_deref().unwrap_or("the base checkout"),
            workspace.workdir.display()
        ));
        project.agents.push(record);
        project.expanded = true;
        // Spawned from a group header: land in that group, unless it was
        // renamed or deleted while the planner was running.
        if let Some(group) = group.filter(|name| project.group_index(name).is_some()) {
            if let Some(agent) = project.agents.last_mut() {
                agent.group = Some(group);
            }
            project.normalize_agent_order();
        }
        self.persist(cx);

        match launch {
            Ok(launch) => {
                self.start_agent_terminal(&id, launch.start, vec![task], workspace.workdir, cx)
            }
            // The preset was removed while the planner ran. The agent is
            // there, with its worktree; it starts once it is given another.
            Err(message) => {
                log::error(message.clone());
                self.set_status(message, true, cx);
            }
        }
        // A brand-new agent has nothing saved to restore.
        self.restored.insert(id.clone());
        self.active_tabs.insert(id.clone(), id.clone());
        if self.terminals.contains_key(&id) {
            self.status = None;
        }
        self.select_agent(id.clone(), window, cx);
        Some((id, workspace.agent_name))
    }

    /// The `+` in the tab bar, and its ctrl-shift-t binding: append a
    /// "Shell N" tab to an agent. No-op for an unknown agent.
    fn add_next_shell_tab(
        &mut self,
        agent_id: AgentId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(next) = self
            .state
            .agent(&agent_id)
            .map(|record| record.terminals.len() + 1)
        else {
            return;
        };
        self.add_terminal_tab(agent_id, format!("Shell {next}"), window, cx);
    }

    /// ctrl-shift-t. Nothing is selected before the first agent is opened, and
    /// then there is no tab bar to add to either.
    fn new_terminal_tab(
        &mut self,
        _: &crate::NewTerminalTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(agent_id) = self.selected.clone() else {
            return;
        };
        self.add_next_shell_tab(agent_id, window, cx);
    }

    // ---- Terminal search ----

    fn search_terminal(
        &mut self,
        _: &crate::SearchTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_search_dialog(window, cx);
    }

    /// Put a yes/no in front of `action`. The pending action lives in this
    /// subscription rather than in a field on the workspace: it is needed
    /// exactly once, when the dialog answers, and a field would be a second
    /// place for "what is being confirmed" to disagree with the dialog on
    /// screen.
    fn confirm(
        &mut self,
        question: impl Into<SharedString>,
        detail: Option<SharedString>,
        confirm_label: &'static str,
        action: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        Self::confirm_with(
            question,
            detail,
            confirm_label,
            None,
            move |this, _, window, cx| action(this, window, cx),
            window,
            cx,
        );
    }

    /// The same, with a tick-box whose state the action is given — for a
    /// confirmation that is not purely yes/no.
    ///
    /// No receiver: it only opens the dialog and hands the answer back
    /// through `cx`, and the workspace it acts on arrives with that answer.
    fn confirm_with(
        question: impl Into<SharedString>,
        detail: Option<SharedString>,
        confirm_label: &'static str,
        checkbox: Option<&'static str>,
        action: impl Fn(&mut Self, bool, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<dialogs::ConfirmDialog> {
        dialogs::confirm(
            question,
            detail,
            confirm_label,
            checkbox,
            move |this: &mut Self, answer, window, cx| {
                // Nothing of ours is open underneath — the workspace asks
                // these from the agent list, not from another panel — so the
                // keyboard goes back to the terminal either way.
                this.focus_active_terminal(window, cx);
                if answer.confirmed {
                    action(this, answer.checked, window, cx);
                }
            },
            window,
            cx,
        )
    }

    fn open_search_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Nothing to search in without a live terminal on screen.
        if self.selected.as_ref().and_then(|id| self.active_terminal(id)).is_none() {
            self.set_status("No terminal to search".into(), true, cx);
            return;
        }
        // Reopening keeps the previous query and options; only the focus and
        // the stale result line are reset. The weak handle upgrades only
        // while the dialog layer still shows the dialog, so this can't
        // stack a second panel.
        if let Some(dialog) = self.search_dialog.as_ref().and_then(|dialog| dialog.upgrade()) {
            dialog.update(cx, |dialog, cx| {
                dialog.status = None;
                cx.notify();
            });
            // Select the old query so the next keystroke replaces it.
            let focus = dialog.read(cx).first_focus(cx);
            window.focus(&focus, cx);
            window.dispatch_action(Box::new(SelectAll), cx);
            cx.notify();
            return;
        }
        let dialog = cx.new(|cx| SearchDialog::new(window, cx));
        self.search_dialog = Some(dialog.downgrade());
        cx.subscribe_in(&dialog, window, |this, dialog, event, window, cx| match event {
            SearchEvent::Search { forward } => this.find_in_terminal(dialog, *forward, cx),
            SearchEvent::Close => this.close_dialog(window, cx),
        })
        .detach();
        let focus = dialog.read(cx).first_focus(cx);
        self.present_dialog(
            dialog,
            dialogs::SEARCH_WIDTH,
            window,
            cx,
        );
        window.focus(&focus, cx);
    }

    /// Run one search step against the terminal the user is looking at, and
    /// write the result line back into the dialog.
    fn find_in_terminal(
        &mut self,
        dialog: &Entity<SearchDialog>,
        forward: bool,
        cx: &mut Context<Self>,
    ) {
        let (query, options) = {
            let dialog = dialog.read(cx);
            (
                dialog.input.read(cx).value().to_string(),
                crate::terminal::SearchOptions {
                    forward,
                    match_case: dialog.match_case,
                    wrap: dialog.wrap,
                },
            )
        };
        let Some(view) = self
            .selected
            .clone()
            .and_then(|id| self.active_terminal(&id))
            .cloned()
        else {
            return;
        };
        let terminal = view.read(cx).terminal.clone();
        let outcome = terminal.update(cx, |terminal, cx| terminal.search(&query, options, cx));
        let message = match outcome {
            Ok(crate::terminal::SearchOutcome::Found { wrapped: true }) => {
                Some(if forward {
                    "Wrapped to the top".to_string()
                } else {
                    "Wrapped to the bottom".to_string()
                })
            }
            Ok(crate::terminal::SearchOutcome::Found { wrapped: false }) => None,
            Ok(crate::terminal::SearchOutcome::NoMatch) => {
                (!query.is_empty()).then(|| format!("No matches for `{query}`"))
            }
            Ok(crate::terminal::SearchOutcome::EndOfBuffer) => Some(
                if forward {
                    "No more matches below — turn on Wrap around"
                } else {
                    "No more matches above — turn on Wrap around"
                }
                .to_string(),
            ),
            Err(error) => Some(format!("{error:#}")),
        };
        dialog.update(cx, |dialog, cx| {
            dialog.status = message;
            cx.notify();
        });
    }

    /// Spawn a fresh shell in the agent's workdir for a new terminal tab.
    fn add_terminal_tab(
        &mut self,
        agent_id: AgentId,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(record) = self.state.agent(&agent_id).cloned() else {
            return;
        };
        let tab_id = uuid::Uuid::new_v4().to_string();
        let task_env = self.agent_task_env(&agent_id, cx);
        self.start_shell_tab(&tab_id, &record.workdir, task_env, cx);
        if let Some(record) = self.state.agent_mut(&agent_id) {
            record.terminals.push(TerminalTabRecord {
                id: tab_id.clone(),
                name: name.clone(),
                cwd: None,
            });
        }
        self.active_tabs.insert(agent_id.clone(), tab_id.clone());
        self.select_agent(agent_id, window, cx);
        self.persist(cx);
    }

    /// Remove a terminal tab. Refuses to remove the agent's own first tab.
    fn remove_terminal_tab(
        &mut self,
        agent_id: AgentId,
        tab_id: String,
        cx: &mut Context<Self>,
    ) {
        if tab_id == agent_id {
            return;
        }
        if let Some(view) = self.terminals.remove(&tab_id) {
            let terminal = view.read(cx).terminal.clone();
            terminal.update(cx, |terminal, _| terminal.discard_history());
        }
        self.terminal_subscriptions.remove(&tab_id);
        // The rename would outlive the tab it was opened on otherwise.
        self.inline_edit = None;
        if let Some(record) = self.state.agent_mut(&agent_id) {
            record.terminals.retain(|t| t.id != tab_id);
        }
        if self
            .active_tabs
            .get(&agent_id)
            .map(|a| a == &tab_id)
            .unwrap_or(false)
        {
            self.active_tabs.insert(agent_id.clone(), agent_id.clone());
        }
        self.persist(cx);
        cx.notify();
    }

    /// Spawn an agent session terminal. Agent commands — and only agent
    /// commands — are configured as a command *line*, so they are run by
    /// bash here and can be replaced wholesale by the test/debug override.
    fn start_agent_terminal(
        &mut self,
        id: &str,
        command: String,
        extra_args: Vec<String>,
        workdir: PathBuf,
        cx: &mut Context<Self>,
    ) {
        // Whatever the last session was doing, this one has not started on.
        self.activities.remove(id);
        let mut auto_answers = Vec::new();
        if let Some(agent) = self.agent_infos(cx).into_iter().find(|agent| agent.id == id) {
            for extension in &self.extensions {
                auto_answers.extend(extension.launch(&agent, cx).auto_answers);
            }
        }
        let (mut argv, task_env) = self.agent_argv(id, &command, &extra_args, cx);
        if let Err(error) = self.run_env_setups(id, &task_env, cx) {
            self.set_status(error, true, cx);
            return;
        }
        // An empty command would run the task as one.
        if argv.is_empty() {
            self.set_status("Empty agent command".into(), true, cx);
            return;
        }
        let program = argv.remove(0);
        let spawn = replaying_scrollback(
            id,
            Spawn {
                program,
                args: argv,
                env: task_env,
            },
        );
        self.start_terminal(id, spawn, workdir, false, cx);
        if self.terminals.contains_key(id) {
            if auto_answers.is_empty() {
                self.auto_answers.remove(id);
            } else {
                self.auto_answers
                    .insert(id.to_string(), (std::time::Instant::now(), auto_answers));
            }
        }
    }

    /// Spawn `program args...` — already resolved, never re-split — and wire
    /// up the view and event subscription for terminal `id`.
    fn start_terminal(
        &mut self,
        id: &str,
        spawn: Spawn,
        workdir: PathBuf,
        persist_history: bool,
        cx: &mut Context<Self>,
    ) {
        #[cfg(test)]
        if let Some(unspawned) = &mut self.unspawned_terminals {
            unspawned.push(id.to_string());
            return;
        }
        log::info(format!(
            "terminal {id}: spawning `{} {}` in {}",
            spawn.program,
            spawn.args.join(" "),
            workdir.display()
        ));
        match Terminal::create(
            id.to_string(),
            spawn.program,
            spawn.args,
            spawn.env,
            workdir,
            persist_history,
            cx,
        ) {
            Ok(terminal) => {
                let terminal_id = id.to_string();
                let subscription = cx.subscribe(
                    &terminal,
                    move |this, _terminal, event: &TerminalEvent, cx| {
                        // Any event means this terminal has produced output,
                        // which retires the outgoing snapshot for its id.
                        this.terminal_painted(&terminal_id, cx);
                        // Plain output already redraws the terminal view
                        // itself; only title/exit change what the workspace
                        // chrome renders.
                        if matches!(event, TerminalEvent::Output) {
                            this.answer_prompts(&terminal_id, cx);
                        }
                        if matches!(event, TerminalEvent::Exited) {
                            log::info(format!("terminal {terminal_id}: process exited"));
                            // An agent's session terminal has the agent's id.
                            this.activities.remove(&terminal_id);
                        }
                        if !matches!(event, TerminalEvent::Output) {
                            cx.notify();
                        }
                    },
                );
                let view = cx.new(|cx| TerminalView::new(terminal, cx));
                self.terminals.insert(id.to_string(), view);
                self.terminal_subscriptions
                    .insert(id.to_string(), subscription);
            }
            Err(error) => {
                self.set_status(format!("Failed to spawn terminal: {error}"), true, cx);
            }
        }
    }

    /// The row's restart action. A session that has exited restarts without
    /// asking — there is nothing to lose. A live one is interrupted, so it
    /// asks first.
    /// Returns the confirmation it raised, or `None` when there was nothing
    /// running to interrupt and the session was simply started again.
    fn restart_agent(
        &mut self,
        id: AgentId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<dialogs::ConfirmDialog>> {
        let running = self
            .terminals
            .get(&id)
            .is_some_and(|view| !view.read(cx).terminal.read(cx).exited);
        if !running {
            // Nothing to interrupt and nothing to ask about: a dead session
            // is resumed straight from the row's own button.
            self.resume_agent(id, false, cx);
            return None;
        }
        let name = self
            .state
            .agent(&id)
            .map(|record| record.name.clone())
            .unwrap_or_default();
        Some(Self::confirm_with(
            format!("Restart the session for “{name}”?"),
            Some(
                "The running session is stopped and started again with \
                 --continue, so it picks up the conversation it had. Shell \
                 tabs are left alone."
                    .into(),
            ),
            "Restart",
            Some("Start a new session (no --continue)"),
            move |this, fresh, _, cx| this.resume_agent(id.clone(), fresh, cx),
            window,
            cx,
        ))
    }

    /// Start this agent's session again. `fresh` leaves the resume flag off,
    /// so the agent opens on nothing rather than on the conversation it had
    /// — for a session that comes back wedged on whatever it was doing, or
    /// one whose history is simply finished with. Nothing is deleted: the
    /// old session is still on disk, this one just does not open it.
    fn resume_agent(&mut self, id: AgentId, fresh: bool, cx: &mut Context<Self>) {
        let Some(record) = self.state.agent(&id).cloned() else {
            return;
        };
        let launch = match record.launch(&self.state.settings.presets) {
            Ok(launch) => launch,
            Err(message) => {
                // Refused before the old session is touched: one that is
                // still running is left running, and a dead one stays on
                // screen with its Resume button for after the fix.
                log::error(message.clone());
                self.set_status(message, true, cx);
                return;
            }
        };

        // Keep the agent terminal around as a snapshot so the previous output
        // stays visible until the resumed process draws its first frame — but
        // shut the superseded process down rather than letting it run on
        // invisibly, and drop its subscription so only the *new* terminal's
        // events can retire the snapshot.
        if let Some(view) = self.terminals.remove(&id) {
            self.terminal_subscriptions.remove(&id);
            let terminal = view.read(cx).terminal.clone();
            terminal.update(cx, |terminal, _| {
                // Handed to the session taking its place, which replays it
                // before starting: `--continue` brings the conversation back
                // but not what was on the screen, and everything that isn't
                // conversation — the command that was run, a build it kicked
                // off, whatever it printed on the way out — is only here.
                let rule = restart_rule(terminal.size.cols());
                terminal.write_history_to(state::terminal_history_path(&id), &rule);
                terminal.forget_history();
                terminal.shutdown();
            });
            self.outgoing_terminals.insert(id.clone(), view);
        }
        // Shell tabs are left running. Restarting the session is about the
        // agent; a shell next to it holds its own state — a directory it was
        // cd'd into, a job in the background, a half-typed command — and
        // replaying scrollback into a fresh one is not the same shell.

        let workdir = record.workdir.clone();
        let (resume, how) = if fresh {
            (launch.start, "starting over with")
        } else {
            (launch.resume, "resuming with")
        };
        log::info(format!("agent {}: {how} `{resume}`", record.name));
        self.start_agent_terminal(&id, resume, Vec::new(), workdir.clone(), cx);
        if !self.terminals.contains_key(&id) {
            // The respawn failed; without the snapshot dropped, the "No live
            // session / Resume" UI would be unreachable for a retry.
            self.outgoing_terminals.remove(&id);
        }
        self.restored.insert(id.clone());
        self.active_tabs.insert(id.clone(), id.clone());
        cx.notify();
    }

    /// Called when a live terminal emits any event: its first output retires
    /// the outgoing snapshot shown in its place.
    fn terminal_painted(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.outgoing_terminals.remove(id).is_some() {
            cx.notify();
        }
    }

    /// Shut down and forget every terminal belonging to an agent, along with
    /// its per-agent UI state. History files are deleted: this is the "gone
    /// for good" path, used when an agent or its whole project is removed.
    fn teardown_agent(
        &mut self,
        id: &AgentId,
        tab_ids: &[String],
        cx: &mut Context<Self>,
    ) {
        for terminal_id in std::iter::once(id.clone()).chain(tab_ids.iter().cloned()) {
            self.terminal_subscriptions.remove(&terminal_id);
            let views = [
                self.terminals.remove(&terminal_id),
                self.outgoing_terminals.remove(&terminal_id),
            ];
            for view in views.into_iter().flatten() {
                let terminal = view.read(cx).terminal.clone();
                terminal.update(cx, |terminal, _| terminal.discard_history());
            }
        }
        self.active_tabs.remove(id);
        self.restored.remove(id);
        self.activities.remove(id);
        if self.selected.as_ref() == Some(id) {
            self.selected = None;
        }
    }

    /// The worktree an agent owns outright, as `(repository, worktree)` —
    /// i.e. the one that may be deleted with it. `None` for the cases where
    /// the directory isn't ours to delete:
    ///
    /// - base mode, where the agent works in the project's own checkout;
    /// - a worktree another agent is also using (git allows one worktree per
    ///   branch, so two tasks on one branch share a directory);
    /// - a workdir that is already gone.
    fn owned_worktree(&self, id: &AgentId, record: &AgentRecord) -> Option<(PathBuf, PathBuf)> {
        let repo = self.state.project_for_agent(id)?.path.clone();
        if record.branch.is_none() || record.workdir == repo || !record.workdir.is_dir() {
            return None;
        }
        let shared = self
            .state
            .projects
            .iter()
            .flat_map(|project| project.agents.iter())
            .any(|other| other.id != *id && other.workdir == record.workdir);
        if shared {
            log::info(format!(
                "agent {}: keeping worktree {}, another agent is using it",
                record.name,
                record.workdir.display()
            ));
            return None;
        }
        Some((repo, record.workdir.clone()))
    }

    /// Remove an agent and delete the worktree it was working in — but only
    /// once that worktree is clean. Deleting a task kills its terminals and
    /// its checkout with no undo, so uncommitted work blocks the whole
    /// operation rather than being thrown away. The branch survives either
    /// way, so anything committed is still reachable afterwards.
    fn remove_agent(&mut self, id: AgentId, cx: &mut Context<Self>) {
        let Some(record) = self.state.agent(&id).cloned() else {
            return;
        };
        if let Some((repo, workdir)) = self.owned_worktree(&id, &record) {
            match planner::is_dirty(&workdir) {
                Ok(true) => {
                    self.set_status(
                        format!(
                            "{}: worktree has uncommitted changes — commit or discard them in {} first",
                            record.name,
                            workdir.display()
                        ),
                        true,
                        cx,
                    );
                    return;
                }
                Err(error) => {
                    self.set_status(
                        format!("{}: cannot check the worktree: {error:#}", record.name),
                        true,
                        cx,
                    );
                    return;
                }
                Ok(false) => {}
            }
            // Before the teardown below: if git refuses, nothing has been
            // killed yet and the agent is left exactly as it was.
            if let Err(error) = planner::remove_worktree(&repo, &workdir) {
                self.set_status(
                    format!("{}: cannot remove the worktree: {error:#}", record.name),
                    true,
                    cx,
                );
                return;
            }
            log::info(format!(
                "agent {}: worktree {} removed, branch {} kept",
                record.name,
                workdir.display(),
                record.branch.as_deref().unwrap_or("(none)")
            ));
        }
        log::info(format!("agent {}: removed", record.name));
        // A refusal from an earlier attempt must not linger next to a delete
        // that just worked.
        self.status = None;
        let tab_ids: Vec<String> = record.terminals.iter().map(|t| t.id.clone()).collect();
        self.teardown_agent(&id, &tab_ids, cx);
        for project in &mut self.state.projects {
            project.agents.retain(|a| a.id != id);
        }
        self.auto_answers.remove(&id);
        self.inline_edit = None;
        self.persist(cx);
        for extension in &self.extensions {
            extension.agent_removed(&id, cx);
        }
        cx.notify();
    }

    fn active_terminal(&self, agent_id: &str) -> Option<&Entity<TerminalView>> {
        let tab_id = self.active_tabs.get(agent_id).cloned().unwrap_or(agent_id.to_string());
        self.terminals.get(&tab_id)
    }

    /// Unfold whatever is hiding an agent's row — its project, its group — so
    /// the agent on screen always has a row in the panel to match.
    fn reveal_agent(&mut self, id: &AgentId) -> bool {
        for project in &mut self.state.projects {
            let Some(agent) = project.agents.iter().find(|agent| &agent.id == id) else {
                continue;
            };
            let group = agent
                .group
                .clone()
                .and_then(|name| project.group_index(&name));
            let mut changed = !project.expanded;
            project.expanded = true;
            if let Some(group) = group.map(|index| &mut project.groups[index]) {
                changed |= !group.expanded;
                group.expanded = true;
            }
            return changed;
        }
        false
    }

    pub(crate) fn has_agent(&self, id: &str) -> bool {
        self.state.agent(id).is_some()
    }

    pub(crate) fn select_agent(&mut self, id: AgentId, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = Some(id.clone());
        self.inline_edit = None;
        if self.reveal_agent(&id) {
            self.persist(cx);
        }
        // Saved agents get their processes spawned the first time they are
        // looked at, not all at once during startup.
        self.restore_agent(&id, cx);
        if let Some(view) = self.active_terminal(&id) {
            let handle = view.focus_handle(cx);
            window.focus(&handle, cx);
        }
        cx.notify();
    }

    fn select_tab(
        &mut self,
        agent_id: AgentId,
        tab_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_tabs.insert(agent_id.clone(), tab_id);
        self.inline_edit = None;
        match self.active_terminal(&agent_id) {
            Some(view) => {
                let handle = view.focus_handle(cx);
                window.focus(&handle, cx);
            }
            // A contributed tab: typing must not go on into the terminal
            // that is no longer on screen.
            None => window.focus(&self.focus_handle, cx),
        }
        cx.notify();
    }

    /// Edit an agent's name and the command it runs.
    ///
    /// A modal rather than the inline rename the row still has on a
    /// double-click: the command is a whole line of shell, and the row is a
    /// sidebar's width. The inline path stays for what it is good at — a quick
    /// rename without leaving the list.
    fn open_agent_dialog(
        &mut self,
        id: AgentId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<AgentDialog>> {
        let record = self.state.agent(&id)?;
        let runs = match &record.preset {
            Some(preset) => dialogs::Runs::Preset(preset.clone()),
            None => dialogs::Runs::Own {
                command: record.command.clone().unwrap_or_default(),
                env: record.env.clone(),
            },
        };
        let (name, attached) = (record.name.clone(), record.env_presets.clone());
        // Cloned because the dialog outlives this borrow of state, and a
        // preset edited later must not change what this dialog offers.
        let presets = self.state.settings.presets.clone();
        let env_presets = self.offered_environments(cx);
        let dialog = cx.new(|cx| AgentDialog::new(&presets, &env_presets, window, cx));
        dialog.update(cx, |dialog, cx| {
            dialog.set_values(&name, &runs, &attached, window, cx)
        });
        cx.subscribe_in(&dialog, window, move |this, dialog, event, window, cx| {
            match event {
                AgentEvent::Cancel => this.close_dialog(window, cx),
                AgentEvent::ShowResolved => this.show_resolved(&id, window, cx),
                AgentEvent::Save => {
                    let values = dialog.read(cx).values(cx);
                    if let Some(record) = this.state.agent_mut(&id) {
                        if !values.name.is_empty() {
                            record.name = values.name;
                        }
                        match values.runs {
                            // Following a preset holds nothing of its own:
                            // a stale command left beside the name would only
                            // be something to mistake for what runs.
                            dialogs::Runs::Preset(preset) => {
                                record.preset = Some(preset);
                                record.command = None;
                                record.env = state::Env::default();
                            }
                            dialogs::Runs::Own { command, env } => {
                                record.preset = None;
                                // An emptied command is a removed one, not a
                                // blank: the agent falls back to the built-in
                                // on its next start rather than running nothing.
                                record.command = (!command.is_empty()).then_some(command);
                                // Emptied the same way: no variables is the
                                // absence of an environment, not a blank one.
                                record.env = env;
                            }
                        }
                        record.env_presets = values.env_presets;
                    }
                    this.close_dialog(window, cx);
                    this.persist(cx);
                    cx.notify();
                }
            }
        })
        .detach();
        let focus = dialog.read(cx).first_focus(cx);
        self.present_dialog(
            dialog.clone(),
            dialogs::AGENT_WIDTH,
            window,
            cx,
        );
        window.focus(&focus, cx);
        Some(dialog)
    }

    fn start_inline_edit(&mut self, id: AgentId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(record) = self.state.agent(&id) else {
            return;
        };
        let name = record.name.clone();
        self.begin_inline_edit(EditTarget::Agent(id), "Agent name", name, window, cx);
    }

    /// Rename a group in place. Also how a group gets its *first* name: a new
    /// one is created unnamed and opens straight into this.
    fn start_group_edit(
        &mut self,
        project: usize,
        group: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(record) = self
            .state
            .projects
            .get(project)
            .and_then(|p| p.groups.get(group))
        else {
            return;
        };
        let name = record.name.clone();
        self.begin_inline_edit(
            EditTarget::Group { project, group },
            "Group name",
            name,
            window,
            cx,
        );
    }

    /// Rename a terminal tab in place. The agent's own tab is not renameable:
    /// it is the session rather than a shell somebody opened, and its label
    /// says so.
    fn start_tab_edit(
        &mut self,
        agent: AgentId,
        tab: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(name) = self
            .state
            .agent(&agent)
            .and_then(|record| record.terminals.iter().find(|t| t.id == tab))
            .map(|record| record.name.clone())
        else {
            return;
        };
        self.begin_inline_edit(EditTarget::Tab { agent, tab }, "Tab name", name, window, cx);
    }

    fn begin_inline_edit(
        &mut self,
        target: EditTarget,
        placeholder: &'static str,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder(placeholder);
            state.set_value(value, window, cx);
            state
        });
        let committed = target.clone();
        let subscription = cx.subscribe(&input, move |this, input, event: &InputEvent, cx| {
            // Escape is handled on the row itself: unlike the dialogs, an
            // inline edit has no overlay to own the key.
            if let InputEvent::PressEnter { .. } = event {
                let text = input.read(cx).value().trim().to_string();
                this.commit_inline_edit(&committed, &text, cx);
            }
        });
        window.focus(&input.focus_handle(cx), cx);
        self.inline_edit = Some(InlineEdit {
            target,
            input,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn commit_inline_edit(&mut self, target: &EditTarget, text: &str, cx: &mut Context<Self>) {
        match target {
            EditTarget::Agent(id) => {
                if let Some(record) = self.state.agent_mut(id) {
                    if !text.is_empty() {
                        record.name = text.to_string();
                    }
                }
            }
            EditTarget::Group { project, group } => {
                let Some(project) = self.state.projects.get_mut(*project) else {
                    return;
                };
                match project.groups.get(*group) {
                    // Nothing is ever named nothing: a group created and left
                    // blank disappears again, and clearing an existing name
                    // keeps the one it had rather than losing its rows.
                    Some(existing) if text.is_empty() => {
                        if existing.name.is_empty() {
                            project.remove_group(*group);
                        }
                    }
                    Some(_) => project.rename_group(*group, text),
                    None => return,
                }
            }
            EditTarget::Tab { agent, tab } => {
                let Some(record) = self
                    .state
                    .agent_mut(agent)
                    .and_then(|record| record.terminals.iter_mut().find(|t| &t.id == tab))
                else {
                    return;
                };
                // A tab cleared to nothing keeps the name it had: an unnamed
                // tab is an unclickable sliver.
                if !text.is_empty() {
                    record.name = text.to_string();
                }
            }
        }
        self.inline_edit = None;
        self.persist(cx);
        cx.notify();
    }

    /// Escape. A group that never got a name goes with it — it only existed
    /// because the rename was open.
    fn cancel_inline_edit(&mut self, cx: &mut Context<Self>) {
        if let Some(InlineEdit {
            target: EditTarget::Group { project, group },
            ..
        }) = &self.inline_edit
        {
            let (project, group) = (*project, *group);
            if let Some(record) = self.state.projects.get_mut(project) {
                if record.groups.get(group).is_some_and(|g| g.name.is_empty()) {
                    record.remove_group(group);
                }
            }
        }
        self.inline_edit = None;
        cx.notify();
    }

    // ---- Groups ----

    /// Add a group to a project and open its name for editing straight away.
    /// Unnamed groups are never persisted: the rename either names it or
    /// takes it away again.
    fn add_group(&mut self, project_index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.state.projects.get_mut(project_index) else {
            return;
        };
        project.groups.push(AgentGroup::new(String::new()));
        let group = project.groups.len() - 1;
        self.start_group_edit(project_index, group, window, cx);
    }

    fn toggle_group(&mut self, project_index: usize, group: usize, cx: &mut Context<Self>) {
        let Some(record) = self
            .state
            .projects
            .get_mut(project_index)
            .and_then(|p| p.groups.get_mut(group))
        else {
            return;
        };
        record.expanded = !record.expanded;
        self.persist(cx);
        cx.notify();
    }

    fn remove_group(&mut self, project_index: usize, group: usize, cx: &mut Context<Self>) {
        let Some(project) = self.state.projects.get_mut(project_index) else {
            return;
        };
        project.remove_group(group);
        // Indices behind it have shifted; an edit still pointing at one would
        // rename the wrong group.
        self.inline_edit = None;
        self.persist(cx);
        cx.notify();
    }

    // ---- Render helpers ----

    /// Empty the filter and put the keyboard back in it, which is where
    /// somebody who just cleared a filter is about to type.
    fn clear_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter
            .update(cx, |state, cx| state.set_value(String::new(), window, cx));
        window.focus(&self.filter.focus_handle(cx), cx);
        cx.notify();
    }

    fn render_sidebar(&self, cx: &Context<Self>) -> gpui::AnyElement {
        // Collapsed: a narrow strip with just an expand button.
        if self.state.settings.sidebar_collapsed {
            return div()
                .flex()
                .flex_col()
                .items_center()
                .w(px(28.))
                .h_full()
                .flex_none()
                .bg(theme::panel_bg())
                .border_r_1()
                .border_color(theme::border())
                .child(div().flex_1())
                .child(
                    div()
                        .id("expand-sidebar")
                        .mb_2()
                        .px_1()
                        .rounded(theme::CORNER_RADIUS)
                        .cursor_pointer()
                        .text_color(theme::fg_dim())
                        .hover(|s| s.bg(theme::hover_bg()).text_color(theme::fg()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.settings.sidebar_collapsed = false;
                            this.persist(cx);
                            cx.notify();
                        }))
                        .child("▸"),
                )
                .into_any_element();
        }

        // As typed: `filter_project` folds the case, and the line that says
        // nothing matched should quote the box, not a flattened copy of it.
        let needle = self.filter.read(cx).value().trim().to_string();
        let filtering = !needle.is_empty();

        let mut list = div().flex().flex_col().gap_0p5().p_2();

        if self.state.projects.is_empty() {
            list = list.child(
                div()
                    .p_2()
                    .text_color(theme::fg_dim())
                    .text_sm()
                    .child("No projects yet — pick a git repository below."),
            );
        }

        let no_matches = |needle: &str| {
            div()
                .p_2()
                .text_color(theme::fg_dim())
                .text_sm()
                .child(format!("Nothing matches “{needle}”."))
        };

        let project_order = {
            let (from, to) = match &self.drag_target {
                Some(DragTarget::Project { from, to }) => (Some(*from), Some(*to)),
                _ => (None, None),
            };
            Self::preview_order(self.state.projects.len(), from, to)
        };
        let mut matched_any = false;
        for project_index in project_order {
            let project = &self.state.projects[project_index];
            let kept = filter_project(project, &needle);
            if kept == Filtered::Nothing {
                continue;
            }
            matched_any = true;
            // A match inside a folded project has to be reachable, so a
            // filter opens what it needs to show. The saved fold is
            // untouched: clearing the filter puts the list back as it was.
            let expanded = project.expanded || filtering;
            let project_path = project.path.clone();

            let hovered_row = HoveredRow::Project(project_index);
            let is_hovered = self.hovered_row.as_ref() == Some(&hovered_row);

            list = list.child(
                Self::sidebar_row(("project", project_index))
                    .py_1()
                    // Tagged so a test can see which rows the filter left:
                    // what the sidebar *draws* is the feature, and the rules
                    // deciding it pass on their own either way.
                    .debug_selector({
                        let name = project.name.clone();
                        move || format!("project:{name}")
                    })
                    .on_hover(cx.listener({
                        let row = hovered_row.clone();
                        move |this, hovered: &bool, _window, cx| {
                            this.set_hovered_row(row.clone(), *hovered, cx)
                        }
                    }))
                    .on_drag(ProjectDrag { index: project_index }, |_, _, _, cx| {
                        cx.new(|_| DragGhost)
                    })
                    .on_drag_move(cx.listener(
                        move |this, event: &gpui::DragMoveEvent<ProjectDrag>, _, cx| {
                            // gpui delivers drag moves to every listener of
                            // this type, hovered or not, so the row has to
                            // check for itself — on the drag axis only.
                            if !Self::spans_row(event.bounds, event.event.position) {
                                return;
                            }
                            let from = event.drag(cx).index;
                            // Hovering the dragged row means "leave the
                            // preview as it is"; treating it as a target
                            // would flip the list back and forth.
                            if from == project_index {
                                return;
                            }
                            let pending = match &this.drag_target {
                                Some(DragTarget::Project { from, to }) => Some((*from, *to)),
                                _ => None,
                            };
                            let shown_before = Self::shown_before(
                                this.state.projects.len(),
                                pending,
                                project_index,
                                from,
                            );
                            let middle =
                                event.bounds.origin.y + event.bounds.size.height / 2.;
                            if !Self::past_middle(shown_before, middle, event.event.position.y) {
                                return;
                            }
                            this.set_drag_target(
                                DragTarget::Project {
                                    from,
                                    to: project_index,
                                },
                                cx,
                            );
                        },
                    ))
                    .on_drop(cx.listener(move |this, drag: &ProjectDrag, _, cx| {
                        if !this.apply_drag_target(cx) {
                            this.move_project(drag.index, project_index, cx);
                        }
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(p) = this.state.projects.get_mut(project_index) {
                            p.expanded = !p.expanded;
                        }
                        this.persist(cx);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_color(theme::fg_dim())
                            .text_sm()
                            .w_4()
                            .child(if expanded { "▾" } else { "▸" }),
                    )
                    .child(Self::row_label(project.name.clone(), theme::fg()))
                    .when(is_hovered, |row| {
                        row.child(Self::row_action(
                            ("new-agent", project_index),
                            theme::accent(),
                            theme::accent(),
                            "+",
                            move |this, window, cx| {
                                this.open_new_agent_dialog(project_path.clone(), None, window, cx);
                            },
                            cx,
                        ))
                        .child(Self::row_action(
                            ("remove-project", project_index),
                            theme::fg_dim(),
                            theme::error(),
                            "×",
                            move |this, _window, cx| this.remove_project(project_index, cx),
                            cx,
                        ))
                    }),
            );

            if expanded {
                if project.agents.is_empty() && project.groups.is_empty() {
                    list = list.child(
                        div()
                            .pl_8()
                            .py_0p5()
                            .text_color(theme::fg_dim())
                            .text_xs()
                            .child("no agents"),
                    );
                }
                let mut rows = project.previewed_agents(self.pending_agent_move(project_index));
                if let Filtered::Agents(kept) = &kept {
                    rows.retain(|(index, _)| kept.contains(index));
                }
                // The ungrouped run comes first and carries no header:
                // ungrouped is the default state, and naming it would make
                // every project pay for a label it never asked for.
                let mut items: Vec<SidebarItem> = rows
                    .iter()
                    .filter(|(_, group)| group.is_none())
                    .map(|(index, _)| SidebarItem::Agent(*index))
                    .collect();
                let group_order = {
                    let (from, to) = match &self.drag_target {
                        Some(DragTarget::Group { project, from, to })
                            if *project == project_index =>
                        {
                            (Some(*from), Some(*to))
                        }
                        _ => (None, None),
                    };
                    Self::preview_order(project.groups.len(), from, to)
                };
                for group in group_order {
                    let record = &project.groups[group];
                    let members: Vec<usize> = rows
                        .iter()
                        .filter(|(_, name)| name.as_deref() == Some(record.name.as_str()))
                        .map(|(index, _)| *index)
                        .collect();
                    // A project that matched shows all of itself, empty
                    // groups included. One that is only lending its name to
                    // some agents shows no header for a group none of them
                    // are in — it would claim there is something under it.
                    if matches!(kept, Filtered::Agents(_)) && members.is_empty() {
                        continue;
                    }
                    items.push(SidebarItem::Header(group));
                    // A folded group keeps its header: it is still a drop
                    // target, and the only way back to what it holds.
                    if record.expanded || filtering {
                        items.extend(members.into_iter().map(SidebarItem::Agent));
                    }
                }
                // An action, not content: a filtered list is something to
                // read, and this is a row that offers to change it.
                if !filtering {
                    items.push(SidebarItem::NewGroup);
                }

                for item in items {
                    let agent_index = match item {
                        SidebarItem::Agent(index) => index,
                        SidebarItem::Header(group) => {
                            list = list
                                .child(self.render_group_header(project_index, group, cx));
                            continue;
                        }
                        SidebarItem::NewGroup => {
                            list = list.child(self.render_new_group_row(project_index, cx));
                            continue;
                        }
                    };
                    let agent = &project.agents[agent_index];
                    // Inline description editing initiated from the sidebar
                    // replaces the whole row with the input.
                    if let Some(edit) = self.inline_edit.as_ref().filter(|edit| {
                        edit.target == EditTarget::Agent(agent.id.clone())
                    }) {
                        list = list.child(
                            div()
                                .ml_4()
                                .my_0p5()
                                // Escape abandons the rename. A dialog gets
                                // this from its overlay; an inline edit has
                                // no overlay, so the row owns the key.
                                .on_key_down(cx.listener(
                                    |this, event: &gpui::KeyDownEvent, _window, cx| {
                                        if event.keystroke.key == "escape" {
                                            this.cancel_inline_edit(cx);
                                            cx.stop_propagation();
                                        }
                                    },
                                ))
                                .child(ui::field(&edit.input)),
                        );
                        continue;
                    }

                    let id = agent.id.clone();
                    let dbl_id = agent.id.clone();
                    let is_selected = self.selected.as_ref() == Some(&agent.id);
                    // An agent with no terminal has not been restored yet,
                    // which is not the same as one whose session died: the
                    // first is normal and silent, the second is the case worth
                    // offering a way out of.
                    let exited = self
                        .terminals
                        .get(&agent.id)
                        .is_some_and(|view| view.read(cx).terminal.read(cx).exited);
                    let decoration = self.extension_row(&agent.id, cx);
                    let indicator = Self::session_indicator(
                        self.terminals.contains_key(&agent.id),
                        exited,
                        self.activities.get(&agent.id).copied(),
                    );
                    let resume_id = agent.id.clone();
                    let remove_id = agent.id.clone();
                    let remove_name = agent.name.clone();
                    let edit_id = agent.id.clone();
                    let hovered_row = HoveredRow::Agent(agent.id.clone());
                    let is_hovered = self.hovered_row.as_ref() == Some(&hovered_row);

                    list = list.child(
                        Self::sidebar_row(("agent", project_index * 1000 + agent_index))
                            .debug_selector({
                                let name = agent.name.clone();
                                move || format!("agent:{name}")
                            })
                            .gap_2()
                            .ml_4()
                            .py_1()
                            .when(is_selected, |s| s.bg(theme::selected_bg()))
                            .on_drag(
                                AgentDrag {
                                    project: project_index,
                                    id: agent.id.clone(),
                                },
                                |_, _, _, cx| cx.new(|_| DragGhost),
                            )
                            .on_drag_move(cx.listener({
                                let target = agent.id.clone();
                                move |this, event: &gpui::DragMoveEvent<AgentDrag>, _, cx| {
                                    if !Self::spans_row(event.bounds, event.event.position) {
                                        return;
                                    }
                                    let drag = event.drag(cx);
                                    if drag.project != project_index {
                                        return;
                                    }
                                    let from = drag.id.clone();
                                    if from == target {
                                        return;
                                    }
                                    let Some(project) =
                                        this.state.projects.get(project_index)
                                    else {
                                        return;
                                    };
                                    // Positions in the *previewed* list, not
                                    // the stored one: the preview is what the
                                    // pointer is travelling over, and with
                                    // groups a pending move can have changed
                                    // which run the row is in.
                                    let rows = project.previewed_agents(
                                        this.pending_agent_move(project_index),
                                    );
                                    let shown = |id: &AgentId| {
                                        rows.iter().position(|(index, _)| {
                                            &project.agents[*index].id == id
                                        })
                                    };
                                    let (Some(hovered), Some(dragged)) =
                                        (shown(&target), shown(&from))
                                    else {
                                        return;
                                    };
                                    let middle =
                                        event.bounds.origin.y + event.bounds.size.height / 2.;
                                    if !Self::past_middle(
                                        hovered < dragged,
                                        middle,
                                        event.event.position.y,
                                    ) {
                                        return;
                                    }
                                    // The row adopts the group of whatever it
                                    // is displacing, so one gesture reorders
                                    // and regroups.
                                    let group = rows[hovered].1.clone();
                                    this.set_drag_target(
                                        DragTarget::Agent {
                                            project_index,
                                            from,
                                            to: Some(target.clone()),
                                            group,
                                        },
                                        cx,
                                    );
                                }
                            }))
                            .on_drop(cx.listener({
                                let target = agent.id.clone();
                                move |this, drag: &AgentDrag, _, cx| {
                                    if this.apply_drag_target(cx) {
                                        return;
                                    }
                                    if drag.project != project_index {
                                        return;
                                    }
                                    let group = this
                                        .state
                                        .projects
                                        .get(project_index)
                                        .and_then(|project| {
                                            let agent = project
                                                .agents
                                                .iter()
                                                .find(|agent| agent.id == target)?;
                                            project.group_of(agent).map(str::to_string)
                                        });
                                    this.move_agent(
                                        project_index,
                                        &drag.id,
                                        Some(&target),
                                        group,
                                        cx,
                                    );
                                }
                            }))
                            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                                if event.click_count() >= 2 {
                                    this.start_inline_edit(dbl_id.clone(), window, cx);
                                } else {
                                    this.select_agent(id.clone(), window, cx);
                                }
                            }))
                            .on_hover(cx.listener({
                                let row = hovered_row.clone();
                                move |this, hovered: &bool, _window, cx| {
                                    this.set_hovered_row(row.clone(), *hovered, cx)
                                }
                            }))
                            .child(indicator)
                            // Name only: the branch used to be shown on a
                            // second line, which doubled the row height for
                            // information the agent name already implies.
                            .child(Self::agent_label(agent.name.clone(), decoration))
                            .when(is_hovered, |row| {
                                row.child(Self::row_action(
                                    ("edit-agent", project_index * 1000 + agent_index),
                                    theme::fg_dim(),
                                    theme::accent(),
                                    Self::row_icon("icons/pencil.svg", theme::fg_dim()),
                                    move |this, window, cx| {
                                        this.open_agent_dialog(edit_id.clone(), window, cx);
                                    },
                                    cx,
                                ))
                                .child(Self::row_action(
                                    ("remove-agent", project_index * 1000 + agent_index),
                                    theme::fg_dim(),
                                    theme::error(),
                                    "×",
                                    move |this, window, cx| {
                                        let id = remove_id.clone();
                                        this.confirm(
                                            format!("Remove agent “{remove_name}”?"),
                                            Some(
                                                "Its terminals are closed and its worktree \
                                                 removed. The branch is kept, and uncommitted \
                                                 changes block the removal."
                                                    .into(),
                                            ),
                                            "Remove",
                                            move |this, _, cx| this.remove_agent(id.clone(), cx),
                                            window,
                                            cx,
                                        )
                                    },
                                    cx,
                                ))
                            })
                            // Last, so it keeps the same slot whether or not
                            // the row is hovered: the two above it appear to
                            // its left rather than pushing it along. A session
                            // that died shows it without a hover — that is the
                            // one thing about a row worth acting on without
                            // going looking, and the red dot is easy to miss.
                            .when(exited || is_hovered, |row| {
                                row.child(Self::row_action(
                                    ("restart-agent-row", project_index * 1000 + agent_index),
                                    theme::accent(),
                                    theme::accent(),
                                    Self::row_icon("icons/rotate.svg", theme::accent()),
                                    move |this, window, cx| {
                                        this.restart_agent(resume_id.clone(), window, cx);
                                    },
                                    cx,
                                ))
                            }),
                    );
                }
            }
        }

        // Adding a project is part of the list rather than a separate button:
        // the row lines up with the project headers, with a `+` where their
        // expand/collapse triangle goes.
        if filtering && !matched_any {
            list = list.child(no_matches(&needle));
        }

        list = list.child(
            Self::sidebar_row("new-project")
                .py_1()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.add_project_via_picker(cx);
                }))
                .child(
                    div()
                        .text_color(theme::accent())
                        .text_sm()
                        .w_4()
                        .child("+"),
                )
                .child(Self::row_label("New project", theme::fg_dim())),
        );

        div()
            .flex()
            .flex_col()
            .w(px(self.state.settings.sidebar_width.clamp(
                MIN_SIDEBAR_WIDTH,
                MAX_SIDEBAR_WIDTH,
            )))
            .h_full()
            .flex_none()
            .bg(theme::panel_bg())
            .border_r_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .pt_2()
                    .child(div().flex_1().min_w_0().child(ui::field(&self.filter)))
                    .when(filtering, |row| {
                        row.child(Self::row_action(
                            "clear-filter",
                            theme::fg_dim(),
                            theme::fg(),
                            "×",
                            |this, window, cx| this.clear_filter(window, cx),
                            cx,
                        ))
                    }),
            )
            .child(
                div()
                    .id("sidebar-list")
                    .flex_1()
                    // Without this the list keeps its full content height and
                    // pushes the footer off the window instead of scrolling.
                    .min_h_0()
                    // Rows already truncate their labels; only the vertical
                    // axis should ever scroll.
                    .overflow_x_hidden()
                    .overflow_y_scroll()
                    .track_scroll(&self.sidebar_scroll)
                    .child(list),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .p_2()
                    .border_t_1()
                    .border_color(theme::border())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .id("collapse-sidebar")
                                    .px_1()
                                    .py_0p5()
                                    .rounded(theme::CORNER_RADIUS)
                                    .text_color(theme::fg_dim())
                                    .text_sm()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme::hover_bg()).text_color(theme::fg()))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.settings.sidebar_collapsed = true;
                                        this.persist(cx);
                                        cx.notify();
                                    }))
                                    .child("◂"),
                            )
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .id("toggle-log")
                                    .px_2()
                                    .py_0p5()
                                    .rounded(theme::CORNER_RADIUS)
                                    .text_sm()
                                    .cursor_pointer()
                                    .text_color(if self.state.settings.log_panel_open {
                                        theme::accent()
                                    } else {
                                        theme::fg_dim()
                                    })
                                    .hover(|s| s.bg(theme::hover_bg()).text_color(theme::fg()))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_log_panel(window, cx);
                                    }))
                                    .child("Log"),
                            )
                            .child(
                        div()
                            .id("open-settings")
                            .px_2()
                            .py_0p5()
                            .rounded(theme::CORNER_RADIUS)
                            .text_color(theme::fg_dim())
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::hover_bg()).text_color(theme::fg()))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_settings_dialog(window, cx);
                            }))
                            .child("⚙"),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// A group header: fold triangle, label, a rule running out to the end
    /// of the row, and actions that appear on hover. The rule is the one from
    /// the sketch, earning its keep as an underline that carries on past the
    /// word rather than adding a second full-width division to a panel that
    /// already has one per project.
    fn render_group_header(
        &self,
        project_index: usize,
        group_index: usize,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let target = EditTarget::Group {
            project: project_index,
            group: group_index,
        };
        let key = project_index * 1000 + group_index;

        // Renaming replaces the header, the way it replaces an agent row.
        if let Some(edit) = self
            .inline_edit
            .as_ref()
            .filter(|edit| edit.target == target)
        {
            return div()
                .ml_4()
                .my_0p5()
                .on_key_down(cx.listener(
                    |this, event: &gpui::KeyDownEvent, _window, cx| {
                        if event.keystroke.key == "escape" {
                            this.cancel_inline_edit(cx);
                            cx.stop_propagation();
                        }
                    },
                ))
                .child(ui::field(&edit.input))
                .into_any_element();
        }

        let Some(project) = self.state.projects.get(project_index) else {
            return div().into_any_element();
        };
        let Some(group) = project.groups.get(group_index) else {
            return div().into_any_element();
        };
        let expanded = group.expanded;
        let name = group.name.clone();
        let project_path = project.path.clone();
        // At rest the header is just label and rule; the actions appear
        // under the pointer, and the rule gives up the width.
        let row = HoveredRow::Group {
            project: project_index,
            group: group_index,
        };
        let hovered = self.hovered_row.as_ref() == Some(&row);

        Self::sidebar_row(("group", key))
            .ml_4()
            .py_0p5()
            // Tagged alongside the project and agent rows, so a test can read
            // the order the sidebar actually draws them in.
            .debug_selector({
                let name = name.clone();
                move || format!("group:{name}")
            })
            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                this.set_hovered_row(row.clone(), *hovered, cx)
            }))
            .on_drag(
                GroupDrag {
                    project: project_index,
                    index: group_index,
                },
                |_, _, _, cx| cx.new(|_| DragGhost),
            )
            // A header hovered by *another header* is an ordering question —
            // above or below — and so needs the half-way test the agent rows
            // use. Hovered by an agent it is not: see the handler below.
            .on_drag_move(cx.listener(
                move |this, event: &gpui::DragMoveEvent<GroupDrag>, _, cx| {
                    if !Self::spans_row(event.bounds, event.event.position) {
                        return;
                    }
                    let drag = event.drag(cx);
                    if drag.project != project_index || drag.index == group_index {
                        return;
                    }
                    let groups = this
                        .state
                        .projects
                        .get(project_index)
                        .map(|project| project.groups.len())
                        .unwrap_or_default();
                    let pending = match &this.drag_target {
                        Some(DragTarget::Group { project, from, to }) if *project == project_index => {
                            Some((*from, *to))
                        }
                        _ => None,
                    };
                    let shown_before =
                        Self::shown_before(groups, pending, group_index, drag.index);
                    let middle = event.bounds.origin.y + event.bounds.size.height / 2.;
                    if !Self::past_middle(shown_before, middle, event.event.position.y) {
                        return;
                    }
                    this.set_drag_target(
                        DragTarget::Group {
                            project: project_index,
                            from: drag.index,
                            to: group_index,
                        },
                        cx,
                    );
                },
            ))
            .on_drop(cx.listener(
                move |this, drag: &GroupDrag, _, cx| {
                    if this.apply_drag_target(cx) {
                        return;
                    }
                    if drag.project == project_index {
                        this.move_group(project_index, drag.index, group_index, cx);
                    }
                },
            ))
            // A header is an unambiguous target — there is no "which half"
            // to resolve — so it claims the drag as soon as it is hovered.
            .on_drag_move(cx.listener({
                let name = name.clone();
                move |this, event: &gpui::DragMoveEvent<AgentDrag>, _, cx| {
                    if !Self::spans_row(event.bounds, event.event.position) {
                        return;
                    }
                    let drag = event.drag(cx);
                    if drag.project != project_index {
                        return;
                    }
                    this.set_drag_target(
                        DragTarget::Agent {
                            project_index,
                            from: drag.id.clone(),
                            to: None,
                            group: Some(name.clone()),
                        },
                        cx,
                    );
                }
            }))
            .on_drop(cx.listener({
                let name = name.clone();
                move |this, drag: &AgentDrag, _, cx| {
                    if this.apply_drag_target(cx) {
                        return;
                    }
                    if drag.project == project_index {
                        this.move_agent(project_index, &drag.id, None, Some(name.clone()), cx);
                    }
                }
            }))
            .on_click(cx.listener(
                move |this, event: &gpui::ClickEvent, window, cx| {
                    if event.click_count() >= 2 {
                        this.start_group_edit(project_index, group_index, window, cx);
                    } else {
                        this.toggle_group(project_index, group_index, cx);
                    }
                },
            ))
            .child(
                div()
                    .w_4()
                    .flex_none()
                    .text_color(theme::fg_dim())
                    .text_xs()
                    .child(if expanded { "▾" } else { "▸" }),
            )
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .text_color(theme::fg_dim())
                    .text_size(theme::label_font_size(cx))
                    .whitespace_nowrap()
                    // Uppercase so it reads as a label rather than as another
                    // row. gpui has no letter-spacing, which is what a label
                    // this small would otherwise want.
                    .child(SharedString::from(name.to_uppercase())),
            )
            // On the label's baseline, not through its middle, so it reads
            // as an underline running off the end of the word. The row centres
            // its children, and centring includes the margin box — so a top
            // margin of 2n drops the line by n. (`items_baseline` lands near
            // the x-height instead, and inset is ignored for a flex child.)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .mt(px(f32::from(theme::label_font_size(cx)) * 0.6))
                    .h(px(1.))
                    .bg(theme::rule()),
            )
            // Only under the pointer, and taking width only then, so at rest
            // the rule runs the full width of the header instead of stopping
            // short at space held for something invisible.
            .when(hovered, |row| {
                row.child(
                    Self::row_action(
                        ("new-group-agent", key),
                        theme::accent(),
                        theme::accent(),
                        "+",
                        {
                            let name = name.clone();
                            move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
                                this.open_new_agent_dialog(
                                    project_path.clone(),
                                    Some(name.clone()),
                                    window,
                                    cx,
                                );
                            }
                        },
                        cx,
                    )
                    // A header's actions sit on the smaller type its label
                    // uses, so they don't outweigh the group they name.
                    .text_xs(),
                )
                .child(
                    Self::row_action(
                        ("remove-group", key),
                        theme::fg_dim(),
                        theme::error(),
                        "×",
                        move |this, _window, cx| this.remove_group(project_index, group_index, cx),
                        cx,
                    )
                    .text_xs(),
                )
            })
            .into_any_element()
    }

    /// Creating a group is a row in the list rather than another button on
    /// the project header — the same call "New project" makes at the bottom
    /// of the panel. It lines up with the headers it creates, with a `+`
    /// where their fold triangle goes.
    fn render_new_group_row(&self, project_index: usize, cx: &Context<Self>) -> gpui::AnyElement {
        Self::sidebar_row(("new-group", project_index))
            .ml_4()
            .py_0p5()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.add_group(project_index, window, cx);
            }))
            .child(
                div()
                    .w_4()
                    .flex_none()
                    .text_color(theme::accent())
                    .text_xs()
                    .child("+"),
            )
            .child(
                div()
                    .text_color(theme::fg_dim())
                    .text_size(theme::label_font_size(cx))
                    .whitespace_nowrap()
                    .child("NEW GROUP"),
            )
            .into_any_element()
    }

    fn render_tabs(
        &self,
        agent: &AgentRecord,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let active_id = self
            .active_tabs
            .get(&agent.id)
            .cloned()
            .unwrap_or_else(|| agent.id.clone());

        let tab =
            |id: &str,
             label: String,
             active: bool,
             shell_tab: bool,
             agent_id: AgentId,
             on_click: Box<dyn Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static>,
             cx: &Context<Self>| {
                let tab_id: SharedString = format!("tab-{id}").into();
                let tab_id_for_close = id.to_string();
                let close_label = label.clone();
                let owner_id = agent_id.clone();
                let mut tab = div()
                    .id(tab_id)
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_1()
                    .cursor_pointer()
                    .border_r_1()
                    .border_color(theme::border())
                    .text_color(if active {
                        theme::accent()
                    } else {
                        theme::fg()
                    })
                    .hover(|s| s.bg(theme::hover_bg()))
                    .on_click(cx.listener(on_click))
                    .child(
                        div()
                            .max_w(px(140.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_sm()
                            .child(SharedString::from(label)),
                    );

                if shell_tab {
                    // Only shell tabs move; the agent tab is the session
                    // itself and stays first.
                    let drag_agent = agent_id.clone();
                    let drag_id = id.to_string();
                    let drop_agent = agent_id.clone();
                    let drop_id = id.to_string();
                    let move_agent = agent_id.clone();
                    let move_id = id.to_string();
                    tab = tab
                        .on_drag(
                            TabDrag {
                                agent: drag_agent,
                                id: drag_id,
                            },
                            |_, _, _, cx| cx.new(|_| DragGhost),
                        )
                        .on_drag_move(cx.listener(
                            move |this, event: &gpui::DragMoveEvent<TabDrag>, _, cx| {
                                if !Self::spans_column(event.bounds, event.event.position) {
                                    return;
                                }
                                let drag = event.drag(cx);
                                if drag.agent != move_agent {
                                    return;
                                }
                                if drag.id == move_id {
                                    return;
                                }
                                let Some(record) = this.state.agent(&move_agent) else {
                                    return;
                                };
                                let index = |id: &str| {
                                    record.terminals.iter().position(|tab| tab.id == id)
                                };
                                let (Some(hovered), Some(dragged)) =
                                    (index(&move_id), index(&drag.id))
                                else {
                                    return;
                                };
                                let pending = match &this.drag_target {
                                    Some(DragTarget::Tab { from, to, .. }) => {
                                        index(from).zip(index(to))
                                    }
                                    _ => None,
                                };
                                let shown_before = Self::shown_before(
                                    record.terminals.len(),
                                    pending,
                                    hovered,
                                    dragged,
                                );
                                let middle = event.bounds.origin.x + event.bounds.size.width / 2.;
                                if !Self::past_middle(shown_before, middle, event.event.position.x)
                                {
                                    return;
                                }
                                this.set_drag_target(
                                    DragTarget::Tab {
                                        agent: move_agent.clone(),
                                        from: drag.id.clone(),
                                        to: move_id.clone(),
                                    },
                                    cx,
                                );
                            },
                        ))
                        .on_drop(cx.listener(move |this, drag: &TabDrag, _, cx| {
                            if this.apply_drag_target(cx) {
                                return;
                            }
                            if drag.agent == drop_agent {
                                this.move_tab(&drop_agent, &drag.id, &drop_id, cx);
                            }
                        }));
                    tab = tab.child(
                        div()
                            .id(SharedString::from(format!("close-{tab_id_for_close}")))
                            .ml_1()
                            .text_color(theme::fg_dim())
                            .hover(|s| s.text_color(theme::error()))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                let owner = owner_id.clone();
                                let tab = tab_id_for_close.clone();
                                this.confirm(
                                    format!("Close terminal “{close_label}”?"),
                                    Some("Its scrollback is discarded.".into()),
                                    "Close",
                                    move |this, _, cx| {
                                        this.remove_terminal_tab(owner.clone(), tab.clone(), cx)
                                    },
                                    window,
                                    cx,
                                );
                            }))
                            .child("×"),
                    );
                }

                tab.into_any_element()
            };

        let mut row = div()
            .flex()
            .flex_none()
            .items_center()
            .border_b_1()
            .border_color(theme::border());

        // Agent tab (always first).
        let agent_id = agent.id.clone();
        row = row.child(tab(
            &agent.id,
            "Agent".to_string(),
            active_id == agent.id,
            false,
            agent.id.clone(),
            Box::new(move |this, _: &ClickEvent, window, cx| {
                this.select_tab(agent_id.clone(), agent_id.clone(), window, cx);
            }),
            cx,
        ));

        // Extra terminal tabs, in the order a hovering drag would leave them.
        let tab_order = {
            let (from, to) = match &self.drag_target {
                Some(DragTarget::Tab {
                    agent: dragged_agent,
                    from,
                    to,
                }) if *dragged_agent == agent.id => (
                    agent.terminals.iter().position(|tab| &tab.id == from),
                    agent.terminals.iter().position(|tab| &tab.id == to),
                ),
                _ => (None, None),
            };
            Self::preview_order(agent.terminals.len(), from, to)
        };
        for tab_index in tab_order {
            let tab_record = &agent.terminals[tab_index];
            let target = EditTarget::Tab {
                agent: agent.id.clone(),
                tab: tab_record.id.clone(),
            };
            // Being renamed: the field stands in for the tab, the way it
            // stands in for a sidebar row.
            if let Some(edit) = self
                .inline_edit
                .as_ref()
                .filter(|edit| edit.target == target)
            {
                row = row.child(Self::render_tab_edit(edit, cx));
                continue;
            }
            let tab_id = tab_record.id.clone();
            let owner_id = agent.id.clone();
            let rename_agent = agent.id.clone();
            let rename_tab = tab_record.id.clone();
            row = row.child(tab(
                &tab_record.id,
                tab_record.name.clone(),
                active_id == tab_record.id,
                true,
                agent.id.clone(),
                Box::new(move |this, event: &ClickEvent, window, cx| {
                    if event.click_count() >= 2 {
                        this.start_tab_edit(
                            rename_agent.clone(),
                            rename_tab.clone(),
                            window,
                            cx,
                        );
                    } else {
                        this.select_tab(owner_id.clone(), tab_id.clone(), window, cx);
                    }
                }),
                cx,
            ));
        }

        for contribution in self.extension_tabs(&agent.id, cx) {
            let tab_id = format!("{EXTENSION_TAB_PREFIX}{}", contribution.id);
            let owner_id = agent.id.clone();
            let select_id = tab_id.clone();
            row = row.child(tab(
                &tab_id,
                contribution.title.to_string(),
                active_id == tab_id,
                false,
                agent.id.clone(),
                Box::new(move |this, _: &ClickEvent, window, cx| {
                    this.select_tab(owner_id.clone(), select_id.clone(), window, cx);
                }),
                cx,
            ));
        }

        // Add new terminal tab.
        let add_agent_id = agent.id.clone();
        row = row.child(
            div()
                .id("add-terminal-tab")
                .px_2()
                .py_1()
                .cursor_pointer()
                .text_color(theme::accent())
                .hover(|s| s.bg(theme::hover_bg()))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.add_next_shell_tab(add_agent_id.clone(), window, cx);
                }))
                .child("+"),
        );

        row.into_any_element()
    }

    /// A tab with its name opened for editing. It keeps the tab's own box —
    /// the same horizontal padding and the same divider — so the row it sits
    /// in doesn't jog when a rename opens; the field supplies the height,
    /// which is the control metric every other one-line input is drawn on.
    fn render_tab_edit(edit: &InlineEdit, cx: &Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .items_center()
            .px_1()
            .border_r_1()
            .border_color(theme::border())
            // Escape abandons the rename. A dialog gets this from its
            // overlay; an inline edit has no overlay, so the tab owns the key.
            .on_key_down(cx.listener(
                |this, event: &gpui::KeyDownEvent, _window, cx| {
                    if event.keystroke.key == "escape" {
                        this.cancel_inline_edit(cx);
                        cx.stop_propagation();
                    }
                },
            ))
            // As wide as a tab label is ever allowed to get, rather than as
            // wide as this one happens to be: a field that shrink-wrapped a
            // short name would leave nowhere to type a longer one. The tabs
            // behind it move over for the difference and back again on
            // commit, which is the rename showing where it is.
            .child(div().w(px(140.)).child(ui::field(&edit.input)))
            .into_any_element()
    }

    fn resume_button(id: AgentId, cx: &Context<Self>) -> Stateful<Div> {
        ui::control("resume-agent")
            .px_3()
            .bg(theme::selected_bg())
            .border_color(theme::border())
            .text_color(theme::accent())
            .hover(|s| s.bg(theme::hover_bg()))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.resume_agent(id.clone(), false, cx);
            }))
            .child("Resume session")
    }

    fn render_main_pane(&self, cx: &Context<Self>) -> impl IntoElement {
        let selected = self
            .selected
            .as_ref()
            .and_then(|id| self.state.agent(id).cloned());

        let mut pane = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme::bg());

        match selected {
            None => {
                pane = pane.child(
                    div()
                        .flex()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .text_color(theme::fg_dim())
                        .child("Select an agent, or spawn one with + next to a project."),
                );
            }
            Some(agent) => {
                let id = agent.id.clone();
                let resume_id = id.clone();
                pane = pane
                    .child(self.render_tabs(&agent, cx))
                    .child(div().h_px().bg(theme::border()));
                let active_tab_id = self
                    .active_tabs
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| id.clone());
                let contributed = active_tab_id
                    .strip_prefix(EXTENSION_TAB_PREFIX)
                    .map(|tab| {
                        self.extension_tabs(&id, cx)
                            .into_iter()
                            .find(|contribution| contribution.id.as_ref() == tab)
                            .map(|contribution| contribution.view)
                    });
                if let Some(contributed) = contributed {
                    // A tab that has since gone away shows the session.
                    let view = contributed.or_else(|| {
                        self.terminals.get(&id).map(|view| view.clone().into())
                    });
                    pane = pane.child(div().flex_1().min_h_0().overflow_hidden().children(view));
                } else if let Some(outgoing) = self.outgoing_terminals.get(&active_tab_id) {
                    // A resume is in progress: show the superseded terminal's
                    // last screen. The live terminal is still laid out (so it
                    // gets a size) but invisible until its first output
                    // removes this entry.
                    let mut stack = div()
                        .flex_1()
                        .overflow_hidden()
                        .relative()
                        .child(outgoing.clone());
                    if let Some(view) = self.active_terminal(&id) {
                        stack = stack.child(
                            div()
                                .absolute()
                                .inset_0()
                                .overflow_hidden()
                                .invisible()
                                .child(view.clone()),
                        );
                    }
                    pane = pane.child(stack);
                } else if let Some(view) = self.active_terminal(&id) {
                    pane = pane.child(div().flex_1().overflow_hidden().child(view.clone()));
                } else {
                    pane = pane.child(
                        div()
                            .flex()
                            .flex_1()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_color(theme::fg_dim())
                                    .child("No live session for this agent."),
                            )
                            .child(Self::resume_button(resume_id.clone(), cx)),
                    );
                }
            }
        }

        if self.state.settings.log_panel_open {
            pane = pane.child(self.render_log_panel(cx));
        }

        if let Some((message, is_error)) = &self.status {
            let tint = if *is_error {
                theme::error()
            } else {
                theme::fg_dim()
            };
            pane = pane.child(
                div()
                    .flex()
                    .items_start()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .border_t_1()
                    .border_color(theme::border())
                    .text_xs()
                    .text_color(tint)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(ui::selectable("status-message", message.clone())),
                    )
                    // Dismissable, because the line stays until something
                    // else replaces it — and the thing it is reporting is
                    // often the last thing that happens for a while.
                    .child(
                        Self::row_action(
                            "dismiss-status",
                            tint,
                            theme::fg(),
                            "×",
                            |this, _window, cx| this.dismiss_status(cx),
                            cx,
                        )
                        .text_xs()
                        // Tagged so a test can assert the line comes with a
                        // way out of it, not just with a message.
                        .debug_selector(|| "dismiss-status".into()),
                    ),
            );
        }

        pane
    }

    /// Hand a dialog view to gpui-component's dialog layer. From here on
    /// the layer owns everything about the dialog: the backdrop, the focus
    /// trap, escape — and, deliberately, the only record that it is open at
    /// all (its builder keeps the view alive). The builder just wraps the
    /// view, so re-running it every frame touches nothing of ours.
    fn present_dialog(
        &mut self,
        view: impl Into<gpui::AnyView>,
        width: dialogs::DialogWidth,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        dialogs::present(view, width, window, cx);
    }
}

/// How `command` — a command line as the user wrote it — is run: by bash,
/// with `vars` in its environment and whatever is passed after it as `"$@"`.
/// The program and the arguments up to there.
///
/// What bash reads is the command as written, but for what keeps it saying
/// what it said before bash read it, all outside quotes — inside them a
/// reference is bash's:
/// - a variable in `bash_vars` is written in as its value stands, each
///   value with those before it written in the same way;
/// - any other variable that is set is quoted, so it is one argument
///   wherever it is named, as if given to the program directly;
/// - a line break is a space, so a command written over several lines is
///   still one command.
///
/// `-u` makes a variable nobody set an error naming it, where it would
/// otherwise quietly be nothing — `${NAME:-}` says nothing is fine. `-f`
/// keeps a value from being taken for a pattern of file names.
pub fn bash_command(
    command: &str,
    bash_vars: &[String],
    vars: &[(String, String)],
) -> (String, Vec<String>) {
    // The last assignment wins, as it does for the process.
    let lookup = |name: &str| {
        vars.iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let written: Vec<(&str, &str)> = bash_vars
        .iter()
        .filter_map(|name| Some((name.as_str(), lookup(name)?)))
        .collect();
    let is_set = |name: &str| lookup(name).is_some() || std::env::var_os(name).is_some();
    let script = format!("{} \"$@\"", for_bash(command, &written, &is_set));
    (
        "bash".to_string(),
        vec!["-euf".into(), "-c".into(), script, "bash".into()],
    )
}

/// `text` as [`bash_command`] hands it to bash, with `written` the variables
/// bash reads, in order, and their values.
fn for_bash(text: &str, written: &[(&str, &str)], is_set: &dyn Fn(&str) -> bool) -> String {
    let name_length = |text: &str| {
        text.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(text.len())
    };
    // A value sees only the variables before it.
    let write_in = |name: &str| {
        let at = written.iter().position(|(written, _)| *written == name)?;
        Some(for_bash(written[at].1, &written[..at], is_set))
    };
    let mut out = String::with_capacity(text.len());
    let mut quote: Option<&str> = None;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let escaped = |rest: &str| 1 + rest[1..].chars().next().map_or(0, char::len_utf8);
        let taken = match (quote, c) {
            (Some("'"), '\'') | (Some("$'"), '\'') | (Some("\""), '"') => {
                quote = None;
                1
            }
            (Some("'"), _) => c.len_utf8(),
            (Some("$'"), '\\') | (Some("\""), '\\') | (None, '\\') => escaped(rest),
            (None, '\'') => {
                quote = Some("'");
                1
            }
            (None, '"') => {
                quote = Some("\"");
                1
            }
            (None, '\n') => {
                out.push(' ');
                rest = &rest[1..];
                continue;
            }
            (None, '$') => {
                let after = &rest[1..];
                if after.starts_with('\'') {
                    quote = Some("$'");
                    2
                } else if after.starts_with('$') {
                    2
                } else if let Some(inner) = after.strip_prefix('(') {
                    // A command of its own: bash's rules inside.
                    planner::substitution_end(inner).map_or(1, |end| end + 3)
                } else {
                    let (length, name, default) = match after.strip_prefix('{') {
                        Some(inner) => match state::braces_end(inner) {
                            Some(end) => {
                                let reference = &inner[..end];
                                match state::with_default(reference) {
                                    Some((name, empty, default)) => {
                                        (end + 3, name, Some((empty, default)))
                                    }
                                    None => (end + 3, reference, None),
                                }
                            }
                            None => (1, "", None),
                        },
                        None => {
                            let length = name_length(after);
                            (length + 1, &after[..length], None)
                        }
                    };
                    if is_var_name(name) {
                        if let Some(value) = write_in(name) {
                            match default {
                                Some((true, default)) if value.is_empty() => {
                                    out.push_str(&for_bash(default, written, is_set))
                                }
                                _ => out.push_str(&value),
                            }
                            rest = &rest[length..];
                            continue;
                        }
                        if is_set(name) {
                            out.push('"');
                            out.push_str(&rest[..length]);
                            out.push('"');
                            rest = &rest[length..];
                            continue;
                        }
                    }
                    length
                }
            }
            _ => c.len_utf8(),
        };
        out.push_str(&rest[..taken]);
        rest = &rest[taken..];
    }
    out
}

/// Whether a saved scrollback file is worth replaying into a new shell.
///
/// The file is written whole or not at all, but that only binds the writer:
/// a power cut can still hand back a file the filesystem never finished
/// storing, which on ext4 and friends means a run of NUL bytes. Replaying
/// that dumps binary at the shell, and its half-finished escape sequences
/// swallow the first thing the prompt prints. A NUL is a reliable tell,
/// because a capture never contains one — `capture_history` writes the empty
/// cell out as a space. Rubble is deleted rather than kept: the tab comes
/// back empty, which beats coming back broken every start from now on.
fn replayable_history(path: &Path) -> bool {
    let Ok(contents) = std::fs::read(path) else {
        return false;
    };
    if contents.is_empty() {
        return false;
    }
    if contents.contains(&0) {
        log::error(format!(
            "discarded unreadable scrollback {} — the tab starts empty",
            path.display()
        ));
        let _ = std::fs::remove_file(path);
        return false;
    }
    true
}

/// A rule across the terminal marking where one session ended and the one
/// replacing it begins, written into the hand-off after the scrollback.
/// Without it the replayed output runs straight into the new session's and
/// reads as one continuous run — which is exactly what it is not.
///
/// Drawn at the width of the terminal being replaced. The new one inherits
/// that width, being the same tab in the same window, and a rule is the one
/// thing that looks wrong at any other.
///
/// UTC, like the log panel and for the same reason: local time needs a
/// timezone database. It says so, rather than leaving the reader to guess
/// which clock a bare `14:03:22` is on.
fn restart_rule(columns: usize) -> String {
    let label = format!(" restarted {} UTC ", log::timestamp());
    let width = columns.max(1);
    let labelled = label.chars().count() + 4 <= width;
    let rule = if labelled {
        let fill = width - label.chars().count();
        // Split left and right rather than centred by padding: a rule with
        // its label pushed off-centre by a rounding is a rule that looks
        // like a mistake.
        format!("{}{label}{}", "─".repeat(fill / 2), "─".repeat(fill - fill / 2))
    } else {
        // Too narrow to say anything. The break is still worth drawing.
        "─".repeat(width)
    };
    // Dim, and a blank line above: it is a seam in the output, not a heading.
    format!("\n\x1b[2m{rule}\x1b[0m\n")
}

/// Print the scrollback saved for `id` into the new PTY before `spawn`'s
/// program takes it over, so a restarted agent comes back with what was on
/// its screen rather than an empty one. Left alone when there is nothing
/// saved, which is every start but a restart.
///
/// What survives on screen is mostly whatever ran *around* the agent — a
/// wrapper's setup output, a mount that failed, the command line itself.
/// The agent may well clear the screen or take the alternate one the moment
/// it starts, and then the replay is only visible until it does. That is
/// not a reason to skip it: the wrapper's output is the part that is gone
/// for good otherwise, since the session itself comes back with
/// `--continue`.
///
/// The file is a hand-off between one session and the next, not a record
/// kept on disk, so it is removed as it is read — unlike a shell tab's,
/// which is its scrollback across app restarts too.
///
/// `exec`, so the agent is still the PTY's own child rather than something
/// under a shell: its pid is what the tab's working directory is read from,
/// and a `sh` left in the middle would report its own.
fn replaying_scrollback(id: &str, spawn: Spawn) -> Spawn {
    let path = state::terminal_history_path(id);
    if !replayable_history(&path) {
        return spawn;
    }
    let quote = |s: &str| {
        shlex::try_quote(s)
            .map(|q| q.into_owned())
            .unwrap_or_else(|_| s.to_string())
    };
    let path = quote(&path.to_string_lossy());
    let command = std::iter::once(&spawn.program)
        .chain(spawn.args.iter())
        .map(|word| quote(word))
        .collect::<Vec<_>>()
        .join(" ");
    Spawn {
        program: "/bin/sh".to_string(),
        // `;` rather than `&&`, as in a shell tab: a `cat` that fails must
        // not take the session down with it.
        args: vec![
            "-c".to_string(),
            format!("cat {path} 2>/dev/null; rm -f {path}; exec {command}"),
        ],
        env: spawn.env,
    }
}

/// `env`'s values expanded against `vars` and against every variable before
/// them in `env`, so one entry can build on another.
fn expand_env(env: &state::Env, vars: &[(String, String)]) -> Vec<(String, String)> {
    let mut scope = vars.to_vec();
    let start = scope.len();
    for var in env.vars() {
        // One bash reads is passed on as written: bash fills it in where the
        // command names it.
        let value = if var.bash {
            var.value.clone()
        } else {
            expand_value(&var.value, &scope)
        };
        scope.push((var.name.clone(), value));
    }
    scope.split_off(start)
}

/// Environment harmonium provides for one agent's processes: the agent
/// session, its resumes, and its shell tabs. Preset commands can reference
/// these with `$VAR` (see [`bash_command`]), which is how an isolation preset
/// learns what to mount: a worktree's `.git` is a *file* pointing into the
/// main repository's `.git/worktrees/`, so a container that sees only the
/// workdir has no working git.
fn task_env(
    agent: Option<&AgentId>,
    project_name: &str,
    project_path: &Path,
    workdir: &Path,
    branch: Option<&str>,
) -> Vec<(String, String)> {
    let mut env = vec![
        // Not `HARMONIUM_TASK_`, unlike everything under it: the project is
        // what the tasks belong to, and outlives any of them.
        (
            "HARMONIUM_PROJECT_NAME".to_string(),
            project_name.to_string(),
        ),
        (
            "HARMONIUM_TASK_GIT_ROOT".to_string(),
            project_path.to_string_lossy().into_owned(),
        ),
        (
            "HARMONIUM_TASK_WORKDIR".to_string(),
            workdir.to_string_lossy().into_owned(),
        ),
    ];
    // Absent while planning, for the same reason the branch is: there is no
    // agent yet, and an empty value would read as one with a blank id.
    // Stable for the life of the agent — it is what the session is saved
    // under — so it is the thing to name a per-agent resource after.
    if let Some(agent) = agent {
        env.push(("HARMONIUM_TASK_AGENT_ID".to_string(), agent.clone()));
    }
    // Deliberately absent rather than empty when the agent works on whatever
    // the base checkout has out: `${HARMONIUM_TASK_BRANCH}` then stays
    // literal, which is visible, instead of silently vanishing.
    if let Some(branch) = branch {
        env.push(("HARMONIUM_TASK_BRANCH".to_string(), branch.to_string()));
    }
    env
}

/// What the sidebar filter leaves of one project: nothing, the whole thing,
/// or some of its agents.
#[derive(Debug, PartialEq, Eq)]
enum Filtered {
    /// The project itself matches, so all of it is shown — the agents under
    /// a matching project are part of what was asked for, not candidates to
    /// be filtered again.
    Project,
    /// The project does not match but these agents do, by index. Shown under
    /// their project, because an agent with no project over it is an agent
    /// you cannot tell apart from one in another repository.
    Agents(Vec<usize>),
    /// Neither, so the project is not drawn at all.
    Nothing,
}

/// Apply `needle` to one project. Case-insensitive substring, not a pattern
/// language: the thing being searched is a list of names someone typed, and
/// `.` or `*` in one of those means itself.
///
/// `needle` is taken as typed and folded here. Expecting it folded already
/// made this quietly wrong for anyone who passed what was in the box.
fn filter_project(project: &ProjectRecord, needle: &str) -> Filtered {
    let needle = needle.to_lowercase();
    if needle.is_empty() || project.name.to_lowercase().contains(&needle) {
        return Filtered::Project;
    }
    let agents: Vec<usize> = project
        .agents
        .iter()
        .enumerate()
        .filter(|(_, agent)| agent.name.to_lowercase().contains(&needle))
        .map(|(index, _)| index)
        .collect();
    if agents.is_empty() {
        Filtered::Nothing
    } else {
        Filtered::Agents(agents)
    }
}

/// The task variables that exist before there is a task: the project is
/// known, a worktree is not. `WORKDIR` is the repository itself, which is
/// where the planner runs, so a preset that mounts either still resolves.
pub fn planner_task_env(project_name: &str, repo: &Path) -> Vec<(String, String)> {
    task_env(None, project_name, repo, repo, None)
}

/// A planner preset's command, run the way an agent's is: see
/// [`bash_command`]. The prompt goes after it.
pub fn planner_argv(
    preset: &PresetRecord,
    model: &str,
    bash_vars: &[String],
    vars: &[(String, String)],
) -> Vec<String> {
    let (program, args) = bash_command(&preset.planner_command(model), bash_vars, vars);
    std::iter::once(program).chain(args).collect()
}

/// The record a spawn creates. A preset it follows is held by name and
/// nothing of the preset's own is copied beside it — there would only be a
/// copy to drift from it; a command of its own is held as given.
fn new_agent_record(
    id: AgentId,
    task: &str,
    workspace: &planner::Workspace,
    runs: AgentRuns,
    env_presets: Vec<String>,
) -> AgentRecord {
    let (preset, command, env) = match runs {
        AgentRuns::Preset(name) => (Some(name), None, state::Env::default()),
        AgentRuns::Own { command, env } => (None, Some(command), env),
    };
    AgentRecord {
        id,
        name: workspace.agent_name.clone(),
        description: task.to_string(),
        workdir: workspace.workdir.clone(),
        branch: workspace.branch.clone(),
        preset,
        command,
        // Never written: derived from `command` by `resume_command()`.
        resume_command: None,
        env,
        env_presets,
        terminals: Vec::new(),
        group: None,
    }
}

/// What a new agent runs, as the spawn form decided it.
enum AgentRuns {
    /// Follow this preset, by name.
    Preset(String),
    /// Run this, flattened from the form.
    Own { command: String, env: state::Env },
}

/// Fold the spawn dialog's command and environment into the preset the task
/// is starting from, for a task customized away from it.
///
/// What the dialog holds wins: both fields were filled from the preset when
/// it was picked and may since have been changed for this one task. An
/// emptied command falls back to the preset's, because clearing a field is
/// not a way to ask for an agent that runs nothing — an emptied environment
/// *is* meaningful, though, so that one is taken as given.
fn apply_overrides(preset: &mut PresetRecord, command: String, env: state::Env) {
    if !command.is_empty() {
        preset.command = command;
    }
    preset.env = env;
}

/// How long one environment's setup script gets. Longer than a `$(…)`:
/// a setup may well copy or create something, where a substitution is
/// expected to answer a question. It is the window's thread either way, so
/// there is still a cap.
const SETUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Run one environment's setup script with bash, in `workdir`, with the
/// agent's resolved environment. `Err` carries what to put in the status
/// line; the script's own stderr is in it, since that is what says why.
fn run_setup(
    name: &str,
    script: &str,
    vars: &[(String, String)],
    workdir: &Path,
) -> Result<(), String> {
    use std::io::Read as _;

    let mut child = std::process::Command::new("bash");
    child
        .arg("-c")
        .arg(script)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (key, value) in vars {
        child.env(key, value);
    }
    if workdir.is_dir() {
        child.current_dir(workdir);
    }
    let mut child = child
        .spawn()
        .map_err(|error| format!("environment `{name}`: cannot run its setup: {error}"))?;

    // Polled, not waited on: this is the thread that draws the window.
    let deadline = std::time::Instant::now() + SETUP_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "environment `{name}`: its setup ran longer than {}s",
                    SETUP_TIMEOUT.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
            Err(error) => {
                return Err(format!("environment `{name}`: its setup failed: {error}"))
            }
        }
    };
    if status.success() {
        return Ok(());
    }
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    Err(format!(
        "environment `{name}`: its setup exited {}{}",
        status.code().unwrap_or(-1),
        if stderr.trim().is_empty() {
            String::new()
        } else {
            format!(" — {}", snippet_line(stderr.trim()))
        }
    ))
}

/// The first line of `text`, shortened: a status line is one line.
fn snippet_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();
    if line.chars().count() > 120 {
        format!("{}…", line.chars().take(120).collect::<String>())
    } else {
        line.to_string()
    }
}

/// How long a `$(…)` in an environment value gets before it is abandoned.
/// It runs on the thread that is drawing the window, so a command that never
/// returns would take the whole app with it; five seconds is long enough for
/// `git rev-parse` on a cold cache and short enough to notice.
const SUBSTITUTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Resolve one environment value: `$VAR` and `$$` in the text, `$(command)`
/// by running it through bash.
///
/// Both in a single left-to-right pass, because the order matters and the
/// obvious two passes get it wrong: what a command *prints* is data, and
/// expanding it again would rewrite a `$` that came out of the command. A
/// password holding `$HOME` is the case that shows it — the output is
/// inserted exactly as the command gave it, which is what a shell does too.
///
/// Run with `vars` as the environment and the agent's workdir as the
/// working directory, so the usual things work: `$(git rev-parse
/// --abbrev-ref HEAD)`, `$(nproc)`, `$(secret-tool lookup …)`.
///
/// `$$(` is the literal-dollar escape, so it yields the text rather than
/// running anything. A command that fails, cannot be started, or runs past
/// [`SUBSTITUTION_TIMEOUT`] leaves its `$(…)` as written and says so in the
/// log — visible in what the agent is handed, where an empty string would
/// look like a value somebody meant.
fn expand_value(text: &str, vars: &[(String, String)]) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    // Start of the run of ordinary text waiting to be expanded.
    let mut literal = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            i += 1;
            continue;
        }
        match bytes.get(i + 1) {
            // An escaped dollar stays in the literal run, so the `(` after
            // `$$(` is text and `$$$(…)` still runs.
            Some(b'$') => i += 2,
            Some(b'(') => {
                out.push_str(&expand_vars(&text[literal..i], vars));
                let Some(end) = planner::substitution_end(&text[i + 2..]) else {
                    crate::log::error(format!(
                        "environment: `{}` has no closing `)` — left as written",
                        &text[i..]
                    ));
                    out.push_str(&text[i..]);
                    return out;
                };
                let close = i + 2 + end;
                match run_substitution(&text[i + 2..close], vars) {
                    // Verbatim. Expanding it again would reach into a value
                    // the command produced.
                    Some(output) => out.push_str(&output),
                    None => out.push_str(&text[i..=close]),
                }
                i = close + 1;
                literal = i;
            }
            _ => i += 1,
        }
    }
    out.push_str(&expand_vars(&text[literal..], vars));
    out
}

/// Run one substitution through bash. `None` when it could not be run, said
/// it failed, or took too long — the caller then keeps the text as written.
fn run_substitution(command: &str, vars: &[(String, String)]) -> Option<String> {
    use std::io::Read as _;

    let workdir = vars
        .iter()
        .rev()
        .find(|(key, _)| key == "HARMONIUM_TASK_WORKDIR")
        .map(|(_, value)| PathBuf::from(value))
        .filter(|path| path.is_dir());
    let mut child = std::process::Command::new("bash");
    child
        .arg("-c")
        .arg(command)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // Everything resolved so far, so a substitution can build on the task
    // variables and on the entries above it.
    for (name, value) in vars {
        child.env(name, value);
    }
    if let Some(workdir) = &workdir {
        child.current_dir(workdir);
    }
    let mut child = match child.spawn() {
        Ok(child) => child,
        Err(error) => {
            crate::log::error(format!("environment: cannot run `{command}`: {error}"));
            return None;
        }
    };

    // Polled rather than waited on: this is the window's thread.
    let deadline = std::time::Instant::now() + SUBSTITUTION_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                crate::log::error(format!(
                    "environment: `{command}` ran longer than {}s — left as written",
                    SUBSTITUTION_TIMEOUT.as_secs()
                ));
                return None;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
            Err(error) => {
                crate::log::error(format!("environment: `{command}` failed: {error}"));
                return None;
            }
        }
    };

    let mut stdout = String::new();
    if let Some(mut pipe) = child.stdout.take() {
        let _ = pipe.read_to_string(&mut stdout);
    }
    if !status.success() {
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr);
        }
        crate::log::error(format!(
            "environment: `{command}` exited {} — left as written{}",
            status.code().unwrap_or(-1),
            if stderr.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", stderr.trim())
            }
        ));
        return None;
    }
    // Trailing newlines go, as a shell drops them; anything else is the value.
    Some(stdout.trim_end_matches('\n').to_string())
}

/// Expand `$NAME` and `${NAME}` in one command word against `vars`, falling
/// back to the process environment. Commands are exec'd without a shell, so
/// without this a preset's `-v $HARMONIUM_TASK_GIT_ROOT:/repo` would reach
/// the program literally.
///
/// Unknown names are left as written rather than expanded to nothing: an
/// empty expansion would turn a typo into a plausible-looking `-v :/repo`,
/// whereas the literal text points straight at the mistake. `$$` is a
/// literal `$`. Asking for nothing is said the way bash says it:
/// `${NAME:-default}` is the default where `NAME` is unset or empty, and
/// `${NAME-default}` where it is unset.
fn expand_vars(word: &str, vars: &[(String, String)]) -> String {
    let lookup = |name: &str| -> Option<String> {
        if !is_var_name(name) {
            return None;
        }
        // From the end: the list is ordered oldest first and a name may be
        // assigned more than once — a preset overriding a task variable, or
        // each link of an inheritance chain having its say. The last entry is
        // the one the process is given, so it has to be the one a reference
        // sees too, or a value could be overridden for the agent and not for
        // the assignment on the next line.
        vars.iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .or_else(|| std::env::var(name).ok())
    };
    let mut out = String::with_capacity(word.len());
    let mut chars = word.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('$') => {
                chars.next();
                out.push('$');
            }
            Some('{') => {
                chars.next();
                let rest: String = chars.clone().collect();
                if let Some(end) = state::braces_end(&rest) {
                    if let Some((name, unset_if_empty, default)) =
                        state::with_default(&rest[..end])
                    {
                        match lookup(name).filter(|value| !(unset_if_empty && value.is_empty())) {
                            Some(value) => out.push_str(&value),
                            None => out.push_str(&expand_vars(default, vars)),
                        }
                        for _ in rest[..=end].chars() {
                            chars.next();
                        }
                        continue;
                    }
                }
                let mut name = String::new();
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '}' {
                        closed = true;
                        break;
                    }
                    name.push(c);
                }
                match lookup(&name).filter(|_| closed) {
                    Some(value) => out.push_str(&value),
                    None => {
                        out.push_str("${");
                        out.push_str(&name);
                        if closed {
                            out.push('}');
                        }
                    }
                }
            }
            _ => {
                let mut name = String::new();
                while let Some(&c) = chars.peek() {
                    if c.is_ascii_alphanumeric() || c == '_' {
                        name.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                match lookup(&name) {
                    Some(value) => out.push_str(&value),
                    None => {
                        out.push('$');
                        out.push_str(&name);
                    }
                }
            }
        }
    }
    out
}

fn shellexpand_home(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return format!("{home}/{rest}");
        }
    }
    path.to_string()
}

impl Focusable for Workspace {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.renders += 1;
        }
        // A release outside the list never reaches a drop handler, but the
        // preview showed where the item would land, so commit it rather than
        // snapping back.
        if self.drag_target.is_some() && !cx.has_active_drag() {
            self.apply_drag_target(cx);
        }

        // Scale rem-based sizes (text_sm/text_xs etc.) with the base font
        // size; at the default size this yields the standard 16px rem.
        window.set_rem_size(theme::rem_size(cx));

        let mut root = div()
            .id("workspace")
            // Key bindings with a context predicate only match against a
            // non-empty context stack, so the root names itself — this is what
            // makes `!TextInput` (ctrl-shift-t) resolvable at all.
            .key_context("Workspace")
            .track_focus(&self.focus_handle)
            .relative()
            .flex()
            .size_full()
            .bg(theme::bg())
            .text_size(theme::ui_font_size(cx))
            .font_family(theme::ui_font().family.clone())
            .on_action(cx.listener(Self::new_terminal_tab))
            .on_action(cx.listener(Self::search_terminal))
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                if this.resizing_sidebar {
                    if event.pressed_button == Some(gpui::MouseButton::Left) {
                        this.state.settings.sidebar_width = f32::from(event.position.x)
                            .clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH);
                        cx.notify();
                    } else {
                        // Button released outside the window.
                        this.resizing_sidebar = false;
                        this.persist(cx);
                        cx.notify();
                    }
                }
            }))
            .on_mouse_up(
                gpui::MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.resizing_sidebar {
                        this.resizing_sidebar = false;
                        this.persist(cx);
                        cx.notify();
                    }
                }),
            )
            .child(self.render_sidebar(cx));

        if !self.state.settings.sidebar_collapsed {
            root = root.child(
                div()
                    .id("sidebar-resize-handle")
                    .w(px(5.))
                    .h_full()
                    .flex_none()
                    .ml(px(-3.))
                    .cursor_col_resize()
                    .hover(|s| s.bg(theme::accent()))
                    .when(self.resizing_sidebar, |s| s.bg(theme::accent()))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.resizing_sidebar = true;
                            cx.notify();
                        }),
                    ),
            );
        }

        root = root.child(self.render_main_pane(cx));

        root
    }
}

/// The window's root view: the workspace, as a cached view.
///
/// gpui-component's `Root` draws its layers — dialogs among them — after the
/// view it is handed. Handed the workspace directly, every frame a dialog
/// needed would rebuild the workspace too; behind this view, it is reused
/// until it notifies.
pub struct WindowRoot {
    workspace: Entity<Workspace>,
}

impl WindowRoot {
    pub fn new(workspace: Entity<Workspace>) -> Self {
        Self { workspace }
    }
}

impl Render for WindowRoot {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        // Cached: dialogs are drawn over it, on every frame one scrolls or a
        // cursor blinks in it, and rebuilding the whole sidebar and terminal
        // under them each time is what made dialogs crawl. The workspace
        // still redraws whenever it notifies.
        div().relative().size_full().child(
            gpui::AnyView::from(self.workspace.clone())
                .cached(gpui::StyleRefinement::default().size_full()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars() -> Vec<(String, String)> {
        task_env(
            Some(&"agent-1".to_string()),
            // Renamed in the UI, so it is not the directory's name: what the
            // variable carries is the project's own.
            "Harmonium",
            Path::new("/repos/harmonium"),
            Path::new("/data/worktrees/fix-login"),
            Some("fix-login"),
        )
    }

    /// A scrollback file the filesystem never finished storing must not be
    /// replayed: it goes to the shell verbatim, so a NUL-padded tail would
    /// dump binary into every future session of that tab. Losing the
    /// scrollback once beats a tab that opens broken from now on.
    #[test]
    fn a_scrollback_file_lost_to_a_power_cut_is_discarded() {
        let dir = std::env::temp_dir().join(format!("harmonium-scrollback-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let missing = dir.join("never-written.txt");
        assert!(!replayable_history(&missing));

        let empty = dir.join("empty.txt");
        std::fs::write(&empty, "").unwrap();
        assert!(!replayable_history(&empty));

        // What a clean save leaves: styled text, no NUL anywhere, because
        // `capture_history` writes the empty cell out as a space.
        let good = dir.join("good.txt");
        std::fs::write(&good, "\x1b[1mcargo build\x1b[0m\nFinished\n").unwrap();
        assert!(replayable_history(&good));
        assert!(good.exists(), "a good file is left alone");

        // What the power cut leaves: the tail the disk never got, as zeroes.
        let torn = dir.join("torn.txt");
        std::fs::write(&torn, b"cargo build\n\0\0\0\0").unwrap();
        assert!(!replayable_history(&torn));
        assert!(!torn.exists(), "rubble is cleared, not replayed next time too");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What the program `argv` — as [`bash_command`] builds it — starts
    /// gets, run with `vars` and `extra` after it: one line per argument,
    /// its own name first. The programs these tests name are not there, so
    /// a stand-in prints what it was given; what bash said instead, when it
    /// stopped.
    fn received(
        argv: &[String],
        vars: &[(String, String)],
        extra: &[&str],
    ) -> Result<Vec<String>, String> {
        let mut argv = argv.to_vec();
        argv[3] = format!("command_not_found_handle() {{ printf '%s\n' \"$@\"; }}; {}", argv[3]);
        // By path: the PATH below would hide it too.
        assert_eq!(argv[0], "bash");
        let output = std::process::Command::new("/bin/bash")
            .args(&argv[1..])
            .args(extra)
            .envs(vars.iter().cloned())
            // Nothing found, so nothing real runs, `claude` least of all.
            .env("PATH", "/nonexistent")
            .output()
            .expect("bash runs");
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).lines().map(str::to_string).collect())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).into_owned())
        }
    }

    fn launched(
        command: &str,
        bash_vars: &[&str],
        vars: &[(&str, &str)],
    ) -> Result<Vec<String>, String> {
        let bash_vars: Vec<String> = bash_vars.iter().map(|name| name.to_string()).collect();
        let vars: Vec<(String, String)> =
            vars.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect();
        let (program, args) = bash_command(command, &bash_vars, &vars);
        let argv: Vec<String> = std::iter::once(program).chain(args).collect();
        received(&argv, &vars, &["the task"])
    }

    #[test]
    fn a_variable_bash_reads_is_written_into_the_command() {
        let vars = [
            ("FLAGS", "--a 'b c'"),
            // The last one wins, as it does for the process.
            ("FLAGS", "--x --y=$PATHY 'one arg'"),
            ("PATHY", "/some dir"),
        ];
        assert_eq!(
            launched("claude $FLAGS -v $PATHY:/p", &["FLAGS"], &vars).unwrap(),
            ["claude", "--x", "--y=/some dir", "one arg", "-v", "/some dir:/p", "the task"],
            "PATHY, which bash doesn't read, is one argument wherever it is named"
        );
    }

    /// Quotes mean what bash makes of them: in the command, in a value bash
    /// reads, and around a reference — and in any other value they are
    /// just characters.
    #[test]
    fn quotes_are_bashs_wherever_they_are_written() {
        let vars = [
            ("A", "it's \"x\""),
            ("F", "--a 'b c' \"d e\" $A"),
            ("G", "$F --g"),
            ("EMPTY", ""),
        ];
        let run = |command: &str| launched(command, &["F", "G", "EMPTY"], &vars).unwrap();
        let a = "it's \"x\"";
        assert_eq!(
            run(r#"claude "--x=$A" '--y=$A' --z="$A" $A"#),
            ["claude", &format!("--x={a}"), "--y=$A", &format!("--z={a}"), a, "the task"]
        );
        assert_eq!(
            run(r#"claude "it's" 'say "hi"' don\'t $'it\'s $A'"#),
            ["claude", "it's", "say \"hi\"", "don't", "it's $A", "the task"]
        );
        // Written in where it stands outside quotes, each value with the
        // ones before it written in too.
        assert_eq!(
            run("claude $G"),
            ["claude", "--a", "b c", "d e", a, "--g", "the task"]
        );
        // Inside quotes the reference is bash's, and bash has the value as
        // written: one argument in double quotes, none in single.
        assert_eq!(
            run(r#"claude "$F" '$F'"#),
            ["claude", "--a 'b c' \"d e\" $A", "$F", "the task"]
        );
        // And empty, a default stands in.
        assert_eq!(run("claude ${EMPTY:-'x y'}"), ["claude", "x y", "the task"]);
    }

    #[test]
    fn a_command_is_read_by_bash() {
        let vars = [("PATHY", "/some dir"), ("EMPTY", "")];
        // Quoting is bash's: single quotes keep `$` as it is.
        assert_eq!(
            launched("claude '$PATHY' \"$PATHY\" a\\ b", &[], &vars).unwrap(),
            ["claude", "$PATHY", "/some dir", "a b", "the task"]
        );
        // A line break is a space, as it was before bash read commands.
        assert_eq!(
            launched("claude\n  --x \\\n  --y", &[], &vars).unwrap(),
            ["claude", "--x", "--y", "the task"]
        );
        // A variable that is set but empty is still an argument.
        assert_eq!(launched("claude $EMPTY", &[], &vars).unwrap(), ["claude", "", "the task"]);
        // Leading assignments reach only this process.
        assert_eq!(
            launched("A=1 printf '%s\\n' \"$PATHY\"", &[], &vars).unwrap(),
            ["/some dir", "the task"]
        );
        // One nobody set is an error naming it; where nothing is fine, the
        // command says so.
        let error = launched("claude $HARMONIUM_NOT_SET", &[], &vars).unwrap_err();
        assert!(error.contains("HARMONIUM_NOT_SET"), "{error}");
        assert_eq!(
            launched("claude ${HARMONIUM_NOT_SET:-} ${HARMONIUM_NOT_SET:---x}", &[], &vars)
                .unwrap(),
            ["claude", "--x", "the task"]
        );
        // A substitution is a command of its own, by bash's rules.
        assert_eq!(
            launched("claude $(printf '%s' \"$PATHY\")", &[], &vars).unwrap(),
            ["claude", "/some", "dir", "the task"]
        );
        // And a value is never taken for a pattern of file names.
        assert_eq!(launched("claude *", &[], &vars).unwrap(), ["claude", "*", "the task"]);
    }

    #[test]
    fn task_env_vars() {
        assert_eq!(
            vars(),
            vec![
                ("HARMONIUM_PROJECT_NAME".to_string(), "Harmonium".to_string()),
                (
                    "HARMONIUM_TASK_GIT_ROOT".to_string(),
                    "/repos/harmonium".to_string()
                ),
                (
                    "HARMONIUM_TASK_WORKDIR".to_string(),
                    "/data/worktrees/fix-login".to_string()
                ),
                ("HARMONIUM_TASK_AGENT_ID".to_string(), "agent-1".to_string()),
                ("HARMONIUM_TASK_BRANCH".to_string(), "fix-login".to_string()),
            ]
        );
        // No branch and no agent: the variables are absent, not empty. The
        // planner runs before either exists, and `${HARMONIUM_TASK_AGENT_ID}`
        // staying literal there is visible, where an empty expansion would
        // quietly name a per-agent resource after nothing.
        let root = Path::new("/repos/harmonium");
        let base = task_env(None, "harmonium", root, root, None);
        assert!(base.iter().all(|(k, _)| k != "HARMONIUM_TASK_BRANCH"));
        assert!(base.iter().all(|(k, _)| k != "HARMONIUM_TASK_AGENT_ID"));
        assert_eq!(base, planner_task_env("harmonium", root));
        // The project is named whether or not there is a task in it — unlike
        // the branch and the agent id, which the planner runs without.
        assert!(base.iter().any(|(k, v)| k == "HARMONIUM_PROJECT_NAME" && v == "harmonium"));
    }

    #[test]
    fn expands_task_vars() {
        let vars = vars();
        assert_eq!(
            expand_vars("$HARMONIUM_TASK_GIT_ROOT:/repo", &vars),
            "/repos/harmonium:/repo"
        );
        assert_eq!(
            expand_vars("${HARMONIUM_TASK_WORKDIR}/sub", &vars),
            "/data/worktrees/fix-login/sub"
        );
        assert_eq!(expand_vars("no-vars-here", &vars), "no-vars-here");
    }

    #[test]
    fn expansion_falls_back_to_process_env() {
        // SAFETY: single-threaded test process; no other thread reads the env.
        unsafe { std::env::set_var("HARMONIUM_TEST_EXPAND", "from-process") };
        assert_eq!(
            expand_vars("$HARMONIUM_TEST_EXPAND", &vars()),
            "from-process"
        );
        // Task vars win over the process environment.
        unsafe { std::env::set_var("HARMONIUM_TASK_GIT_ROOT", "/wrong") };
        assert_eq!(
            expand_vars("$HARMONIUM_TASK_GIT_ROOT", &vars()),
            "/repos/harmonium"
        );
        unsafe { std::env::remove_var("HARMONIUM_TASK_GIT_ROOT") };
        unsafe { std::env::remove_var("HARMONIUM_TEST_EXPAND") };
    }

    #[test]
    fn unknown_vars_stay_literal() {
        let vars = vars();
        assert_eq!(
            expand_vars("$HARMONIUM_TASK_NOPE:/repo", &vars),
            "$HARMONIUM_TASK_NOPE:/repo"
        );
        assert_eq!(expand_vars("${NOPE_UNSET}", &vars), "${NOPE_UNSET}");
        // Unterminated brace and a bare `$` are left alone too.
        assert_eq!(
            expand_vars("${HARMONIUM_TASK_BRANCH", &vars),
            "${HARMONIUM_TASK_BRANCH"
        );
        assert_eq!(expand_vars("cost: 5$", &vars), "cost: 5$");
        assert_eq!(expand_vars("$$HOME", &vars), "$HOME");
    }

    #[test]
    fn a_default_is_taken_where_bash_takes_it() {
        let mut vars = vars();
        vars.push(("EMPTY".into(), String::new()));
        assert_eq!(expand_vars("${NOPE_UNSET:-}", &vars), "");
        assert_eq!(expand_vars("${NOPE_UNSET:-x}/y", &vars), "x/y");
        assert_eq!(
            expand_vars("${NOPE_UNSET:-${HARMONIUM_TASK_GIT_ROOT}}/y", &vars),
            "/repos/harmonium/y"
        );
        assert_eq!(expand_vars("${HARMONIUM_TASK_GIT_ROOT:-x}", &vars), "/repos/harmonium");
        assert_eq!(expand_vars("${EMPTY:-x}", &vars), "x");
        assert_eq!(expand_vars("${EMPTY-x}", &vars), "");
        assert_eq!(expand_vars("${NOPE_UNSET-x}", &vars), "x");
        // A variable bash reads is written in before bash reads the command,
        // so its default can be several arguments too.
        assert_eq!(
            state::splice_var("isol ${F:--v /a:/a} -- c", "F", ""),
            "isol -v /a:/a -- c"
        );
        assert_eq!(state::splice_var("isol ${F:-} -- c", "F", "-v /b:/b"), "isol -v /b:/b -- c");
        assert_eq!(state::splice_var("${G:-x} ${F}", "F", "1"), "${G:-x} 1", "another name");
    }

    #[test]
    fn preset_env_is_parsed_and_expanded() {
        let vars = vars();
        assert_eq!(
            expand_env(&state::Env::parse("FOO=bar CLAUDE_CONFIG_DIR=$HARMONIUM_TASK_WORKDIR/.claude"),
                &vars
            ),
            vec![
                ("FOO".to_string(), "bar".to_string()),
                (
                    "CLAUDE_CONFIG_DIR".to_string(),
                    "/data/worktrees/fix-login/.claude".to_string()
                ),
            ]
        );
        // Quoted values keep their spaces, and later entries see earlier ones.
        assert_eq!(
            expand_env(&state::Env::parse("GREETING=\"hello there\" LOUD=$GREETING!"), &vars),
            vec![
                ("GREETING".to_string(), "hello there".to_string()),
                ("LOUD".to_string(), "hello there!".to_string()),
            ]
        );
        // Non-assignments are dropped rather than silently becoming something.
        assert_eq!(expand_env(&state::Env::parse("claude --continue"), &vars), Vec::new());
        assert_eq!(expand_env(&state::Env::parse(""), &vars), Vec::new());
    }

    /// The other half of preset inheritance: `PresetRecord::resolved` puts the
    /// parent's environment in front of the child's, and this is what that
    /// ordering buys — the child overrides a name its parent set, and can
    /// build a new value out of one.
    #[test]
    fn an_inherited_environment_lets_the_child_win() {
        let inherited = "HOST=localhost MODE=sandbox HOST=builder MODE=$MODE-remote";
        let env = expand_env(&state::Env::parse(inherited), &[]);
        let value = |name: &str| {
            env.iter()
                .rev()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(value("HOST"), Some("builder"));
        assert_eq!(value("MODE"), Some("sandbox-remote"));
    }

    /// The whole point, end to end: an agent given two named environments
    /// gets both — their ancestors included, each once — ahead of its own,
    /// which still wins. And the order is the one settings lists, not the
    /// order they were attached in.
    #[gpui::test]
    fn an_agents_environment_presets_are_applied_ahead_of_its_own(
        cx: &mut gpui::TestAppContext,
    ) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            let env_preset = |name: &str, env: &str, extends: &[&str]| state::EnvPresetRecord {
                name: name.into(),
                env: env.into(),
                extends: extends.iter().map(|name| name.to_string()).collect(),
                agents_only: false,
                setup: String::new(),
            };
            this.state.settings.env_presets = vec![
                env_preset("cluster", "ACCOUNT=csstaff MODE=batch", &[]),
                env_preset("gpu", "GPUS=4", &["cluster"]),
                env_preset("debug", "MODE=debug", &[]),
            ];
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            let mut record = agent("a1", None);
            record.env = "MODE=$MODE-mine".into();
            // Attached back to front, to show the order comes from settings.
            record.env_presets = vec!["debug".into(), "gpu".into()];
            project.agents.push(record);
            this.state.projects.push(project);
        });

        let env = workspace.read_with(cx, |this, cx| this.agent_task_env("a1", cx));
        let value = |name: &str| {
            env.iter()
                .rev()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };

        // The shared ancestor came along, once.
        assert_eq!(value("ACCOUNT"), Some("csstaff"));
        assert_eq!(value("GPUS"), Some("4"));
        // `gpu` is listed before `debug`, so `debug` overrides it whichever
        // order they were ticked in — and the agent's own, building on what
        // it overrides, beats both.
        assert_eq!(value("MODE"), Some("debug-mine"));
    }

    /// The same thing three levels deep, and resolved rather than written
    /// out by hand: a grandchild is evaluated after both its ancestors, so it
    /// builds on what the parent made of a grandparent's value and still
    /// wins over it — and it reaches the grandparent directly through a
    /// parent that never mentions the variable at all.
    #[test]
    fn an_inherited_environment_reaches_past_the_parent() {
        let preset = |name: &str, env: &str, parent: Option<&str>| PresetRecord {
            name: name.to_string(),
            command: format!("${} --{name}", state::PARENT_COMMAND_VAR),
            resume_command: None,
            env: env.into(),
            parent: parent.map(str::to_string),
            template: false,
            env_presets: Vec::new(),
        };
        let mut root = preset("root", "ROOT=grandparent MODE=sandbox", None);
        root.command = "wrapper".to_string();
        let presets = vec![
            root,
            preset("middle", "MODE=$MODE-mid", Some("root")),
            preset("leaf", "MODE=$MODE-leaf SEEN=$ROOT", Some("middle")),
        ];

        let resolved = presets[2].resolved(&presets);
        let env = expand_env(&resolved.env, &[]);
        let value = |name: &str| {
            env.iter()
                .rev()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        // Each link applied in turn, oldest first — not the parent's alone,
        // and not the grandparent's overwritten by it.
        assert_eq!(value("MODE"), Some("sandbox-mid-leaf"));
        // Straight past the parent, which says nothing about ROOT.
        assert_eq!(value("SEEN"), Some("grandparent"));
        assert_eq!(resolved.command, "wrapper --middle --leaf");
    }

    /// The spawn dialog's fields are what the new agent gets, not the
    /// preset's — they were filled from the preset and then possibly
    /// changed for this one task.
    #[test]
    fn the_spawn_dialogs_fields_override_the_preset() {
        let base = || PresetRecord {
            name: "p".into(),
            command: "claude".into(),
            resume_command: None,
            env: "A=1".into(),
            parent: None,
            template: false,
            env_presets: Vec::new(),
        };

        let mut preset = base();
        apply_overrides(&mut preset, "claude-isol --".into(), "B=2".into());
        assert_eq!(preset.command, "claude-isol --");
        assert_eq!(preset.env, "B=2");

        // An emptied command falls back: clearing the field is not a way to
        // ask for an agent that runs nothing.
        let mut preset = base();
        apply_overrides(&mut preset, String::new(), "B=2".into());
        assert_eq!(preset.command, "claude");

        // An emptied environment is meaningful — it means this task wants
        // none of what the preset sets.
        let mut preset = base();
        apply_overrides(&mut preset, "claude".into(), state::Env::default());
        assert_eq!(preset.env, "");
    }

    /// `$(…)` in an environment value is run by bash and replaced with what
    /// it printed — the point being to get a shell and everything a shell
    /// does inside the parentheses.
    #[test]
    fn a_command_in_an_environment_value_is_run() {
        let vars = vec![("HARMONIUM_TASK_WORKDIR".to_string(), "/".to_string())];
        let value = |text: &str| {
            expand_env(&state::Env::parse(text), &vars)
                .into_iter()
                .find(|(name, _)| name == "V")
                .map(|(_, value)| value)
                .unwrap_or_default()
        };

        assert_eq!(value("V=$(echo hello)"), "hello");
        // Trailing newlines go, as a shell drops them.
        assert_eq!(value("V=$(printf 'a\n\n')"), "a");
        // Around other text, and more than once.
        assert_eq!(value("V=pre-$(echo mid)-post"), "pre-mid-post");
        assert_eq!(value("V=$(echo a)$(echo b)"), "ab");
        // Nested, which is why the closing paren is matched rather than
        // found with `find`.
        assert_eq!(value("V=$(echo $(echo inner))"), "inner");
        // A paren inside quotes is text, not the end of the substitution.
        assert_eq!(value("V=$(echo 'a)b')"), "a)b");
        // What a command prints is data. A `$` in it is a character the
        // command produced, not something to expand — a secret holding one
        // is the case that matters, and a shell does not re-expand either.
        assert_eq!(value("V=$(printf 'pw-a$HOME-b')"), "pw-a$HOME-b");
        assert_eq!(value("V=$(printf '%s' '$(echo nested)')"), "$(echo nested)");
        // The text *around* a substitution is still expanded as always.
        assert_eq!(value("W=w V=$W-$(echo s)-$W"), "w-s-w");
        // The shell gets the variables resolved so far, so it can use them.
        assert_eq!(
            value("W=from-w V=$(echo \"[$W]\")"),
            "[from-w]",
            "a substitution has to see the entries above it"
        );
        // And the task variables.
        assert_eq!(value("V=$(echo $HARMONIUM_TASK_WORKDIR)"), "/");
    }

    /// Escaped and broken substitutions are left as written rather than
    /// turning into an empty string, which would look like a value somebody
    /// meant. The same rule `$VAR` follows.
    #[test]
    fn a_substitution_that_cannot_run_is_left_as_written() {
        let vars: Vec<(String, String)> = Vec::new();
        let value = |text: &str| {
            expand_env(&state::Env::parse(text), &vars)
                .into_iter()
                .find(|(name, _)| name == "V")
                .map(|(_, value)| value)
                .unwrap_or_default()
        };

        // `$$(` is the same escape `$$VAR` uses: the substitution is
        // skipped, and the `$$` then collapses to one `$` like any other
        // escaped dollar — so what comes out is the text, not the output.
        assert_eq!(value("V=$$(echo no)"), "$(echo no)");
        // A command that fails keeps its text.
        assert_eq!(value("V=$(exit 3)"), "$(exit 3)");
        assert_eq!(
            value("V=$(this-command-does-not-exist-anywhere)"),
            "$(this-command-does-not-exist-anywhere)"
        );
        // So does one with no closing paren.
        assert_eq!(value("V=$(echo unterminated"), "$(echo unterminated");
        // A plain value is untouched, and so is a `$VAR` with no parens.
        assert_eq!(value("V=plain"), "plain");
    }

    /// The other half of the same ordering: a preset's Env entry overrides a
    /// task variable of the same name, and that has to hold for what reads it
    /// as well as for what the process is given. Overriding a value for the
    /// agent but not for the command line that mounts it is the worst of both.
    #[test]
    fn an_override_is_what_later_references_see() {
        let mut vars = task_env(
            Some(&"agent-1".to_string()),
            "harmonium",
            Path::new("/repos/harmonium"),
            Path::new("/data/worktrees/fix-login"),
            None,
        );
        let preset = expand_env(&state::Env::parse("HARMONIUM_TASK_WORKDIR=/elsewhere"), &vars);
        vars.extend(preset);
        assert_eq!(
            expand_vars("-v $HARMONIUM_TASK_WORKDIR:/w", &vars),
            "-v /elsewhere:/w"
        );
    }

    /// An inheritance chain resolves to one command line run as one process,
    /// so there is one environment and the whole command sees it — including
    /// the part the grandparent contributed, which expands `$A` to whatever
    /// the leaf last set it to rather than to its own value. That is the
    /// point of the feature: the ancestor's command evaluated in the
    /// descendant's environment.
    ///
    /// `$HARMONIUM_PARENT_PRESET_CMD` is the one name that does not work this
    /// way, and it is not really an environment variable: it is spliced out
    /// at resolve time, means the link directly above rather than the last
    /// value of a name, and never reaches the process at all.
    #[test]
    fn an_ancestors_command_runs_in_the_descendants_environment() {
        let preset = |name: &str, command: &str, env: &str, parent: Option<&str>| PresetRecord {
            name: name.to_string(),
            command: command.to_string(),
            resume_command: None,
            env: env.into(),
            parent: parent.map(str::to_string),
            template: false,
            env_presets: Vec::new(),
        };
        let extends = format!("${}", state::PARENT_COMMAND_VAR);
        let presets = vec![
            preset("root", "wrapper --mode=$A", "A=grandparent", None),
            preset("middle", &format!("{extends} --middle"), "A=parent", Some("root")),
            preset("leaf", &format!("{extends} --leaf"), "A=leaf", Some("middle")),
        ];

        let resolved = presets[2].resolved(&presets);
        // Still unexpanded here: the command keeps its `$A` until it is spawned.
        assert_eq!(resolved.command, "wrapper --mode=$A --middle --leaf");

        let vars = expand_env(&resolved.env, &[]);
        let (program, args) = bash_command(&resolved.command, &[], &vars);
        let argv: Vec<String> = std::iter::once(program).chain(args).collect();
        assert_eq!(
            received(&argv, &vars, &[]).unwrap(),
            ["wrapper", "--mode=leaf", "--middle", "--leaf"]
        );
    }

    #[test]
    fn assignments_are_env_names_only() {
        assert_eq!(
            state::split_assignment("FOO=bar"),
            Some(("FOO".to_string(), "bar".to_string()))
        );
        assert_eq!(state::split_assignment("/usr/bin/a=b"), None);
        assert_eq!(state::split_assignment("2FOO=bar"), None);
        assert_eq!(state::split_assignment("claude"), None);
    }

    /// A window shaped like the real one: our workspace inside the `Root`
    /// that owns the dialog layer. The tests below only open and close
    /// dialogs, so nothing is saved — but a workspace owns a session file
    /// either way, and this gives each test one of its own under the
    /// temporary directory `data_dir()` resolves to in a test process. Two
    /// tests sharing one would be two harmoniums, and the second would find
    /// the first holding the lock.
    fn test_window(
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<Workspace>, &mut gpui::VisualTestContext) {
        cx.update(|cx| gpui_component::init(cx));
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let session = state::data_dir()
            .join(format!(
                "window-{}",
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ))
            .join("state.json");
        let (state_file, state) =
            StateFile::load_from(session).expect("a state file of this test's own");
        let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = holder.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let workspace = cx.new(|cx| Workspace::new(state, state_file, window, cx));
            *keep.borrow_mut() = Some(workspace.clone());
            // Built the same way the real window is, `WindowRoot` and all, so
            // what a test sees drawn is what the app draws.
            let root = cx.new(|_| WindowRoot::new(workspace));
            gpui_component::Root::new(root, window, cx)
        });
        let workspace = holder.borrow().clone().expect("workspace built");
        (workspace, cx)
    }

    /// A tab rename has to land on the tab it was opened on. Tabs can be
    /// dragged into a new order, so a rename that remembered a position
    /// would rename whichever tab had been dragged into that slot.
    #[gpui::test]
    fn a_tab_rename_follows_the_tab_not_its_position(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);

        let agent = |terminals: Vec<TerminalTabRecord>| AgentRecord {
            id: "a1".to_string(),
            name: "an agent".to_string(),
            description: String::new(),
            workdir: PathBuf::from("/repo"),
            branch: None,
            preset: None,
            command: None,
            resume_command: None,
            env: state::Env::default(),
            terminals,
            env_presets: Vec::new(),
            group: None,
        };
        workspace.update(cx, |this, _| {
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.agents.push(agent(vec![
                TerminalTabRecord {
                    id: "t1".to_string(),
                    name: "shell".to_string(),
                    cwd: None,
                },
                TerminalTabRecord {
                    id: "t2".to_string(),
                    name: "logs".to_string(),
                    cwd: None,
                },
            ]));
            this.state.projects.push(project);
        });

        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.start_tab_edit("a1".to_string(), "t2".to_string(), window, cx);
            })
        });
        let target = workspace
            .read_with(cx, |this, _| this.inline_edit.as_ref().map(|e| e.target.clone()))
            .expect("the rename is open");
        assert_eq!(
            target,
            EditTarget::Tab {
                agent: "a1".to_string(),
                tab: "t2".to_string(),
            }
        );

        let names = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |this, _| {
                this.state.agent("a1").unwrap().terminals
                    .iter()
                    .map(|tab| (tab.id.clone(), tab.name.clone()))
                    .collect::<Vec<_>>()
            })
        };

        workspace.update(cx, |this, cx| {
            // A drag reorders the tabs while the rename sits open on one.
            this.state
                .agent_mut("a1")
                .unwrap()
                .terminals
                .swap(0, 1);
            this.commit_inline_edit(&target, "build watch", cx);
        });
        assert_eq!(
            names(cx),
            vec![
                ("t2".to_string(), "build watch".to_string()),
                ("t1".to_string(), "shell".to_string()),
            ],
            "the rename followed the tab, not the slot it used to be in"
        );
        assert!(
            workspace.read_with(cx, |this, _| this.inline_edit.is_none()),
            "committing leaves the rename open"
        );

        // Nothing is ever named nothing: an unnamed tab is an unclickable
        // sliver, so a cleared name keeps the one it had.
        workspace.update(cx, |this, cx| this.commit_inline_edit(&target, "", cx));
        assert_eq!(names(cx)[0].1, "build watch");
    }

    /// The pencil opens a modal, not the inline rename: an agent's command is
    /// a line of shell and the row is a sidebar's width. Asserted through the
    /// state rather than the pixels — that the dialog is drawn at all is the
    /// neighbouring test's job.
    #[gpui::test]
    fn editing_an_agent_saves_its_name_and_command(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.agents.push(AgentRecord {
                id: "a1".to_string(),
                name: "before".to_string(),
                description: String::new(),
                workdir: PathBuf::from("/repo"),
                branch: None,
                preset: None,
                command: Some("claude".to_string()),
                resume_command: None,
                env: state::Env::default(),
                terminals: Vec::new(),
                env_presets: Vec::new(),
                group: None,
            });
            this.state.projects.push(project);
        });

        let dialog = cx
            .update(|window, cx| {
                workspace.update(cx, |this, cx| {
                    this.open_agent_dialog("a1".to_string(), window, cx)
                })
            })
            .expect("the agent exists, so the dialog opens");

        cx.update(|window, cx| {
            dialog.update(cx, |dialog, cx| {
                dialog.set_values(
                    "after",
                    &crate::dialogs::Runs::Own {
                        command: "claude --x".into(),
                        env: "MODE=sandbox".into(),
                    },
                    &[],
                    window,
                    cx,
                )
            })
        });
        cx.update(|_, cx| dialog.update(cx, |_, cx| cx.emit(crate::dialogs::AgentEvent::Save)));
        cx.run_until_parked();

        let agent = workspace.read_with(cx, |this, _| this.state.agent("a1").cloned().unwrap());
        assert_eq!(agent.name, "after");
        assert_eq!(agent.command.as_deref(), Some("claude --x"));
        // The environment is edited here too, and saved with the rest.
        assert_eq!(agent.env, "MODE=sandbox");
        // And the resume line follows the command it was just given.
        assert_eq!(agent.resume_command(), "claude --x --continue");
    }

    /// The rule the filter exists for: a project whose *name* matches brings
    /// all of its agents with it, and a project that does not match is still
    /// shown — narrowed to the agents that do — because an agent with no
    /// project over it cannot be told apart from one in another repository.
    #[test]
    fn a_matching_project_keeps_its_agents_and_a_matching_agent_keeps_its_project() {
        let project = |name: &str, agents: &[&str]| {
            let mut record = ProjectRecord::new(PathBuf::from(format!("/repos/{name}")));
            record.name = name.to_string();
            record.agents = agents.iter().map(|agent| super::tests::agent(agent, None)).collect();
            record
        };
        // The example from the request, spelled out.
        let named = project("some_pattern_bla", &["unrelated-one", "unrelated-two"]);
        let other = project("some_project", &["some_pattern_agent", "another-agent"]);

        assert_eq!(
            filter_project(&named, "pattern"),
            Filtered::Project,
            "the project matched, so all of it is shown"
        );
        assert_eq!(
            filter_project(&other, "pattern"),
            Filtered::Agents(vec![0]),
            "only the agent that matched, under the project that did not"
        );

        // A project nothing in it matches is not drawn at all.
        assert_eq!(filter_project(&other, "nothing-here"), Filtered::Nothing);

        // Case is ignored, and the needle is a substring rather than a
        // pattern language — a dot is a dot.
        assert_eq!(filter_project(&named, "SOME_PATTERN"), Filtered::Project);
        assert_eq!(filter_project(&named, "some.pattern"), Filtered::Nothing);

        // An empty filter is not a filter: everything stays.
        assert_eq!(filter_project(&other, ""), Filtered::Project);
    }

    /// The same rule, as the sidebar actually draws it: a folded project is
    /// opened by the filter so a match inside it is reachable, and the rows
    /// that survive are exactly the ones asked for.
    #[gpui::test]
    #[cfg_attr(not(debug_assertions), ignore = "debug selectors are only recorded in debug builds")]
    fn the_filter_draws_a_matching_project_whole_and_a_matching_agent_alone(
        cx: &mut gpui::TestAppContext,
    ) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, cx| {
            let mut named = ProjectRecord::new(PathBuf::from("/repos/some_pattern_bla"));
            named.name = "some_pattern_bla".into();
            named.agents = vec![agent("unrelated-one", None), agent("unrelated-two", None)];
            // Folded, so the filter has to open it to show anything.
            named.expanded = false;

            let mut other = ProjectRecord::new(PathBuf::from("/repos/some_project"));
            other.name = "some_project".into();
            other.agents = vec![agent("some_pattern_agent", None), agent("another-agent", None)];

            this.state.projects = vec![named, other];
            cx.notify();
        });
        cx.run_until_parked();

        fn drawn(cx: &mut gpui::VisualTestContext, what: &'static str) -> bool {
            cx.debug_bounds(what).is_some()
        }

        // Nothing typed: both projects, and the folded one shows no agents.
        assert!(drawn(cx, "project:some_pattern_bla"));
        assert!(!drawn(cx, "agent:unrelated-one"), "a folded project shows no agents");

        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.filter
                    .update(cx, |state, cx| {
                        state.set_value("pattern".to_string(), window, cx)
                    });
            })
        });
        cx.run_until_parked();

        // The project that matched: itself and both its agents, folded or not.
        assert!(drawn(cx, "project:some_pattern_bla"));
        assert!(
            drawn(cx, "agent:unrelated-one") && drawn(cx, "agent:unrelated-two"),
            "a matching project brings all of its agents, and is unfolded to show them"
        );
        // The project that did not: shown, but only the agent that matched.
        assert!(
            drawn(cx, "project:some_project"),
            "a matching agent keeps the project over it"
        );
        assert!(drawn(cx, "agent:some_pattern_agent"));
        assert!(
            !drawn(cx, "agent:another-agent"),
            "an agent that did not match is not drawn under a project that did not either"
        );

        // Cleared: back to what it was, fold included.
        cx.update(|window, cx| workspace.update(cx, |this, cx| this.clear_filter(window, cx)));
        cx.run_until_parked();
        assert!(
            !drawn(cx, "agent:unrelated-one"),
            "clearing the filter left the project unfolded"
        );
    }

    /// The flip the drag preview hangs on is "is the row I am over above the
    /// one I am dragging?", answered over the whole list. Filtering removes
    /// rows but never reorders them, so the answer for any two rows still on
    /// screen is the same with the gaps as without — which is why the preview
    /// does not need to know about the filter at all.
    #[test]
    fn hidden_rows_do_not_change_which_row_is_above_which() {
        // Five projects, no drag in progress.
        for (hovered, dragged) in [(0, 4), (4, 0), (1, 3), (3, 1)] {
            assert_eq!(
                Workspace::shown_before(5, None, hovered, dragged),
                hovered < dragged,
                "hovered {hovered} vs dragged {dragged}"
            );
        }
        // With a preview applied it is the dragged row's *previewed* place
        // that counts, not its index: dragged to the end, everything else is
        // above it; dragged to the front, nothing is.
        assert!(
            Workspace::shown_before(5, Some((0, 4)), 1, 0),
            "row 0 is previewed at the end, so row 1 is above it"
        );
        assert!(
            !Workspace::shown_before(5, Some((4, 0)), 1, 4),
            "row 4 is previewed at the front, so row 1 is below it"
        );
    }

    /// A warning sits there until something replaces it, and what it is
    /// reporting is often the last thing to happen for a while — so it can
    /// be put away. Nothing is lost: `set_status` writes every message to
    /// the log before showing it.
    /// The planner is no agent: from an extension's environment its preset
    /// ticks it gets nothing, and even ticked for the planner itself, not
    /// what the extension has bash read, which sets up an agent's session.
    /// What the user added comes along. A command used for both says where
    /// nothing is fine, as bash does.
    #[gpui::test]
    fn the_planner_takes_only_what_was_added_to_an_extensions_environment(
        cx: &mut gpui::TestAppContext,
    ) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            this.register_extension(Box::new(Provides));
            this.state.settings.presets.push(PresetRecord {
                name: "with-flags".into(),
                command: "isol ${EXT_MOUNT:-} -- claude ${EXT_FLAGS:-} $HARMONIUM_TASK_GIT_ROOT"
                    .into(),
                env_presets: vec!["provided".into()],
                ..PresetRecord::default()
            });
            this.state.settings.planner_preset = Some("with-flags".into());
        });
        let planner = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |this, cx| {
                let settings = this.planner_settings(Path::new("/repo"), cx);
                received(&settings.preset_argv, &settings.env, &["the prompt"]).unwrap()
            })
        };
        assert_eq!(
            planner(cx),
            ["isol", "--", "claude", "/repo", "-p", "--model", "haiku", "the prompt"]
        );
        workspace.update(cx, |this, _| {
            this.state.settings.planner_env_presets = vec!["provided".into()];
        });
        assert_eq!(
            planner(cx),
            ["isol", "-v", "/x:/x", "--", "claude", "/repo", "-p", "--model", "haiku", "the prompt"]
        );
    }

    /// One agent, `a1`, with no session yet.
    fn one_agent(cx: &mut gpui::TestAppContext) -> (Entity<Workspace>, &mut gpui::VisualTestContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.agents.push(agent("a1", None));
            this.state.projects.push(project);
        });
        (workspace, cx)
    }

    fn reported(workspace: &Entity<Workspace>, cx: &mut gpui::VisualTestContext) -> AgentInfo {
        workspace.read_with(cx, |this, cx| this.agent_infos(cx).remove(0))
    }

    fn set(
        workspace: &Entity<Workspace>,
        activity: Option<Activity>,
        cx: &mut gpui::VisualTestContext,
    ) {
        // As an extension does: through the host, from outside any update.
        let host = crate::extension::Host::new(workspace.downgrade());
        cx.update(|_, cx| host.set_activity(&"a1".into(), activity, cx));
    }

    fn start(workspace: &Entity<Workspace>, command: &str, cx: &mut gpui::VisualTestContext) {
        workspace.update(cx, |this, cx| {
            this.start_agent_terminal("a1", command.into(), Vec::new(), std::env::temp_dir(), cx)
        });
    }

    /// What "Show resolved" shows is what would run: the argv after every
    /// variable is filled in, the environment it is given, and the setup
    /// scripts that go first. The fields in the dialogs show what was
    /// typed, and the two differ by every variable in them — which is the
    /// whole reason to have this.
    #[gpui::test]
    fn the_resolved_launch_is_what_would_run(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = one_agent(cx);
        workspace.update(cx, |this, _| {
            this.state.settings.env_presets = vec![state::EnvPresetRecord {
                name: "sandbox".into(),
                env: state::Env::parse("MOUNT='-v $HARMONIUM_TASK_WORKDIR:/w'"),
                extends: Vec::new(),
                agents_only: false,
                setup: "mkdir -p $HARMONIUM_TASK_WORKDIR/private".into(),
            }];
            let agent = &mut this.state.projects[0].agents[0];
            agent.env_presets = vec!["sandbox".into()];
            agent.command = Some("claude --where $MOUNT".into());
        });

        let resolved = workspace
            .read_with(cx, |this, cx| this.resolved_launch("a1", cx))
            .expect("the agent exists");

        assert_eq!(resolved.problem, None);
        // A bash-read variable is left for bash: harmonium hands it the
        // command as a template and the value in the environment, so the
        // quoting is bash's own. That is why the panel shows both halves —
        // the argv here, the values below — rather than one line that would
        // be a second rendering of the quoting and could differ from it.
        assert_eq!(
            resolved.argv,
            vec![
                "bash",
                "-euf",
                "-c",
                "claude --where \"$MOUNT\" --continue \"$@\"",
                "bash"
            ],
            "the argv is what the next start spawns — a resume — template and all"
        );
        // The same function the launch calls, so the two cannot disagree.
        let (spawned, _) = workspace.read_with(cx, |this, cx| {
            this.agent_argv("a1", "claude --where $MOUNT --continue", &[], cx)
        });
        assert_eq!(resolved.argv, spawned, "shown is what runs");
        assert!(
            resolved.env.iter().any(|(k, v)| k == "MOUNT" && v == "-v /repo:/w"),
            "the environment is shown resolved too: {:?}",
            resolved.env
        );
        assert!(
            resolved.env.iter().any(|(k, _)| k == "HARMONIUM_TASK_WORKDIR"),
            "including the task variables the rest is written in terms of"
        );
        assert_eq!(
            resolved.setups,
            vec![(
                "sandbox".to_string(),
                "mkdir -p $HARMONIUM_TASK_WORKDIR/private".to_string()
            )],
            "setup is listed as written — this shows what runs, it does not run it"
        );
    }

    /// A setup script that fails stops the start and says which
    /// environment. The scripts exist to make what the variables point at
    /// real, so launching anyway only moves the failure somewhere less
    /// obvious — and no PTY is spawned, which is what lets this test run
    /// without the `RealPtys` guard.
    #[gpui::test]
    fn a_failing_setup_stops_the_start(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = one_agent(cx);
        workspace.update(cx, |this, _| {
            this.state.settings.env_presets = vec![state::EnvPresetRecord {
                name: "needs a mount".into(),
                env: state::Env::default(),
                extends: Vec::new(),
                agents_only: false,
                setup: "echo 'no such directory' >&2; exit 3".into(),
            }];
            let agent = &mut this.state.projects[0].agents[0];
            agent.env_presets = vec!["needs a mount".into()];
        });

        start(&workspace, "/bin/true", cx);

        workspace.read_with(cx, |this, _| {
            let (message, is_error) = this.status.clone().expect("the refusal is shown");
            assert!(is_error, "{message}");
            assert!(message.contains("needs a mount"), "names the environment: {message}");
            assert!(message.contains("exited 3"), "says how it failed: {message}");
            assert!(
                message.contains("no such directory"),
                "carries the script's own stderr, which is what says why: {message}"
            );
            assert!(this.terminals.is_empty(), "nothing was started");
        });
    }

    /// A stored activity means a running session: one set for an agent
    /// with none is dropped, and a session started again starts with none,
    /// rather than showing the last one's "done" until its first hook.
    #[gpui::test]
    fn a_stored_activity_means_a_running_session(cx: &mut gpui::TestAppContext) {
        let _ptys = crate::terminal::tests::RealPtys::allow(&cx.executor());
        let (workspace, cx) = one_agent(cx);
        set(&workspace, Some(Activity::Done), cx);
        assert_eq!(reported(&workspace, cx).activity, None, "not running");

        start(&workspace, "sleep 30", cx);
        set(&workspace, Some(Activity::Working), cx);
        assert_eq!(reported(&workspace, cx).activity, Some(Activity::Working));
        set(&workspace, Some(Activity::Done), cx);
        assert_eq!(reported(&workspace, cx).activity, Some(Activity::Done), "last one wins");
        set(&workspace, None, cx);
        assert_eq!(reported(&workspace, cx).activity, None, "unset");

        set(&workspace, Some(Activity::Done), cx);
        start(&workspace, "sleep 30", cx);
        assert_eq!(reported(&workspace, cx).activity, None, "started again");

        set(&workspace, Some(Activity::Done), cx);
        workspace.update(cx, |this, cx| this.teardown_agent(&"a1".into(), &[], cx));
        assert_eq!(reported(&workspace, cx).activity, None, "torn down");
    }

    /// A session that exits takes its activity with it.
    #[gpui::test]
    fn an_exited_session_has_no_activity(cx: &mut gpui::TestAppContext) {
        let _ptys = crate::terminal::tests::RealPtys::allow(&cx.executor());
        let (workspace, cx) = one_agent(cx);
        start(&workspace, "sleep 1", cx);
        set(&workspace, Some(Activity::Done), cx);
        assert_eq!(reported(&workspace, cx).activity, Some(Activity::Done));
        // A real process on a real clock.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while reported(&workspace, cx).running {
            assert!(std::time::Instant::now() < deadline, "the session never exited");
            std::thread::sleep(std::time::Duration::from_millis(20));
            cx.run_until_parked();
        }
        cx.run_until_parked();
        assert_eq!(reported(&workspace, cx).activity, None);
    }

    /// An extension whose environment, `provided`, sets a directory, a
    /// value per agent and a variable bash reads, and by default adds
    /// another bash reads.
    struct Provides;
    impl Extension for Provides {
        fn environments(&self, _: &App) -> Vec<ProvidedEnvironment> {
            vec![ProvidedEnvironment {
                name: "provided".into(),
                fixed: state::Env::from_vars([
                    state::EnvVar {
                        name: "EXT_DIR".into(),
                        value: "/x".into(),
                        bash: false,
                    },
                    state::EnvVar {
                        name: "EXT_FILE".into(),
                        value: "/x/$HARMONIUM_TASK_AGENT_ID.json".into(),
                        bash: false,
                    },
                    state::EnvVar {
                        name: "EXT_FLAGS".into(),
                        value: "--file=$EXT_FILE --on".into(),
                        bash: true,
                    },
                ]),
                default_additions: state::Env::from_vars([state::EnvVar {
                    name: "EXT_MOUNT".into(),
                    value: "-v $EXT_DIR:$EXT_DIR".into(),
                    bash: true,
                }]),
            }]
        }
    }

    /// Ticked on an agent, an extension's environment is applied like one
    /// of the user's: offered beside them, its values filled in for that
    /// agent, its split variable as several arguments — and the agent's own
    /// still wins.
    #[gpui::test]
    fn a_provided_environment_is_applied_like_the_users(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            this.register_extension(Box::new(Provides));
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            let mut record = agent("a1", None);
            record.env_presets = vec!["provided".into()];
            record.env = "EXT_FILE=$EXT_FILE.bak".into();
            project.agents.push(record);
            this.state.projects.push(project);
        });
        workspace.read_with(cx, |this, cx| {
            let offered: Vec<String> =
                this.offered_environments(cx).into_iter().map(|env| env.name).collect();
            assert!(offered.contains(&"provided".to_string()));
            let (vars, split) = this.agent_launch_env("a1", cx);
            let value = |name: &str| {
                vars.iter().rev().find(|(key, _)| key == name).map(|(_, v)| v.clone())
            };
            assert_eq!(value("EXT_FILE").as_deref(), Some("/x/a1.json.bak"));
            assert_eq!(split, ["EXT_FLAGS", "EXT_MOUNT"]);
            let (program, args) = bash_command("claude $EXT_FLAGS $EXT_MOUNT", &split, &vars);
            let argv: Vec<String> = std::iter::once(program).chain(args).collect();
            assert_eq!(
                received(&argv, &vars, &[]).unwrap(),
                ["claude", "--file=/x/a1.json.bak", "--on", "-v", "/x:/x"],
                "the agent's override reaches what refers to it"
            );
            // Bash reads it where the command names it, so it is passed on
            // as written.
            assert_eq!(
                value("EXT_MOUNT").as_deref(),
                Some("-v $EXT_DIR:$EXT_DIR"),
                "the default addition"
            );
        });
        // What the user adds replaces the default additions, and cannot
        // replace what the extension sets.
        workspace.update(cx, |this, _| {
            this.state
                .settings
                .env_additions
                .insert("provided".into(), "EXT_DIR=/elsewhere OTHER=1".into());
        });
        workspace.read_with(cx, |this, cx| {
            let (vars, split) = this.agent_launch_env("a1", cx);
            let value = |name: &str| {
                vars.iter().rev().find(|(key, _)| key == name).map(|(_, v)| v.clone())
            };
            assert_eq!(value("EXT_DIR").as_deref(), Some("/x"));
            assert_eq!(value("OTHER").as_deref(), Some("1"));
            assert_eq!(value("EXT_MOUNT"), None);
            assert_eq!(split, ["EXT_FLAGS"]);
        });
    }

    /// A dialog redraws on every frame it scrolls or a cursor blinks in it.
    /// None of those may rebuild the workspace drawn under it — the sidebar,
    /// the terminal — which is what made a dialog over a busy workspace
    /// crawl. It held only once the workspace was a cached view *and* the
    /// text fields in it stopped marking it changed on every paint.
    #[gpui::test]
    fn a_dialog_redrawing_does_not_redraw_the_workspace(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        let dialog = cx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.open_settings_dialog(window, cx))
        });
        cx.run_until_parked();
        let before = workspace.read_with(cx, |this, _| this.renders);
        for _ in 0..10 {
            dialog.update(cx, |_, cx| cx.notify());
            cx.run_until_parked();
        }
        assert_eq!(
            workspace.read_with(cx, |this, _| this.renders),
            before,
            "the workspace was rebuilt for frames only the dialog needed"
        );
    }

    #[gpui::test]
    #[cfg_attr(not(debug_assertions), ignore = "debug selectors are only recorded in debug builds")]
    fn a_status_message_can_be_dismissed(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, cx| {
            this.set_status("something went wrong".into(), true, cx)
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("dismiss-status").is_some(),
            "a status line is drawn with a way to put it away"
        );

        workspace.update(cx, |this, cx| this.dismiss_status(cx));
        cx.run_until_parked();
        workspace.read_with(cx, |this, _| assert!(this.status.is_none()));
        assert!(cx.debug_bounds("dismiss-status").is_none(), "the line is gone");

        // And it is still in the log, which is the point of dismissing
        // being cheap.
        assert!(
            crate::log::entries()
                .iter()
                .any(|entry| entry.message == "something went wrong"),
            "dismissing a message must not be the only record of it"
        );
    }

    /// The log panel shows its entries in a field rather than as labels, so
    /// they can be selected and copied. The level has to survive that: one
    /// field is one colour, so an error is marked in the text.
    #[gpui::test]
    fn the_log_panel_holds_its_text_in_a_selectable_field(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        // Written, not cleared: the log is one buffer for the whole process
        // and the tests run in parallel, so wiping it would take entries
        // another test is about to read.
        crate::log::info("log-field-probe: a plain note");
        crate::log::error("log-field-probe: a thing that failed");

        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.toggle_log_panel(window, cx))
        });
        cx.run_until_parked();

        let shown = workspace.read_with(cx, |this, cx| this.log_text.read(cx).value().to_string());
        assert!(shown.contains("log-field-probe: a plain note"), "{shown:?}");
        assert!(
            shown.contains("error: log-field-probe: a thing that failed"),
            "an error has to stay distinguishable without colour: {shown:?}"
        );
        // One field holding every entry, so a selection can run across them
        // rather than stopping at a line.
        let probes = shown
            .lines()
            .filter(|line| line.contains("log-field-probe"))
            .count();
        assert_eq!(probes, 2, "both entries are in the one field: {shown:?}");
    }

    /// Removing a project used to take every task under it — terminals and
    /// scrollback gone, worktrees left on disk with nothing pointing at
    /// them, and `remove_agent`'s refusal to drop a dirty worktree never
    /// consulted. It says no instead, and says how many are in the way.
    #[gpui::test]
    fn a_project_with_tasks_is_not_removed(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, cx| {
            let mut occupied = ProjectRecord::new(PathBuf::from("/repos/occupied"));
            occupied.name = "occupied".into();
            occupied.agents = vec![agent("one", None), agent("two", None)];
            let mut empty = ProjectRecord::new(PathBuf::from("/repos/empty"));
            empty.name = "empty".into();
            this.state.projects = vec![occupied, empty];
            cx.notify();
        });

        workspace.update(cx, |this, cx| this.remove_project(0, cx));
        workspace.read_with(cx, |this, _| {
            assert_eq!(this.state.projects.len(), 2, "the project was removed anyway");
            let status = this.status.as_ref().expect("a refusal is reported");
            assert!(status.1, "it is an error, not a note");
            assert!(
                status.0.contains("occupied") && status.0.contains("2 tasks"),
                "the message has to name the project and how many are in the way: {}",
                status.0
            );
            // The tasks are untouched — not torn down on the way to refusing.
            assert_eq!(this.state.projects[0].agents.len(), 2);
        });

        // One with nothing under it still goes.
        workspace.update(cx, |this, cx| this.remove_project(1, cx));
        workspace.read_with(cx, |this, _| {
            let names: Vec<&str> = this
                .state
                .projects
                .iter()
                .map(|project| project.name.as_str())
                .collect();
            assert_eq!(names, ["occupied"]);
        });
    }

    /// A run is dragged by its header, and the agents in it come along —
    /// they belong to a group by name and the list is drawn group by group,
    /// so nothing about the agents themselves has to move.
    #[gpui::test]
    #[cfg_attr(not(debug_assertions), ignore = "debug selectors are only recorded in debug builds")]
    fn dragging_a_group_moves_the_run_under_it(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, cx| {
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.groups = vec![AgentGroup::new("alpha"), AgentGroup::new("beta")];
            project.agents = vec![
                agent("in-alpha", Some("alpha")),
                agent("in-beta", Some("beta")),
            ];
            this.state.projects.push(project);
            cx.notify();
        });
        cx.run_until_parked();

        fn y(cx: &mut gpui::VisualTestContext, what: &'static str) -> f32 {
            f32::from(
                cx.debug_bounds(what)
                    .unwrap_or_else(|| panic!("{what} was not drawn"))
                    .origin
                    .y,
            )
        }
        assert!(y(cx, "group:alpha") < y(cx, "group:beta"), "wrong starting order");
        assert!(
            y(cx, "agent:in-alpha") < y(cx, "group:beta"),
            "alpha's agent should sit under alpha's header"
        );

        // What the drop does: beta's header onto alpha's.
        workspace.update(cx, |this, cx| this.move_group(0, 1, 0, cx));
        cx.run_until_parked();

        workspace.read_with(cx, |this, _| {
            let names: Vec<&str> = this.state.projects[0]
                .groups
                .iter()
                .map(|group| group.name.as_str())
                .collect();
            assert_eq!(names, ["beta", "alpha"]);
            // The agents were never touched — only the order of the runs.
            let groups: Vec<Option<&str>> = this.state.projects[0]
                .agents
                .iter()
                .map(|agent| agent.group.as_deref())
                .collect();
            assert_eq!(groups, [Some("alpha"), Some("beta")]);
        });
        assert!(y(cx, "group:beta") < y(cx, "group:alpha"));
        assert!(
            y(cx, "agent:in-beta") < y(cx, "group:alpha"),
            "beta's agent did not come with beta's header"
        );
    }

    /// The drag itself: pressed on one header, moved onto another, and the
    /// list reorders *before* the release. The preview is the whole point of
    /// a drag — without it the rows do not move until the drop, and there is
    /// nothing to aim at.
    #[gpui::test]
    #[cfg_attr(not(debug_assertions), ignore = "debug selectors are only recorded in debug builds")]
    fn dragging_a_header_previews_the_move_before_the_drop(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, cx| {
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.groups = vec![AgentGroup::new("alpha"), AgentGroup::new("beta")];
            this.state.projects.push(project);
            cx.notify();
        });
        cx.run_until_parked();

        let centre = |cx: &mut gpui::VisualTestContext, what: &'static str| {
            let bounds = cx
                .debug_bounds(what)
                .unwrap_or_else(|| panic!("{what} was not drawn"));
            bounds.center()
        };
        let (alpha, beta) = (centre(cx, "group:alpha"), centre(cx, "group:beta"));
        assert!(alpha.y < beta.y, "wrong starting order");

        let modifiers = gpui::Modifiers::default();
        cx.simulate_mouse_down(alpha, gpui::MouseButton::Left, modifiers);
        // Away from where it started, so gpui treats it as a drag rather
        // than a click, then onto the far side of the other header.
        cx.simulate_mouse_move(
            gpui::Point::new(alpha.x, alpha.y + gpui::px(4.)),
            gpui::MouseButton::Left,
            modifiers,
        );
        cx.simulate_mouse_move(
            gpui::Point::new(beta.x, beta.y + gpui::px(4.)),
            gpui::MouseButton::Left,
            modifiers,
        );
        cx.run_until_parked();

        workspace.read_with(cx, |this, _| {
            assert!(
                matches!(
                    this.drag_target,
                    Some(DragTarget::Group { project: 0, from: 0, to: 1 })
                ),
                "the hovered header did not claim the drag"
            );
            // Previewed, not committed.
            let names: Vec<&str> = this.state.projects[0]
                .groups
                .iter()
                .map(|group| group.name.as_str())
                .collect();
            assert_eq!(names, ["alpha", "beta"], "the preview wrote to state");
        });
        assert!(
            centre(cx, "group:beta").y < centre(cx, "group:alpha").y,
            "the headers did not swap while the drag was still held"
        );

        cx.simulate_mouse_up(
            gpui::Point::new(beta.x, beta.y + gpui::px(4.)),
            gpui::MouseButton::Left,
            modifiers,
        );
        cx.run_until_parked();
        workspace.read_with(cx, |this, _| {
            let names: Vec<&str> = this.state.projects[0]
                .groups
                .iter()
                .map(|group| group.name.as_str())
                .collect();
            assert_eq!(names, ["beta", "alpha"], "the release did not commit it");
        });
    }

    /// A drag released outside the list never reaches a drop handler, so the
    /// next frame commits whatever the preview was showing rather than
    /// snapping back. That path is a `match` over every kind of drag, and a
    /// new kind missing from it would preview a move the release threw away.
    #[gpui::test]
    fn a_group_preview_released_outside_the_list_is_still_committed(
        cx: &mut gpui::TestAppContext,
    ) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, cx| {
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.groups = vec![AgentGroup::new("alpha"), AgentGroup::new("beta")];
            this.state.projects.push(project);
            this.set_drag_target(
                DragTarget::Group {
                    project: 0,
                    from: 0,
                    to: 1,
                },
                cx,
            );
        });
        cx.run_until_parked();

        workspace.read_with(cx, |this, _| {
            let names: Vec<&str> = this.state.projects[0]
                .groups
                .iter()
                .map(|group| group.name.as_str())
                .collect();
            assert_eq!(names, ["beta", "alpha"]);
            assert!(this.drag_target.is_none(), "the target outlived the drag");
        });
    }

    /// Reordering still works with rows hidden between the ones on screen.
    /// The drag handlers carry *state* indices and the preview is computed
    /// over the whole list, so the question is whether what lands on screen
    /// is what was asked for when some of that list is not drawn.
    #[gpui::test]
    #[cfg_attr(not(debug_assertions), ignore = "debug selectors are only recorded in debug builds")]
    fn reordering_across_a_hidden_row_moves_what_is_on_screen(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                let named = |name: &str| {
                    let mut record = ProjectRecord::new(PathBuf::from(format!("/repos/{name}")));
                    record.name = name.to_string();
                    record
                };
                // The middle one does not match, so it sits between the two
                // on screen without being one of them.
                this.state.projects = vec![named("keep-one"), named("hidden"), named("keep-two")];
                this.filter.update(cx, |state, cx| {
                    state.set_value("keep".to_string(), window, cx)
                });
                cx.notify();
            })
        });
        cx.run_until_parked();

        let row_y = |cx: &mut gpui::VisualTestContext, what: &'static str| {
            f32::from(
                cx.debug_bounds(what)
                    .unwrap_or_else(|| panic!("{what} was not drawn"))
                    .origin
                    .y,
            )
        };
        assert!(
            row_y(cx, "project:keep-one") < row_y(cx, "project:keep-two"),
            "the two visible rows did not start in this order"
        );
        assert!(
            cx.debug_bounds("project:hidden").is_none(),
            "the row between them is supposed to be filtered out"
        );

        // Drag the second visible row onto the first — indices 2 → 0, as the
        // row's own handler would report them.
        workspace.update(cx, |this, cx| this.move_project(2, 0, cx));
        cx.run_until_parked();

        assert!(
            row_y(cx, "project:keep-two") < row_y(cx, "project:keep-one"),
            "the drop did not move the row it was dropped on past the other"
        );
        // And the hidden row is still there, between them or not.
        workspace.read_with(cx, |this, _| {
            let names: Vec<&str> = this
                .state
                .projects
                .iter()
                .map(|project| project.name.as_str())
                .collect();
            assert_eq!(names, ["keep-two", "keep-one", "hidden"]);
        });
    }

    /// The restart confirmation's tick-box has to reach the command line the
    /// session comes back on: ticked, the agent starts over instead of
    /// opening the conversation it had. Driven through the real dialog,
    /// because the wiring between the box and the command is the whole
    /// feature — each end works on its own and proves nothing.
    #[gpui::test]
    fn restarting_with_the_box_ticked_drops_the_resume_flag(cx: &mut gpui::TestAppContext) {
        // Through `sh -c`, so the appended flag lands where a shell ignores
        // it ($0) instead of on a program that rejects it and exits — a dead
        // session is not confirmed, it is just restarted.
        const COMMAND: &str = "/bin/sh -c 'sleep 30'";
        for (ticked, expected) in [
            (false, format!("{COMMAND} --continue")),
            (true, COMMAND.to_string()),
        ] {
            // Named for this iteration alone. The log is one buffer for the
            // whole process and the tests run in parallel, so the line to
            // look for has to be one only this agent could have written.
            let name = format!("restart-probe-{ticked}");
            // Per iteration, so no `sleep` is left for the next one.
            let _ptys = crate::terminal::tests::RealPtys::allow(&cx.executor());
            let (workspace, cx) = test_window(cx);
            workspace.update(cx, |this, _| {
                let mut project = ProjectRecord::new(PathBuf::from("/repo"));
                let mut record = agent(&name, None);
                // A command that really runs and stays up, so the session
                // counts as live and the confirmation is raised at all.
                record.command = Some(COMMAND.to_string());
                record.workdir = std::env::temp_dir();
                project.agents.push(record);
                this.state.projects.push(project);
            });
            // A live session to interrupt.
            workspace.update(cx, |this, cx| this.resume_agent(name.clone(), false, cx));
            cx.run_until_parked();

            let dialog = cx
                .update(|window, cx| {
                    workspace.update(cx, |this, cx| this.restart_agent(name.clone(), window, cx))
                })
                .expect("a running session is confirmed before it is interrupted");
            dialog.update(cx, |dialog, _| dialog.set_checked_for_test(ticked));
            dialog.update(cx, |_, cx| cx.emit(crate::dialogs::ConfirmEvent::Confirm));
            cx.run_until_parked();

            // The command line it came back on, as the log records it. The
            // *last* line this agent wrote, not an offset into the buffer:
            // the log is one capped ring for the whole process, so an index
            // taken before the restart can be trimmed away by whatever else
            // is logging in parallel. This agent logged twice — the session
            // it started with, then the restart — and the restart is last.
            let line = crate::log::entries()
                .into_iter()
                .map(|entry| entry.message)
                .rfind(|message| message.starts_with(&format!("agent {name}:")))
                .expect("the restart logged the command it used");
            let used = line.split('`').nth(1).unwrap_or_default().to_string();
            assert_eq!(
                used, expected,
                "with the box {}ticked the session came back on `{used}`",
                if ticked { "" } else { "un" }
            );
        }
    }

    /// An agent following a preset starts on what the preset says at that
    /// start — the command extensions are told it starts with, and the
    /// environment its processes get — so an edit between two starts reaches
    /// the second. Its neighbour with a command of its own, spawned from the
    /// same preset before agents followed presets, is untouched. Read off
    /// the workspace rather than by starting sessions: that every start goes
    /// through the same resolution is what the removed-preset test pins.
    #[gpui::test]
    fn a_preset_edit_reaches_the_agent_following_it_on_its_next_start(
        cx: &mut gpui::TestAppContext,
    ) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            this.state.settings.presets = vec![PresetRecord {
                name: "probe".into(),
                command: "claude --before".into(),
                env: "MODE=before".into(),
                ..PresetRecord::default()
            }];
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            let mut record = agent("following", None);
            record.preset = Some("probe".into());
            project.agents.push(record);
            let mut record = agent("own", None);
            record.command = Some("claude --before".into());
            record.env = "MODE=before".into();
            project.agents.push(record);
            this.state.projects.push(project);
        });
        let started = |id: &str, cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |this, cx| {
                let command = this
                    .agent_infos(cx)
                    .into_iter()
                    .find(|agent| agent.id == id)
                    .unwrap()
                    .command;
                let mode = this
                    .agent_task_env(id, cx)
                    .into_iter()
                    .rfind(|(name, _)| name == "MODE")
                    .map(|(_, value)| value)
                    .unwrap_or_default();
                (command, mode)
            })
        };
        let before = ("claude --before".to_string(), "before".to_string());
        assert_eq!(started("following", cx), before);
        assert_eq!(started("own", cx), before);

        workspace.update(cx, |this, _| {
            this.state.settings.presets[0].command = "claude --after".into();
            this.state.settings.presets[0].env = "MODE=after".into();
        });
        assert_eq!(
            started("following", cx),
            ("claude --after".to_string(), "after".to_string())
        );
        assert_eq!(started("own", cx), before, "an agent's own command is its own");
    }

    /// An agent whose preset has been removed is not started on anything
    /// else — not the built-in, not a preset that happens to be first — and
    /// says why, on restore and on resume alike.
    #[gpui::test]
    fn an_agent_whose_preset_is_gone_is_not_started(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            this.state.settings.presets = vec![PresetRecord {
                name: "still here".into(),
                command: "/bin/sh -c 'sleep 30'".into(),
                ..PresetRecord::default()
            }];
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            let mut record = agent("orphan", None);
            record.preset = Some("removed".into());
            record.workdir = std::env::temp_dir();
            project.agents.push(record);
            this.state.projects.push(project);
        });
        type Start = fn(&mut Workspace, &mut Context<Workspace>);
        let starts: [(&str, Start); 2] = [
            ("restore", |this, cx| this.restore_agent(&"orphan".to_string(), cx)),
            ("resume", |this, cx| this.resume_agent("orphan".to_string(), false, cx)),
        ];
        for (how, start) in starts {
            workspace.update(cx, |this, cx| {
                this.status = None;
                start(this, cx);
            });
            cx.run_until_parked();
            workspace.read_with(cx, |this, _| {
                assert!(!this.terminals.contains_key("orphan"), "{how} started it anyway");
                let (message, error) = this.status.clone().expect("nothing said why");
                assert!(error, "{how}: {message}");
                assert!(message.contains("`removed`"), "{how}: {message}");
            });
        }
    }

    /// A spawn that follows its preset records the preset's name and nothing
    /// of the preset's own, so there is no copy to drift from it; one that
    /// was customized records the command and environment it was given, as
    /// every spawn did before.
    #[test]
    fn a_spawn_records_the_preset_it_follows_or_its_own_command() {
        let plan = planner::Workspace {
            workdir: PathBuf::from("/w"),
            branch: None,
            agent_name: "a".into(),
        };
        let spawn = |runs| new_agent_record("a".into(), "the task", &plan, runs, Vec::new());
        let followed = spawn(AgentRuns::Preset("probe".into()));
        assert_eq!(followed.preset.as_deref(), Some("probe"));
        assert_eq!(followed.command, None);
        assert_eq!(followed.env, "");
        let customized = spawn(AgentRuns::Own { command: "claude --x".into(), env: "MODE=own".into() });
        assert_eq!(customized.preset, None);
        assert_eq!(customized.command.as_deref(), Some("claude --x"));
        assert_eq!(customized.env, "MODE=own");
    }

    /// Saved from the agent dialog, following a preset drops the agent's
    /// own command and environment rather than keeping a stale copy beside
    /// the name; customized again, it gets them back from the dialog.
    #[gpui::test]
    fn the_agent_dialog_saves_following_a_preset_and_customizing(
        cx: &mut gpui::TestAppContext,
    ) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            this.state.settings.presets = vec![PresetRecord {
                name: "probe".into(),
                command: "claude --probe".into(),
                env: "MODE=preset".into(),
                ..PresetRecord::default()
            }];
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            let mut record = agent("a1", None);
            record.command = Some("claude --own".into());
            record.env = "MODE=own".into();
            project.agents.push(record);
            this.state.projects.push(project);
        });
        let save = |runs: crate::dialogs::Runs, cx: &mut gpui::VisualTestContext| {
            let dialog = cx
                .update(|window, cx| {
                    workspace.update(cx, |this, cx| this.open_agent_dialog("a1".into(), window, cx))
                })
                .expect("the dialog opens");
            cx.update(|window, cx| {
                dialog.update(cx, |dialog, cx| dialog.set_values("a1", &runs, &[], window, cx))
            });
            cx.update(|_, cx| {
                dialog.update(cx, |_, cx| cx.emit(crate::dialogs::AgentEvent::Save))
            });
            cx.run_until_parked();
            workspace.read_with(cx, |this, _| this.state.agent("a1").cloned().unwrap())
        };
        let linked = save(crate::dialogs::Runs::Preset("probe".into()), cx);
        assert_eq!(linked.preset.as_deref(), Some("probe"));
        assert_eq!(linked.command, None);
        assert_eq!(linked.env, "");
        let own = save(
            crate::dialogs::Runs::Own { command: "claude --probe".into(), env: "MODE=x".into() },
            cx,
        );
        assert_eq!(own.preset, None);
        assert_eq!(own.command.as_deref(), Some("claude --probe"));
        assert_eq!(own.env, "MODE=x");
    }

    /// Renaming a preset in settings takes the agents following it along;
    /// removing one leaves them naming it, to be refused and fixed, rather
    /// than quietly following something else.
    #[gpui::test]
    fn saving_settings_follows_a_renamed_preset_and_keeps_a_removed_one(
        cx: &mut gpui::TestAppContext,
    ) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            let preset = |name: &str| PresetRecord {
                name: name.into(),
                command: "claude".into(),
                ..PresetRecord::default()
            };
            this.state.settings.presets = vec![preset("old"), preset("doomed")];
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            for (id, preset) in [("renamed", "old"), ("orphaned", "doomed")] {
                let mut record = agent(id, None);
                record.preset = Some(preset.into());
                project.agents.push(record);
            }
            this.state.projects.push(project);
        });
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                let values = SettingsValues {
                    planner_command: String::new(),
                    planner_model: String::new(),
                    terminal_font: this.state.settings.terminal_font.clone(),
                    ui_font: this.state.settings.ui_font.clone(),
                    presets: vec![PresetRecord {
                        name: "new".into(),
                        command: "claude".into(),
                        ..PresetRecord::default()
                    }],
                    env_presets: Vec::new(),
                    planner_preset: None,
                    planner_env_presets: Vec::new(),
                    preset_renames: vec![("old".into(), "new".into())],
                    env_additions: Vec::new(),
                };
                this.save_settings(values, window, cx);
            })
        });
        workspace.read_with(cx, |this, _| {
            let preset = |id: &str| this.state.agent(id).unwrap().preset.clone();
            assert_eq!(preset("renamed").as_deref(), Some("new"));
            assert_eq!(preset("orphaned").as_deref(), Some("doomed"));
        });
    }

    /// Opening a dialog has to reach the dialog layer — the layer is the
    /// only owner of "open", and a dialog it never shows does not exist.
    #[gpui::test]
    #[cfg_attr(not(debug_assertions), ignore = "debug selectors are only recorded in debug builds")]
    fn opening_a_dialog_puts_it_in_the_dialog_layer(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);

        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.open_settings_dialog(window, cx);
            })
        });
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        // Holding the state is not the point: a dialog whose layer nobody
        // renders takes the keyboard and stays invisible — indistinguishable
        // from a button that does nothing. Assert the layer reached the
        // screen, not just the state; gpui-component tags it.
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("dialog-layer").is_some(),
            "the dialog layer was never drawn"
        );

        cx.update(|window, cx| workspace.update(cx, |this, cx| this.close_dialog(window, cx)));
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
    }

    /// Opening the dialog layer focuses the dialog itself, so a field
    /// focused before presenting silently loses the keyboard. The field the
    /// user is meant to type into has to end up focused.
    #[gpui::test]
    fn opening_a_dialog_focuses_its_first_field(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);

        let dialog = cx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.open_settings_dialog(window, cx))
        });

        let wanted = dialog.read_with(cx, |dialog, cx| dialog.first_focus(cx));
        assert!(
            cx.update(|window, _| wanted.is_focused(window)),
            "the dialog took the keyboard off its own field"
        );
    }

    /// A dialog with more in it than the window can show has to stay inside
    /// the window: nothing above it constrains its height — gpui-component's
    /// panel has no maximum of its own and an `AnyView` adds no layout node —
    /// so before the frames were capped the settings panel simply grew with
    /// its content until the buttons were off the bottom of the screen, with
    /// no way to scroll to them.
    #[gpui::test]
    #[cfg_attr(not(debug_assertions), ignore = "debug selectors are only recorded in debug builds")]
    fn a_dialog_taller_than_the_window_keeps_its_buttons_on_screen(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);

        // Far more presets than fit: each is a three-field card.
        workspace.update(cx, |this, cx| {
            this.state.settings.presets = (0..24)
                .map(|i| PresetRecord {
                    name: format!("preset-{i}"),
                    command: "claude".into(),
                    resume_command: None,
                    env: state::Env::default(),
                    parent: None,
                    template: false,
                    env_presets: Vec::new(),
                })
                .collect();
            cx.notify();
        });
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.open_settings_dialog(window, cx);
            })
        });
        cx.run_until_parked();

        let window_height = cx.update(|window, _| window.viewport_size().height);
        let buttons = cx
            .debug_bounds("dialog-buttons")
            .expect("the dialog's buttons were never drawn");
        assert!(
            buttons.bottom() <= window_height,
            "the dialog's buttons sit {} past the bottom of a {} window",
            buttons.bottom() - window_height,
            window_height
        );
    }

    /// The other half of the same bargain, across the window's width: a
    /// dialog takes nine tenths of it, and when that is still too narrow for
    /// a label column beside a field the rows keep their width and the body
    /// scrolls to them. Squeezing instead is what the floor exists to stop —
    /// it collapsed every field towards nothing and put the buttons at the
    /// right-hand edge of the rows out of reach.
    #[gpui::test]
    #[cfg_attr(not(debug_assertions), ignore = "debug selectors are only recorded in debug builds")]
    fn a_dialog_covers_most_of_the_window_but_never_squeezes_its_rows(
        cx: &mut gpui::TestAppContext,
    ) {
        let (workspace, cx) = test_window(cx);
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.open_settings_dialog(window, cx))
        });
        cx.run_until_parked();

        let wide = cx.update(|window, _| window.viewport_size().width);
        let frame = cx
            .debug_bounds("dialog-frame")
            .expect("the dialog's frame was never drawn");
        // Comfortably past the old four fifths, and still inside the window.
        assert!(
            frame.size.width > wide * 0.8 && frame.right() <= wide,
            "a dialog in a {wide} window drew {} wide",
            frame.size.width
        );

        // Now a window too narrow for a label column beside a field. The rows
        // keep their width and the frame scrolls to reach them, rather than
        // every field collapsing to nothing.
        cx.simulate_resize(gpui::size(px(420.), px(700.)));
        cx.run_until_parked();

        let narrow = cx.update(|window, _| window.viewport_size().width);
        let frame = cx
            .debug_bounds("dialog-frame")
            .expect("the dialog's frame was never drawn");
        let body = cx
            .debug_bounds("dialog-body")
            .expect("the dialog's body was never drawn");
        assert!(
            frame.size.width <= narrow,
            "the dialog grew past a {narrow} window to {}",
            frame.size.width
        );
        assert!(
            body.size.width > frame.size.width,
            "the rows shrank to the frame ({} wide) instead of overflowing it",
            frame.size.width
        );
        assert!(
            body.size.width > narrow,
            "the rows gave up their width ({}) in a {narrow} window",
            body.size.width
        );

        // And the part hanging off the edge is reachable: keeping the width
        // without a way to scroll to it would just hide the right-hand half.
        let before = body.origin.x;
        cx.simulate_event(gpui::ScrollEvent {
            position: frame.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(-80.), px(0.))),
            ..Default::default()
        });
        cx.run_until_parked();
        let after = cx
            .debug_bounds("dialog-body")
            .expect("the dialog's body was never drawn")
            .origin
            .x;
        assert!(
            after < before,
            "the frame did not scroll sideways: the rows stayed at {before}"
        );
    }

    /// A preset's command is a one-line slot no longer: a long one wraps into
    /// a box that grows with it, rather than scrolling sideways where half of
    /// it is never visible at once. Measured as the dialog getting taller,
    /// which is the only thing a wrap can be seen as from out here.
    #[gpui::test]
    #[cfg_attr(not(debug_assertions), ignore = "debug selectors are only recorded in debug builds")]
    fn a_long_preset_command_wraps_into_a_taller_row(cx: &mut gpui::TestAppContext) {
        fn row_height(cx: &mut gpui::TestAppContext, command: &str) -> f32 {
            let (workspace, cx) = test_window(cx);
            // Snapshotted when the dialog opens, so it has to be in place first.
            workspace.update(cx, |this, cx| {
                this.state.settings.presets = vec![PresetRecord {
                    name: "preset".into(),
                    command: command.into(),
                    resume_command: None,
                    env: state::Env::default(),
                    parent: None,
                    template: false,
                    env_presets: Vec::new(),
                }];
                cx.notify();
            });
            cx.update(|window, cx| {
                workspace.update(cx, |this, cx| {
                    this.open_settings_dialog(window, cx);
                })
            });
            cx.run_until_parked();
            // A second frame: a field only learns the width it wraps at once
            // it has been laid out, and the value is in place before any of
            // that, so the first frame draws it unwrapped. In the app the
            // next frame follows immediately; here it has to be asked for.
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            let row = cx
                .debug_bounds("preset-command")
                .expect("the preset's command row was never drawn");
            f32::from(row.size.height)
        }

        let short = row_height(cx, "claude");
        let long_command = "claude-isol -v /a/long/mounted/path:/a/long/mounted/path ".repeat(8);
        let long = row_height(cx, &long_command);

        assert!(
            long > short,
            "a command {} characters long left the row the same height as \
             `claude` ({long} vs {short}) — it is still scrolling sideways",
            long_command.len()
        );
        // Capped rather than unbounded: a row free to grow with its content
        // would push every other preset out of the list. Both of these are
        // far past the cap, so they have to come out the same height.
        let capped = row_height(cx, &long_command.repeat(10));
        let capped_further = row_height(cx, &long_command.repeat(20));
        assert!(
            capped > long,
            "the row stopped growing before the cap ({capped} vs {long})"
        );
        assert_eq!(
            capped_further, capped,
            "twice as long again grew the row further ({capped_further} vs \
             {capped}) — the cap is not holding"
        );
    }

    /// The command field grows with what is typed into it, so a long enough
    /// command is a dialog taller than the window — the growth is capped
    /// against the window for that reason, and the body scrolls whatever the
    /// cap misjudges. Either way the buttons stay reachable.
    #[gpui::test]
    #[cfg_attr(not(debug_assertions), ignore = "debug selectors are only recorded in debug builds")]
    fn a_long_agent_command_keeps_the_dialog_on_screen(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);

        let mut record = agent("long", None);
        // Far more lines than any window shows, and each one long enough to
        // wrap on its own.
        record.command = Some(
            (0..200)
                .map(|i| format!("claude-isol -v /repo-{i}:/repo-{i} --long-flag-name=value"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        workspace.update(cx, |this, cx| {
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.agents.push(record);
            this.state.projects.push(project);
            cx.notify();
        });
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.open_agent_dialog("long".to_string(), window, cx)
            })
        })
        .expect("the agent is in state, so the dialog opens");
        cx.run_until_parked();
        // A growing field sizes itself from its previous paint, and asks for
        // the frame that shows the new size only when the size changed; the
        // app draws that frame on its own, a test has to ask for it.
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let window_height = cx.update(|window, _| window.viewport_size().height);
        let buttons = cx
            .debug_bounds("dialog-buttons")
            .expect("the dialog's buttons were never drawn");
        assert!(
            buttons.bottom() <= window_height,
            "the agent dialog's buttons sit {} past the bottom of a {} window",
            buttons.bottom() - window_height,
            window_height
        );
        // The other half of it: the field is meant to grow into the room the
        // window has, not sit at a couple of lines and scroll everything.
        assert!(
            buttons.bottom() > window_height / 2.,
            "a 200-line command left the dialog {} tall in a {} window — the \
             field stopped growing far short of the room it had",
            buttons.bottom(),
            window_height
        );
    }

    /// Restarting an agent used to leave it with an empty screen: the saved
    /// session comes back with `--continue`, but what was printed around it
    /// does not, and the snapshot of the old terminal is retired the moment
    /// the new one draws.
    #[gpui::test]
    fn a_restarted_agent_replays_what_was_on_its_screen(cx: &mut gpui::TestAppContext) {
        let _ptys = crate::terminal::tests::RealPtys::allow(&cx.executor());
        let id = "replay-agent";
        let path = state::terminal_history_path(id);
        std::fs::create_dir_all(path.parent().expect("a parent directory"))
            .expect("the history directory");
        std::fs::write(&path, "an earlier session\n").expect("a saved scrollback");

        let spawn = replaying_scrollback(
            id,
            Spawn {
                program: "/bin/sh".to_string(),
                // Prints, then stays up: a process that exits takes the grid
                // with it before there is anything to read.
                args: vec!["-c".to_string(), "printf 'the new session\n'; sleep 30".to_string()],
                env: Vec::new(),
            },
        );
        let terminal = cx
            .update(|cx| {
                Terminal::create(
                    id.to_string(),
                    spawn.program,
                    spawn.args,
                    spawn.env,
                    std::env::temp_dir(),
                    false,
                    cx,
                )
            })
            .expect("spawning the replay wrapper");

        // Real processes on a real clock, so this waits on the wall rather
        // than on the test executor.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let screen = loop {
            let screen = cx.update(|cx| terminal.read(cx).capture_history().join("\n"));
            let done = screen.contains("an earlier session") && screen.contains("the new session");
            if done || std::time::Instant::now() > deadline {
                break screen;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };

        assert!(
            screen.contains("an earlier session"),
            "the restarted session came back without the old output: {screen:?}"
        );
        assert!(
            screen.contains("the new session"),
            "the agent itself never ran: {screen:?}"
        );
        assert!(
            !path.exists(),
            "the hand-off file was left behind at {} — the next start would \
             replay it again",
            path.display()
        );
    }

    #[test]
    fn the_restart_rule_fills_the_width_exactly() {
        for columns in [1, 10, 24, 25, 40, 80, 200] {
            let rule = restart_rule(columns);
            let line = rule
                .lines()
                .find(|line| line.contains('─'))
                .expect("the rule is one of the lines");
            let drawn = line
                .replace("\u{1b}[2m", "")
                .replace("\u{1b}[0m", "")
                .chars()
                .count();
            assert_eq!(
                drawn, columns,
                "a {columns}-column rule was drawn {drawn} wide — short of the \
                 edge it reads as output, past it as a wrapped line"
            );
        }
        // Wide enough to say what it is; too narrow and it is a plain break
        // rather than a truncated word.
        assert!(restart_rule(80).contains("restarted"));
        assert!(!restart_rule(10).contains("restart"));
    }

    /// The rule marks the seam, so it has to be written *after* what the old
    /// session printed — a marker above the output it follows would say the
    /// restart happened before it did.
    #[gpui::test]
    fn the_hand_off_ends_with_the_restart_rule(cx: &mut gpui::TestAppContext) {
        let _ptys = crate::terminal::tests::RealPtys::allow(&cx.executor());
        let id = "rule-agent";
        let path = state::terminal_history_path(id);
        std::fs::create_dir_all(path.parent().expect("a parent directory"))
            .expect("the history directory");
        let _ = std::fs::remove_file(&path);

        let terminal = cx
            .update(|cx| {
                Terminal::create(
                    id.to_string(),
                    "/bin/sh".to_string(),
                    vec![
                        "-c".to_string(),
                        "printf 'the old session\n'; sleep 30".to_string(),
                    ],
                    Vec::new(),
                    std::env::temp_dir(),
                    false,
                    cx,
                )
            })
            .expect("spawning a session to restart");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !cx
            .update(|cx| terminal.read(cx).capture_history().join("\n"))
            .contains("the old session")
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the session never printed anything to hand over"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let columns = cx.update(|cx| {
            let terminal = terminal.read(cx);
            terminal.write_history_to(path.clone(), &restart_rule(terminal.size.cols()));
            terminal.shutdown();
            terminal.size.cols()
        });

        let handed_over = std::fs::read_to_string(&path).expect("the hand-off file");
        let _ = std::fs::remove_file(&path);
        let output = handed_over
            .find("the old session")
            .expect("the old output is in the hand-off");
        let rule = handed_over
            .find('─')
            .expect("the rule is in the hand-off");
        assert!(
            output < rule,
            "the rule was written above the output it marks the end of: \
             {handed_over:?}"
        );
        assert!(
            handed_over.contains(&"─".repeat(3)),
            "a {columns}-column terminal got no rule: {handed_over:?}"
        );
    }

    /// Nothing saved is every start but a restart, and those must not be
    /// wrapped in a shell: the agent has to stay the PTY's own child.
    #[gpui::test]
    fn a_first_start_is_spawned_unwrapped(_cx: &mut gpui::TestAppContext) {
        let id = "no-replay-agent";
        let _ = std::fs::remove_file(state::terminal_history_path(id));
        let spawn = replaying_scrollback(
            id,
            Spawn {
                program: "claude".to_string(),
                args: vec!["--continue".to_string()],
                env: Vec::new(),
            },
        );
        assert_eq!(spawn.program, "claude");
        assert_eq!(spawn.args, vec!["--continue".to_string()]);
    }

    fn agent(name: &str, group: Option<&str>) -> AgentRecord {
        AgentRecord {
            id: name.to_string(),
            name: name.to_string(),
            description: String::new(),
            workdir: PathBuf::from("/repo"),
            branch: None,
            preset: None,
            command: None,
            resume_command: None,
            env: state::Env::default(),
            terminals: Vec::new(),
            env_presets: Vec::new(),
            group: group.map(str::to_string),
        }
    }

    /// The sidebar draws groups from indices into two lists, so a mismatch
    /// between them is a panic rather than a wrong pixel — this renders a
    /// project with a folded group, an unfolded one and an empty one. It
    /// then checks the rule that makes folding safe: an agent that becomes
    /// the selection has its group opened, so what is on screen always has a
    /// row in the panel.
    #[gpui::test]
    fn a_folded_group_still_gives_up_its_agent_when_selected(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);

        workspace.update(cx, |this, cx| {
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.groups = vec![
                AgentGroup::new("review"),
                AgentGroup {
                    name: "later".into(),
                    expanded: false,
                },
                AgentGroup::new("empty"),
            ];
            project.agents = vec![
                agent("mine", None),
                agent("a-review", Some("review")),
                agent("hidden", Some("later")),
                // Membership no group answers for: an extra row in the
                // ungrouped run, never a row that isn't drawn at all.
                agent("orphan", Some("gone")),
            ];
            project.normalize_agent_order();
            this.state.projects = vec![project];
            cx.notify();
        });
        cx.run_until_parked();

        workspace.update(cx, |this, _| {
            assert!(
                this.reveal_agent(&"hidden".to_string()),
                "an agent inside a folded group had nothing to unfold"
            );
            assert!(this.state.projects[0].groups[1].expanded);
            // Already visible: nothing to change, and nothing to persist.
            assert!(!this.reveal_agent(&"mine".to_string()));
        });
    }

    /// Reopening the search dialog reuses the open one rather than stacking
    /// a second panel on top of it.
    #[gpui::test]
    fn reopening_search_does_not_stack_dialogs(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);

        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.open_search_dialog(window, cx);
                this.open_search_dialog(window, cx);
            })
        });

        // Without a terminal on screen there is nothing to search, so the
        // dialog must not have opened at all.
        assert!(workspace.read_with(cx, |this, _| this.search_dialog.is_none()));
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
    }
}
