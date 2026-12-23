//! What an extension can see and do in harmonium, and nothing more.
//!
//! An extension is registered once at startup and is then only ever called
//! through [`Extension`]; it reaches back through a [`Host`]. Neither side
//! names anything the other implements, so a feature built this way can be
//! compiled out without the rest of harmonium noticing.
//!
//! harmonium talks to an extension in two ways. It asks questions through
//! [`Extension`]: those are called while harmonium is in the middle of
//! updating itself, so they only compute an answer and must not call back
//! into the [`Host`]. It tells what happened through [`WorkspaceEvent`]s,
//! which [`Host::subscribe`] delivers after harmonium's update is over, so
//! a handler may do anything, the [`Host`] included.

use std::path::PathBuf;
use std::rc::Rc;

use gpui::{
    div, AnyView, App, Context, Div, Entity, FocusHandle, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, WeakEntity, Window,
};
use gpui_component::tab::Tab;

use crate::theme;

use crate::state::{AgentId, Env, EnvPresetRecord, GroupId, WorkspaceMode};
use crate::workspace::Workspace;

/// A yes/no an extension can put in front of the user, in a tab of its own
/// or wherever it shows views: harmonium's own, so it looks like every
/// other question harmonium asks.
#[cfg_attr(not(feature = "collab"), allow(unused_imports))]
pub use crate::dialogs::{ConfirmDialog, ConfirmEvent};

/// A form's key context and the action ctrl-enter dispatches in it, for an
/// extension's own form to submit on it as harmonium's do.
#[cfg_attr(not(feature = "review"), allow(unused_imports))]
pub(crate) use crate::dialogs::{Submit, FORM_CONTEXT};

/// The sidebar's list of projects, groups and agents, for an extension to
/// put beside what it asks — see [`Host::agent_picker`].
#[cfg_attr(not(feature = "collab"), allow(unused_imports))]
pub use crate::workspace::picker::{AgentPicker, PickerHooks, PickerRow};

pub trait Extension: 'static {
    /// Environments offered beside the user's own: listed with them in the
    /// settings, and ticked onto an agent the same way. They are the only
    /// way an extension reaches a session's command line, so what a session
    /// runs with is always written where the user can see it.
    ///
    /// Where an agent may lack one — it lacks the environment, or it is
    /// the planner, which gets none of what the extension has bash read —
    /// the command says so the way bash does, `${NAME:-}`.
    fn environments(&self, _cx: &App) -> Vec<ProvidedEnvironment> {
        Vec::new()
    }

    /// Names this extension's environments and variables went by before,
    /// old first. What is saved under one — ticked on agents and presets,
    /// written in commands — is renamed when the extension is registered,
    /// so renaming one does not quietly take it away from anybody.
    fn former_names(&self) -> FormerNames {
        FormerNames::default()
    }

    /// Called as an agent's session is launched, first start and every
    /// resume alike.
    fn launch(&self, _agent: &AgentInfo, _cx: &App) -> LaunchAdditions {
        LaunchAdditions::default()
    }

    /// The kinds of tab this extension adds after an agent's shell tabs.
    /// Asked once, when the extension is registered.
    fn agent_tab_kinds(&self) -> Vec<AgentTabKind> {
        Vec::new()
    }

    /// How this extension opens an agent's file in a tab of the agent's,
    /// for [`Host::open_file`]. Asked once, when it is registered; the last
    /// extension to offer one is the one used.
    fn file_opener(&self) -> Option<FileOpener> {
        None
    }

    fn agent_row(&self, _agent: &AgentId, _cx: &App) -> RowDecoration {
        RowDecoration::default()
    }

    /// A section for the forms that say what an agent is: the new task's,
    /// and the one editing an agent. Built each time one opens; called
    /// while harmonium is updating, so it must not use the [`Host`] —
    /// [`Host::agent_picker`] excepted, which only makes a view.
    fn agent_form_section(
        &self,
        _form: &AgentForm,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<FormSection> {
        None
    }

    /// A section for the settings dialog, built each time it opens.
    fn settings_section(&self, _window: &mut Window, _cx: &mut App) -> Option<SettingsSection> {
        None
    }
}

/// Which form an [`Extension::agent_form_section`] is for.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentForm {
    /// The project the agent is in, or is to be spawned in.
    pub project_path: PathBuf,
    /// The agent edited, or for a task not spawned yet the id it will be
    /// spawned with: [`Host::agent`] knows it only once it is.
    pub agent: AgentId,
    /// The sidebar group it is in, or is to be spawned in, by id.
    pub group: Option<GroupId>,
}

pub struct FormSection {
    /// What the form labels it as.
    pub title: SharedString,
    pub view: AnyView,
    /// Called with the agent once the form is saved — for a new task, once
    /// it is spawned — and never when it is cancelled. Called after
    /// harmonium's update, so it may use the [`Host`].
    pub save: Rc<dyn Fn(&AgentId, &mut App)>,
}

/// An environment an extension offers: what it needs, which the user sees
/// but cannot change, and what the user may add to it.
#[derive(Clone, Debug, PartialEq)]
pub struct ProvidedEnvironment {
    pub name: String,
    pub fixed: Env,
    /// The additions until the user changes them.
    pub default_additions: Env,
    /// Variables of this environment that only an agent should get: flags
    /// naming one agent's config or socket, which the planner has no
    /// session for. Named rather than inferred — it used to be read off
    /// the per-variable bash flag, which said nothing about who the value
    /// was for.
    pub agent_only: Vec<String>,
    /// Its setup, run as a user's environment's is (see
    /// [`EnvPresetRecord::setup`]): shown, not editable.
    pub setup: String,
}

impl ProvidedEnvironment {
    /// What refers to it: its name, which the extension keeps.
    pub fn id(&self) -> crate::state::EnvId {
        self.name.as_str().into()
    }

    /// The environment as agents get it: `additions`, or the defaults
    /// without any, laid over what is fixed — except where they would
    /// replace part of it.
    pub fn with_additions(&self, additions: Option<&Env>) -> EnvPresetRecord {
        let additions = additions.unwrap_or(&self.default_additions);
        // Nothing is overwritten here: an addition under a name this
        // environment fixes is dropped, so the two halves never share one.
        let env = Env::from_vars(
            self.fixed.vars().iter().cloned().chain(
                additions
                    .vars()
                    .iter()
                    .filter(|var| !self.fixed.vars().iter().any(|fixed| fixed.name == var.name))
                    .cloned(),
            ),
        );
        EnvPresetRecord {
            id: self.id(),
            name: self.name.clone(),
            env,
            extends: Vec::new(),
            agents_only: false,
            valid_for: Default::default(),
            setup: self.setup.clone(),
        }
    }
}

#[derive(Default, Clone, Debug, PartialEq)]
pub struct FormerNames {
    pub environments: Vec<(&'static str, &'static str)>,
    pub variables: Vec<(&'static str, &'static str)>,
}

#[derive(Default, Clone, Debug, PartialEq)]
pub struct LaunchAdditions {
    /// Prompts the session may stop at on its way up, and what to type at
    /// them. Each is answered at most once, and only for a while after the
    /// launch — see [`AUTO_ANSWER_WINDOW`].
    pub auto_answers: Vec<AutoAnswer>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AutoAnswer {
    /// Text that appears on screen when the prompt is showing.
    pub screen_contains: String,
    pub input: String,
}

/// How long after a launch an [`AutoAnswer`] is still looked for.
pub const AUTO_ANSWER_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

/// A tab an extension may give every agent. Whether an agent has it is
/// asked while drawing; its view is made only once the tab is selected, and
/// kept until the agent is removed.
pub struct AgentTabKind {
    /// Unique among all extensions' tab kinds.
    pub id: SharedString,
    /// Whether the agent has this tab now, and how it is labelled. Called
    /// while drawing, so it must be cheap.
    pub label: TabLabelFn,
    /// The tab's view, made the first time the tab is selected. Called
    /// while harmonium is updating, like a hook: it must not use the [`Host`].
    pub open: TabOpenFn,
}

pub type TabLabelFn = Box<dyn Fn(&AgentId, &App) -> Option<TabLabel>>;
pub type TabOpenFn = Box<dyn Fn(&AgentId, &mut Window, &mut App) -> TabView>;

/// An [`AgentTabKind`]'s view, and where the keyboard goes while it is
/// shown. Without a focus the workspace keeps the keyboard, and the view
/// gets no keys at all — not even the shortcuts that would act on it.
pub struct TabView {
    pub view: AnyView,
    pub focus: Option<FocusHandle>,
    /// For a view that can hold edits not saved yet: its tab is marked
    /// while it does, and closing it asks first.
    pub edits: Option<TabEdits>,
    /// For a view with text to search: what the app's search shortcut does
    /// while the tab is on screen, which its own shortcut does in any case.
    pub search: Option<TabSearch>,
}

impl<V: Render> From<Entity<V>> for TabView {
    fn from(view: Entity<V>) -> Self {
        Self {
            view: view.into(),
            focus: None,
            edits: None,
            search: None,
        }
    }
}

/// A tab's view whose text the user can search: [`TabSearch::find`] opens its
/// find bar, which is what the tab's own shortcut does.
pub trait Searchable: Render {
    fn find(&mut self, window: &mut Window, cx: &mut Context<Self>);
}

/// A [`Searchable`] view, as harmonium holds it beside the tab.
#[derive(Clone)]
pub struct TabSearch(FindFn);

impl TabSearch {
    pub fn of<V: Searchable>(view: &Entity<V>) -> Self {
        let asking = view.downgrade();
        Self(Rc::new(move |window, cx| {
            if let Some(view) = asking.upgrade() {
                view.update(cx, |view, cx| view.find(window, cx));
            }
        }))
    }

    /// Ask the view to put its find bar in front of the user. Nothing for a
    /// view that is gone.
    pub fn find(&self, window: &mut Window, cx: &mut App) {
        (self.0)(window, cx)
    }
}

/// A tab's view that can hold edits not saved yet.
pub trait Unsaved: Render {
    fn unsaved(&self, cx: &App) -> bool;

    /// Save the edits. `done` hears, once, whether they are saved; when
    /// not, the view shows why.
    fn save(&mut self, done: SaveDone, window: &mut Window, cx: &mut gpui::Context<Self>);
}

pub type SaveDone = Box<dyn FnOnce(bool, &mut App)>;

/// Opens the file at a path relative to the agent's working directory in a
/// tab of the agent's; `OpenDone` hears whether it did, and if not why.
pub type FileOpener = Rc<dyn Fn(&AgentInfo, String, OpenDone, &mut Window, &mut App)>;

pub type OpenDone = Box<dyn FnOnce(Result<(), String>, &mut App)>;

type SaveFn = Rc<dyn Fn(SaveDone, &mut Window, &mut App)>;
type FindFn = Rc<dyn Fn(&mut Window, &mut App)>;
type ObserveFn = Rc<dyn Fn(Box<dyn Fn(&mut App)>, &mut App) -> Subscription>;

/// An [`Unsaved`] view, as harmonium holds it beside the tab.
#[derive(Clone)]
pub struct TabEdits {
    unsaved: Rc<dyn Fn(&App) -> bool>,
    save: SaveFn,
    observe: ObserveFn,
}

impl TabEdits {
    pub fn of<V: Unsaved>(view: &Entity<V>) -> Self {
        let (reads, saves, observed) = (view.downgrade(), view.downgrade(), view.downgrade());
        Self {
            unsaved: Rc::new(move |cx| {
                (reads.upgrade()).is_some_and(|view| view.read(cx).unsaved(cx))
            }),
            save: Rc::new(move |done, window, cx| match saves.upgrade() {
                Some(view) => view.update(cx, |view, cx| view.save(done, window, cx)),
                None => done(false, cx),
            }),
            observe: Rc::new(move |changed, cx| match observed.upgrade() {
                Some(view) => cx.observe(&view, move |_, cx| changed(cx)),
                None => Subscription::new(|| {}),
            }),
        }
    }

    pub fn unsaved(&self, cx: &App) -> bool {
        (self.unsaved)(cx)
    }

    pub fn save(&self, done: SaveDone, window: &mut Window, cx: &mut App) {
        (self.save)(done, window, cx)
    }

    /// Call `changed` whenever the view may have changed, for as long as
    /// the subscription is kept.
    pub fn observe(&self, changed: impl Fn(&mut App) + 'static, cx: &mut App) -> Subscription {
        (self.observe)(Box::new(changed), cx)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TabLabel {
    pub title: SharedString,
    /// A count shown beside the title.
    pub badge: Option<u32>,
    /// Something in the tab wants the user.
    pub attention: bool,
}

impl TabLabel {
    /// This label as a tab for a gpui-component `TabBar`, the way the
    /// agent's tab row shows it: the title, then the badge as a count, or a
    /// dot for attention without one. An extension's own tab rows use it
    /// too, so they look like harmonium's.
    pub fn tab(&self) -> Tab {
        let tab = Self::bare_tab(&self.title);
        match self.marker() {
            Some(marker) => tab.suffix(marker),
            None => tab,
        }
    }

    /// [`tab`](Self::tab) with `close` after the badge or dot: a tab's
    /// suffix is one element, and setting another replaces it.
    pub fn closable_tab(&self, close: impl IntoElement) -> Tab {
        Self::bare_tab(&self.title).suffix(
            div()
                .flex()
                .items_center()
                .gap_1()
                .children(self.marker())
                .child(close),
        )
    }

    fn bare_tab(title: &SharedString) -> Tab {
        // Padded on the tab itself, not inside it: the underline variant
        // draws the selection under the tab's own box, so this widens it
        // from the label's width to the whole tab.
        Tab::new().label(title.clone()).px_1p5()
    }

    /// The badge as a count, or a dot for attention without one.
    fn marker(&self) -> Option<Div> {
        let tint = if self.attention {
            theme::accent()
        } else {
            theme::fg_dim()
        };
        match self.badge {
            Some(count) => Some(
                div()
                    .debug_selector(|| "tab-badge".into())
                    .px_1()
                    .rounded_sm()
                    .bg(theme::selected_bg())
                    .text_xs()
                    .text_color(tint)
                    .child(SharedString::from(count.to_string())),
            ),
            None if self.attention => Some(div().text_xs().text_color(theme::accent()).child("●")),
            None => None,
        }
    }
}

#[derive(Default, Clone, Debug, PartialEq)]
pub struct RowDecoration {
    /// Shown after the name, smaller and dimmer.
    pub subtitle: Option<SharedString>,
    /// Something here wants the user.
    pub attention: bool,
}

/// Something that happened in harmonium, as [`Host::subscribe`] delivers it.
#[derive(Clone, Debug, PartialEq)]
pub enum WorkspaceEvent {
    /// A new agent was spawned; its session is starting.
    AgentAdded { agent: AgentId },
    /// The user edited the agent: its name, command or environments.
    AgentChanged { agent: AgentId },
    /// The agent is gone for good: forget whatever is kept about it.
    AgentRemoved { agent: AgentId },
    /// The project at `path` is gone, its agents removed before it: forget
    /// whatever is kept about it.
    ProjectRemoved { path: PathBuf },
    /// The sidebar group is gone; its agents are ungrouped, not removed.
    GroupRemoved { group: GroupId },
    /// What the agent's session is doing changed, as [`AgentInfo::activity`]
    /// reports it: set through [`Host::set_activity`], or cleared because
    /// the session started, exited or was torn down. Only real changes.
    ActivityChanged {
        agent: AgentId,
        activity: Option<Activity>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity {
    Working,
    /// Stopped on a question to the user, or a permission.
    Waiting,
    /// Finished its turn.
    Done,
}

pub struct SettingsSection {
    /// What the settings' sidebar lists the page as.
    pub title: SharedString,
    pub view: AnyView,
    /// Called when the dialog is saved, never when it is cancelled.
    pub save: Box<dyn FnOnce(&mut App)>,
}

/// An agent as an extension sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentInfo {
    pub id: AgentId,
    pub name: String,
    pub project: String,
    pub project_path: PathBuf,
    /// The sidebar group it sits under in its project, by id: see
    /// [`crate::state::AgentGroup`].
    pub group: Option<GroupId>,
    pub branch: Option<String>,
    /// Where it works: its worktree, or the project's checkout.
    pub workdir: PathBuf,
    /// The preset it runs, by id, if it runs one; `command` is then that
    /// preset's, resolved as of now.
    pub preset: Option<crate::state::PresetId>,
    /// What a fresh session is started with. Empty for an agent whose preset
    /// no longer exists, which cannot be started.
    pub command: String,
    /// Its own variables — empty while it follows a preset, which carries
    /// them instead. Not the environments it is given: those are composed
    /// at every start, and composing is where values are resolved.
    pub env: Env,
    pub env_presets: Vec<crate::state::EnvId>,
    /// Its session has been started in this run of harmonium and not exited.
    pub running: bool,
    /// What its session is doing, as an extension last set it with
    /// [`Host::set_activity`]. `None` while it is not running, and while no
    /// extension has said.
    pub activity: Option<Activity>,
}

impl AgentInfo {
    /// Whether it is given the environment `name`, one an extension
    /// provides — whose id is its name.
    pub fn has_environment(&self, name: &str) -> bool {
        self.env_presets.iter().any(|held| held == name)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectInfo {
    pub name: String,
    pub path: PathBuf,
    /// What new worktrees branch off.
    pub default_branch: String,
    pub agent_count: usize,
    /// Its sidebar groups, by id, in sidebar order.
    pub groups: Vec<GroupId>,
}

/// What the spawn form opens with.
#[derive(Clone, Debug, Default)]
pub struct SpawnRequest {
    pub project_path: PathBuf,
    pub task: String,
    pub workspace: WorkspaceMode,
    /// Branch the new worktree forks from; empty leaves it to the planner.
    pub base_branch: String,
    /// The preset to run, by id. When it names one, the form opens linked
    /// to it and `command` and `env` are ignored.
    pub preset: Option<crate::state::PresetId>,
    pub command: String,
    pub env: Env,
    pub env_presets: Vec<crate::state::EnvId>,
    /// Replaces the form's title.
    pub heading: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SpawnOutcome {
    Spawned { agent: AgentId, name: String },
    Cancelled,
}

/// Called once, after harmonium's update, so it may use the [`Host`].
pub type SpawnDone = Box<dyn FnOnce(SpawnOutcome, &mut App)>;

/// The extension's handle on harmonium.
#[derive(Clone)]
pub struct Host {
    workspace: WeakEntity<Workspace>,
}

impl Host {
    pub(crate) fn new(workspace: WeakEntity<Workspace>) -> Self {
        Self { workspace }
    }

    /// Call `f` on the workspace for reading; `None` once it is gone.
    fn read<R>(&self, cx: &App, f: impl FnOnce(&Workspace, &App) -> R) -> Option<R> {
        Some(f(self.workspace.upgrade()?.read(cx), cx))
    }

    /// Call `f` on the workspace for updating; `None` once it is gone.
    fn update<R>(
        &self,
        cx: &mut App,
        f: impl FnOnce(&mut Workspace, &mut gpui::Context<Workspace>) -> R,
    ) -> Option<R> {
        Some(self.workspace.upgrade()?.update(cx, f))
    }

    // Everything below forwards to the workspace method of the same name,
    // and does nothing, or returns nothing, once harmonium has closed. The
    // test at the end of this file holds the names together.

    /// Hook `extension` into harmonium, once, at startup. Names it went by
    /// before are renamed in the saved state as it is registered — see
    /// [`Extension::former_names`].
    pub fn register_extension(&self, extension: impl Extension, cx: &mut App) {
        self.update(cx, |workspace, _| workspace.register_extension(extension));
    }

    pub fn agents(&self, cx: &App) -> Vec<AgentInfo> {
        self.read(cx, |workspace, cx| workspace.agents(cx))
            .unwrap_or_default()
    }

    /// One agent, if it is still there.
    pub fn agent(&self, agent: &AgentId, cx: &App) -> Option<AgentInfo> {
        self.read(cx, |workspace, cx| workspace.agent(agent, cx))
            .flatten()
    }

    /// Asks git for each project's default branch, so not for every frame.
    pub fn projects(&self, cx: &App) -> Vec<ProjectInfo> {
        self.read(cx, |workspace, cx| workspace.projects(cx))
            .unwrap_or_default()
    }

    pub fn has_agent(&self, agent: &AgentId, cx: &App) -> bool {
        self.read(cx, |workspace, cx| workspace.has_agent(agent, cx))
            .unwrap_or(false)
    }

    /// Start the agent's session if it isn't running — resuming it, as
    /// selecting it would.
    pub fn ensure_running(&self, agent: &AgentId, cx: &mut App) {
        self.update(cx, |workspace, cx| workspace.ensure_running(agent, cx));
    }

    /// Show the agent, as clicking its row would. Nothing happens for one
    /// that is gone.
    pub fn select_agent(&self, agent: &AgentId, window: &mut Window, cx: &mut App) {
        self.update(cx, |workspace, cx| {
            workspace.select_agent(agent, window, cx)
        });
    }

    /// Show the agent with one of its extension tabs, by its
    /// [`AgentTabKind::id`], opening the tab's view if it has none yet.
    /// Nothing happens for an agent that is gone or does not have the tab.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the review extension is its first user")
    )]
    pub fn select_tab(&self, agent: &AgentId, tab: &str, window: &mut Window, cx: &mut App) {
        self.update(cx, |workspace, cx| {
            workspace.select_tab(agent, tab, window, cx)
        });
    }

    /// Open `view` in a new tab of the agent's, titled `title`, after its
    /// other tabs, and make it the agent's shown tab — shown now if the
    /// agent is selected, otherwise when the user selects it. The user
    /// closes it; it is not kept across restarts. Returns the tab's id, or
    /// `None` for an agent that is gone.
    pub fn open_tab(
        &self,
        agent: &AgentId,
        title: SharedString,
        view: TabView,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<String> {
        self.update(cx, |workspace, cx| {
            workspace.open_tab(agent, title, view, window, cx)
        })
        .flatten()
    }

    /// Put `view` and `title` in place of an [opened](Self::open_tab) tab's,
    /// and make it the agent's shown tab as opening it did. False, and
    /// nothing happens, when the agent has no such tab — the user closed it,
    /// or it is another agent's.
    pub fn replace_tab(
        &self,
        agent: &AgentId,
        tab: &str,
        title: SharedString,
        view: TabView,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        self.update(cx, |workspace, cx| {
            workspace.replace_tab(agent, tab, title, view, window, cx)
        })
        .unwrap_or(false)
    }

    /// Open the agent's file at `path`, relative to its working directory,
    /// in a tab of its own, for the user to read or edit; `done` hears, once
    /// and never from inside this call, whether it was opened, and if not
    /// why — a file that is not text, for one.
    pub fn open_file(
        &self,
        agent: &AgentId,
        path: String,
        done: OpenDone,
        window: &mut Window,
        cx: &mut App,
    ) {
        match self.workspace.upgrade() {
            Some(workspace) => workspace.update(cx, |workspace, cx| {
                workspace.open_file(agent, path, done, window, cx)
            }),
            None => cx.defer(move |cx| done(Err("harmonium is closing".into()), cx)),
        }
    }

    /// Whether [`Self::open_file`] can open anything: an extension that
    /// opens files is built in.
    pub fn opens_files(&self, cx: &App) -> bool {
        self.read(cx, |workspace, _| workspace.opens_files())
            .unwrap_or(false)
    }

    /// The spawn dialog's form as a view to place anywhere. Submitting it
    /// plans and spawns exactly as the dialog does; `done` hears how it
    /// ended, once.
    pub fn spawn_form(
        &self,
        request: SpawnRequest,
        done: SpawnDone,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyView> {
        self.update(cx, |workspace, cx| {
            workspace.spawn_form(request, done, window, cx)
        })
    }

    /// Say what the agent's session is doing; `None` when it can no longer
    /// tell. Kept only for the session running now: ignored for an agent
    /// whose session is not running, and forgotten when it stops or is
    /// started again. When two extensions set it, the last one wins.
    pub fn set_activity(&self, agent: &AgentId, activity: Option<Activity>, cx: &mut App) {
        self.update(cx, |workspace, cx| {
            workspace.set_activity(agent, activity, cx)
        });
    }

    /// Remove the agent as the user's × does, without asking: its session
    /// ends and its worktree is deleted; the branch is kept. Refused, with
    /// why, whenever the × would refuse — uncommitted changes, for one.
    pub fn remove_agent(&self, agent: &AgentId, cx: &mut App) -> Result<(), String> {
        self.update(cx, |workspace, cx| workspace.remove_agent(agent, cx))
            .unwrap_or_else(|| Err("harmonium is closing".into()))
    }

    // The Host's own, with no workspace method behind them.

    /// The sidebar's list — projects, their groups and agents, in its order
    /// and drawn with its rows — as a view an extension puts where it asks
    /// the user to pick some of them. Only `open_project` is unfolded at
    /// first; what a row does is up to `hooks`. Only makes the view, so it
    /// may be called where the [`Host`] may not otherwise be.
    pub fn agent_picker(
        &self,
        open_project: Option<PathBuf>,
        hooks: PickerHooks,
        window: &mut Window,
        cx: &mut App,
    ) -> gpui::Entity<AgentPicker> {
        AgentPicker::new(self.workspace.clone(), open_project, hooks, window, cx)
    }

    /// Hear every [`WorkspaceEvent`], each after the update that caused it.
    /// Dropping the subscription stops it; an extension that listens for
    /// as long as harmonium runs detaches it.
    pub fn subscribe(
        &self,
        cx: &mut App,
        handler: impl Fn(&WorkspaceEvent, &mut App) + 'static,
    ) -> Subscription {
        match self.workspace.upgrade() {
            Some(workspace) => cx.subscribe(&workspace, move |_, event, cx| handler(event, cx)),
            None => Subscription::new(|| {}),
        }
    }

    /// Whether harmonium is still there: false once its window has closed,
    /// which is when an extension's own tasks should end.
    pub fn is_open(&self) -> bool {
        self.workspace.upgrade().is_some()
    }

    /// Redraw: something an extension contributes has changed.
    pub fn notify(&self, cx: &mut App) {
        self.update(cx, |_, cx| cx.notify());
    }
}

#[cfg(test)]
mod tests {
    /// Each extension, and the extensions it builds on. Extensions are
    /// compiled out by feature, so nothing may name one but those built on
    /// it — and the line in `main.rs` that registers it.
    const EXTENSIONS: &[(&str, &[&str])] = &[
        ("mcp", &[]),
        ("collab", &["mcp"]),
        ("review", &["mcp"]),
        ("file_view", &["mcp"]),
        ("agent_state", &[]),
    ];

    /// What harmonium is made of besides the extensions and what they may
    /// use: its model (`state`), the log, the theme and shared widgets.
    const CORE: &[&str] = &[
        "workspace",
        "dialogs",
        "planner",
        "terminal",
        "launch",
        "git",
    ];

    /// The Host's methods without a workspace method of the same name.
    const HOST_ONLY: &[&str] = &[
        "new",
        "read",
        "update",
        "agent_picker",
        "subscribe",
        "is_open",
        "notify",
    ];

    /// The Host forwards to the workspace under the same names, so one
    /// operation is called one thing on both sides.
    #[test]
    fn every_host_method_is_a_workspace_method_of_the_same_name() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let host = std::fs::read_to_string(src.join("extension.rs")).unwrap();
        let host = host
            .split("impl Host {")
            .nth(1)
            .unwrap()
            .split("\n}\n")
            .next()
            .unwrap();
        fn sources(dir: &std::path::Path) -> String {
            (std::fs::read_dir(dir).unwrap())
                .map(|entry| entry.unwrap().path())
                .map(|path| match path.is_dir() {
                    true => sources(&path),
                    false => std::fs::read_to_string(path).unwrap(),
                })
                .collect()
        }
        let workspace = sources(&src.join("workspace"));
        let names: Vec<&str> = host
            .split("fn ")
            .skip(1)
            .filter_map(|rest| rest.split(['(', '<']).next())
            .filter(|name| !HOST_ONLY.contains(name))
            .collect();
        assert!(names.len() >= 10, "found only {names:?}");
        for name in names {
            assert!(
                workspace.contains(&format!("pub(crate) fn {name}("))
                    || workspace.contains(&format!("pub fn {name}(")),
                "Host::{name} has no Workspace::{name}"
            );
        }
    }

    #[test]
    fn extensions_and_core_meet_only_in_this_file() {
        fn sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            let listing = std::fs::read_dir(dir)
                .unwrap_or_else(|error| panic!("reading {}: {error}", dir.display()));
            for entry in listing.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    sources(&path, out);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    out.push(path);
                }
            }
        }
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        sources(&src, &mut files);
        for file in files {
            let relative = file.strip_prefix(&src).unwrap();
            if relative.starts_with("bin") || relative == std::path::Path::new("main.rs") {
                continue;
            }
            // An extension is a directory of its own (`collab/`) or a
            // single file (`agent_state.rs`); either way that is its home,
            // and `starts_with` matches whole components, not prefixes.
            let own = EXTENSIONS.iter().find(|(name, _)| {
                relative.starts_with(name)
                    || relative == std::path::Path::new(&format!("{name}.rs"))
            });
            let text = std::fs::read_to_string(&file)
                .unwrap_or_else(|error| panic!("reading {}: {error}", file.display()));
            // And the other way round: an extension reaches harmonium's
            // core through this file, never around it. Its tests may build
            // a workspace to run in, so they are not held to it.
            if let Some((own, _)) = own {
                let code = text.split("#[cfg(test)]").next().unwrap_or_default();
                for core in CORE {
                    assert!(
                        !code.contains(&format!("{core}::")),
                        "{} (part of {own}) uses {core} directly; go through src/extension.rs",
                        relative.display()
                    );
                }
            }
            for (name, _) in EXTENSIONS {
                let allowed =
                    own.is_some_and(|(own, built_on)| own == name || built_on.contains(name));
                assert!(
                    allowed || !text.contains(&format!("{name}::")),
                    "{} uses {name} directly; go through src/extension.rs",
                    relative.display()
                );
            }
        }
    }
}
