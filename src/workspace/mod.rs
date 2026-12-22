//! Root view: project/agent sidebar on the left, terminal pane on the right.
//! The modal dialogs are views of their own in [`crate::dialogs`]; this view
//! opens them and reacts to the events they emit, and gpui-component draws
//! them over it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    div, px, svg, AnyElement, App, AppContext as _, Bounds, ClickEvent, Context, Div, ElementId,
    Entity, FocusHandle, Focusable, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    Pixels, Point, Render, ScrollHandle, SharedString, Stateful, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, WeakEntity, Window,
};

use gpui_component::input::{InputEvent, InputState, SelectAll, TextareaState};
use gpui_component::WindowExt as _;

use crate::dialogs::{self, FirstFocus as _};
use crate::dialogs::{
    AgentDialog, AgentEvent, NewAgentEvent, NewAgentForm, Placement, SearchDialog, SearchEvent,
    SettingsEvent, SettingsValues, SettingsView,
};
use crate::extension::{
    self, Activity, AgentInfo, AgentTabKind, Extension, ProjectInfo, ProvidedEnvironment,
    RowDecoration, SettingsSection, SpawnDone, SpawnOutcome, SpawnRequest, TabLabel,
    WorkspaceEvent,
};
use crate::git;
use crate::launch::{self, Spawn};
use crate::log;
use crate::paging::{PageDown, PageUp};
use crate::planner;
use crate::state;
use crate::state::{
    AgentGroup, AgentId, AgentRecord, AppState, PendingAgentMove, ProjectRecord, SaveError,
    StateFile, TerminalTabRecord,
};
use crate::terminal::view::TerminalView;
use crate::terminal::{Terminal, TerminalEvent};
use crate::theme;
use crate::ui;

mod drafts;
mod log_panel;
mod main_pane;
mod panes;
pub(crate) mod picker;
mod sidebar;

use panes::Place;
pub(crate) use sidebar::init as init_filter_keys;
#[cfg(test)]
use sidebar::{filter_project, Filtered};

/// Lines the log field grows to before it scrolls. The buffer it shows
/// holds 500 entries, and a wrapped one costs more than a row — so this is
/// generous rather than exact, and the panel scrolls either way.
const LOG_MAX_ROWS: usize = 2000;

/// How often live scrollback is written out. Long enough that a chatty build
/// log isn't rewriting its file continuously, short enough that a session
/// killed without warning loses seconds of scrollback rather than all of it.
const HISTORY_AUTOSAVE: std::time::Duration = std::time::Duration::from_secs(15);

/// Marks a tab id as one an extension contributed, so it can never collide
/// with a shell tab's.
const EXTENSION_TAB_PREFIX: &str = "ext:";

use state::OPENED_TAB_PREFIX;

const MIN_SIDEBAR_WIDTH: f32 = 180.;
const MAX_SIDEBAR_WIDTH: f32 = 600.;

/// A tab an extension opened, see [`Workspace::open_tab`].
struct OpenedTab {
    /// Starts with [`OPENED_TAB_PREFIX`].
    id: String,
    title: SharedString,
    view: gpui::AnyView,
    /// Where the keyboard goes while it is shown, as for an extension's tab.
    focus: Option<gpui::FocusHandle>,
    /// Opened or replaced since the user last had it on screen: its tab and
    /// its agent's row say so.
    unseen: bool,
    /// For a view that can hold unsaved edits: the tab is marked while it
    /// does, and closing it asks first.
    edits: Option<extension::TabEdits>,
    /// For a view with text to search: what the app's search shortcut does
    /// while this tab is on screen.
    search: Option<extension::TabSearch>,
    /// Redraws the tab when the view's edits come or go.
    _watch: Option<gpui::Subscription>,
}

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

/// gpui wants a view for the item under the pointer, but a sidebar row's
/// drop is previewed by reordering the list in place, so this renders
/// nothing. A tab has [`panes::TabGhost`].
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
    /// A tab, into a pane's row or a pane of its own; `None` while it is
    /// in neither, where letting go leaves it where it was.
    Tab {
        agent: AgentId,
        tab: String,
        place: Option<Place>,
    },
}

/// One row of the sidebar's list, as [`Workspace::sidebar_rows`] lays them
/// out. Indices into the state, which drawing the row reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SidebarRow {
    /// The line saying there are no projects yet.
    NoProjects,
    /// `expanded` as drawn, which a filter can force.
    Project {
        project: usize,
        expanded: bool,
    },
    /// The line under an open project that holds neither agents nor groups.
    NoAgents {
        project: usize,
    },
    /// `agent` indexes the project's `agents`.
    Agent {
        project: usize,
        agent: usize,
    },
    /// `group` indexes the project's `groups`.
    GroupHeader {
        project: usize,
        group: usize,
    },
    NewGroup {
        project: usize,
    },
    /// An agent being described, by draft id.
    Draft {
        draft: u64,
    },
    /// The line saying the filter left nothing.
    NothingMatches,
    NewProject,
}

/// An agent opened before its terminal was up, waiting for that terminal to
/// take the keyboard. See [`Workspace::select_agent`].
struct PendingFocus {
    agent: AgentId,
    /// Sent once the terminal exists. Dropped unsent when a newer selection
    /// takes its place, which ends the wait.
    ready: futures::channel::oneshot::Sender<()>,
}

/// Prompts an extension asked to have answered on a freshly launched
/// session, looked for until [`extension::AUTO_ANSWER_WINDOW`] has passed.
struct PendingAnswers {
    launched: std::time::Instant,
    answers: Vec<extension::AutoAnswer>,
}

/// What the status line says, and how loudly.
#[derive(Clone, Debug)]
struct Status {
    message: String,
    level: log::Level,
}

/// What an inline edit is renaming.
#[derive(Clone, PartialEq, Debug)]
enum EditTarget {
    Agent(AgentId),
    /// A group header. Groups have no id of their own, so this is positional;
    /// the edit is transient enough that nothing gets to reorder underneath
    /// it, and the paths that could — removing a project or a group — end it.
    Group {
        project: usize,
        group: usize,
    },
    /// A terminal tab, named by the agent that owns it and the tab's own id.
    /// Both are stable, so — unlike a group — dragging tabs around under an
    /// open rename still renames the tab the user opened.
    Tab {
        agent: AgentId,
        tab: String,
    },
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
    Draft(u64),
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
    /// Per agent: its tabs in the order they were last shown, the one with
    /// the keyboard last. Each pane shows the last of its own; with none of
    /// them here, its first. See [`Self::active_tab`].
    recent_tabs: HashMap<AgentId, Vec<String>>,
    /// Agent terminals that have been superseded by a resume: shut down, but
    /// still rendered until the replacement emits its first output so the
    /// previous screen doesn't flash blank. Presence here *is* the "not yet
    /// painted" state — an entry is removed the moment the new terminal for
    /// the same id emits an event. Only agent terminals appear here; shell
    /// tabs are restarted from their history file instead, because a live and
    /// an outgoing terminal would otherwise fight over one history file.
    outgoing_terminals: HashMap<String, Entity<TerminalView>>,
    /// Agents whose session is being prepared — its environment resolved,
    /// its setups run — off the UI thread, so a second start waits.
    starting: HashSet<AgentId>,
    /// Each agent's process environment as its last start resolved it: what
    /// its shell tabs are given, so a tab opened next to a session has the
    /// session's environment without running its `$(…)` again.
    agent_envs: HashMap<AgentId, Vec<(String, String)>>,
    /// Agents whose saved terminals have been spawned in this session.
    /// Restoration is lazy: nothing is spawned until an agent is selected.
    restored: HashSet<AgentId>,
    selected: Option<AgentId>,
    /// Agents being described, each an entry in the sidebar until spawned
    /// or discarded. See [`drafts`].
    drafts: Vec<drafts::Draft>,
    next_draft: u64,
    /// The draft the main pane shows. `selected` is `None` meanwhile.
    shown_draft: Option<u64>,
    /// The agent shown before the draft that is shown now.
    before_draft: Option<AgentId>,
    /// The settings, which replace the whole window while open.
    settings_view: Option<Entity<SettingsView>>,
    /// The open search dialog, if any — held weakly for the reopen path:
    /// ctrl-shift-f while it is already up must reuse it, not stack a second
    /// panel. Not a record of openness — gpui-component's dialog layer holds
    /// the only strong handle, so this upgrades exactly as long as that layer
    /// shows the dialog, and nothing has to remember to clear it.
    search_dialog: Option<WeakEntity<SearchDialog>>,
    inline_edit: Option<InlineEdit>,
    /// A Page Up or Down is being handed to the tab on screen; see
    /// [`Self::forward_page`].
    forwarding_page: bool,
    resizing_sidebar: bool,
    /// The line under the terminal saying what just went wrong.
    status: Option<Status>,
    /// Pending drag, previewed in the list until the drop lands.
    drag_target: Option<DragTarget>,
    /// How large the tab being dragged was drawn in its row, which it keeps
    /// out of it.
    dragged_tab_size: Option<gpui::Size<Pixels>>,
    /// The divider between panes being dragged, by the pane before it.
    resizing_panes: Option<usize>,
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
    /// The agent tab/shift-tab in the filter has moved to, which enter opens
    /// instead of the first match. Forgotten whenever the filter changes.
    filter_highlight: Option<AgentId>,
    /// The log panel's contents, held in a field so they can be selected.
    /// Rewritten only when something is actually logged, so a selection
    /// survives for as long as nothing new arrives.
    log_text: Entity<TextareaState>,
    _filter_subscription: Subscription,
    /// See [`Self::focus_active_terminal`].
    _focus_lost_subscription: Subscription,
    pending_focus: Option<PendingFocus>,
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
    /// The tabs extensions give agents, in the order they were registered.
    extension_tab_kinds: Vec<AgentTabKind>,
    /// What opens an agent's file in a tab, if an extension does.
    file_opener: Option<extension::FileOpener>,
    /// The views of extension tabs opened so far, by agent and tab kind.
    /// Kept until the agent is removed.
    extension_views: HashMap<(AgentId, SharedString), crate::extension::TabView>,
    /// Tabs extensions opened for an agent, in the order they were opened,
    /// until the user closes them or the agent is removed. Never saved.
    opened_tabs: HashMap<AgentId, Vec<OpenedTab>>,
    /// What each agent's session is doing, as extensions set it. An entry
    /// means the session is running *now*: [`Self::set_activity`] refuses
    /// one for any other, and it is dropped whenever the session starts,
    /// exits or is torn down. Never saved — a session's activity does not
    /// outlive it.
    activities: HashMap<AgentId, Activity>,
    /// Prompts an extension asked to have answered, per freshly launched
    /// agent terminal, with when it was launched.
    auto_answers: HashMap<String, PendingAnswers>,
    focus_handle: FocusHandle,
    /// How many times it has rendered, for the test that keeps it cached.
    #[cfg(test)]
    renders: usize,
    /// Set by tests that only need a terminal *asked for*: its id is
    /// recorded here and no process is started.
    #[cfg(test)]
    pub(crate) unspawned_terminals: Option<Vec<String>>,
}

impl gpui::EventEmitter<WorkspaceEvent> for Workspace {}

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
        let filter =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter projects and agents…"));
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
        let filter_subscription = cx.subscribe(&filter, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.filter_highlight = None;
                cx.notify();
            }
        });
        // With nothing focused, gpui hands a key binding's action to the
        // window's root alone, which is above this view: the workspace's own
        // shortcuts would do nothing until something was clicked. So the
        // keyboard never stays nowhere — not at start, and not when what had
        // it goes away, like a closed dialog or a removed agent's terminal.
        let focus_lost_subscription = cx.on_focus_lost(window, |this, window, cx| {
            this.focus_active_terminal(window, cx)
        });
        let mut workspace = Self {
            state,
            state_file,
            save_conflict: false,
            terminals: HashMap::new(),
            terminal_subscriptions: HashMap::new(),
            recent_tabs: HashMap::new(),
            outgoing_terminals: HashMap::new(),
            starting: HashSet::new(),
            agent_envs: HashMap::new(),
            restored: HashSet::new(),
            selected: None,
            drafts: Vec::new(),
            next_draft: 0,
            shown_draft: None,
            before_draft: None,
            settings_view: None,
            search_dialog: None,
            inline_edit: None,
            forwarding_page: false,
            resizing_sidebar: false,
            status: None,
            drag_target: None,
            dragged_tab_size: None,
            resizing_panes: None,
            hovered_row: None,
            sidebar_scroll: ScrollHandle::new(),
            filter,
            filter_highlight: None,
            _filter_subscription: filter_subscription,
            _focus_lost_subscription: focus_lost_subscription,
            pending_focus: None,
            log_scroll: ScrollHandle::new(),
            log_version: log::version(),
            log_text,
            log_task: None,
            history_task: None,
            extensions: Vec::new(),
            extension_tab_kinds: Vec::new(),
            file_opener: None,
            extension_views: HashMap::new(),
            opened_tabs: HashMap::new(),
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
        workspace.focus_active_terminal(window, cx);
        cx.on_app_quit(|this, cx| {
            this.persist(cx);
            std::future::ready(())
        })
        .detach();
        workspace
    }

    pub fn register_extension(&mut self, extension: impl Extension) {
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
                log::info(format!(
                    "renamed ${old} to ${new} in commands and environments"
                ));
            }
        }
        self.extension_tab_kinds.extend(extension.agent_tab_kinds());
        if let Some(opener) = extension.file_opener() {
            self.file_opener = Some(opener);
        }
        self.extensions.push(Box::new(extension));
    }

    /// The environments extensions offer, as they define them.
    fn extension_environments(&self, cx: &App) -> Vec<ProvidedEnvironment> {
        self.extensions
            .iter()
            .flat_map(|extension| extension.environments(cx))
            .collect()
    }

    /// The environments extensions offer, with what the user added to them.
    fn provided_environments(&self, cx: &App) -> Vec<state::EnvPresetRecord> {
        let additions = &self.state.settings.env_additions;
        self.extension_environments(cx)
            .iter()
            .map(|provided| provided.with_additions(additions.get(&provided.id())))
            .collect()
    }

    /// What a new task's form offers to tick, read from here as it draws.
    fn offered_to_forms(cx: &Context<Self>) -> dialogs::Offered {
        dialogs::Offered::from(&cx.entity(), |this: &Self, cx| {
            (
                this.offered_environments(cx),
                this.state.settings.presets.clone(),
            )
        })
    }

    /// The user's environments and those extensions offer, in the order
    /// the user put them: what the dialogs list to tick, and what an
    /// agent's are looked up in.
    fn offered_environments(&self, cx: &App) -> Vec<state::EnvPresetRecord> {
        let mut offered = self.state.settings.env_presets.clone();
        offered.extend(self.provided_environments(cx));
        state::sort_by_environment_order(
            &mut offered,
            &self.state.settings.environment_order,
            |environment| &environment.id,
        );
        offered
    }

    /// The extension tabs `agent` has now, with their labels.
    fn extension_tabs<'a>(
        &'a self,
        agent: &'a AgentId,
        cx: &'a App,
    ) -> impl Iterator<Item = (&'a AgentTabKind, TabLabel)> + 'a {
        self.extension_tab_kinds
            .iter()
            .filter_map(move |kind| Some((kind, (kind.label)(agent, cx)?)))
    }

    /// The ids of `agent`'s tabs after its own, shells and extension tabs,
    /// in the order they are shown when no drag is in flight.
    fn tab_order(&self, agent: &AgentRecord, cx: &App) -> Vec<String> {
        let present: Vec<String> = agent
            .terminals
            .iter()
            .map(|tab| tab.id.clone())
            .chain(
                self.extension_tabs(&agent.id, cx)
                    .map(|(kind, _)| format!("{EXTENSION_TAB_PREFIX}{}", kind.id)),
            )
            .collect();
        state::arrange_tabs(&agent.tab_order, &present)
    }

    /// The view of the extension tab `kind`, if `agent` has that tab and it
    /// has been opened.
    fn extension_view(&self, agent: &AgentId, kind: &str, cx: &App) -> Option<gpui::AnyView> {
        self.extension_tabs(agent, cx)
            .find(|(tab, _)| tab.id.as_ref() == kind)?;
        self.extension_views
            .get(&(agent.clone(), SharedString::from(kind.to_string())))
            .map(|tab| tab.view.clone())
    }

    /// Where the keyboard goes while `agent_id`'s active tab is shown: its
    /// terminal, or the focus an extension's tab, or opened tab, asked for.
    fn active_focus(&self, agent_id: &AgentId, cx: &App) -> Option<gpui::FocusHandle> {
        if let Some(view) = self.active_terminal(agent_id, cx) {
            return Some(view.focus_handle(cx));
        }
        let active = &self.active_tab(agent_id, cx);
        if let Some(opened) = self.opened_tab(agent_id, active) {
            return opened.focus.clone();
        }
        let kind = active.strip_prefix(EXTENSION_TAB_PREFIX)?;
        self.extension_tabs(agent_id, cx)
            .find(|(tab, _)| tab.id.as_ref() == kind)?;
        self.extension_views
            .get(&(agent_id.clone(), SharedString::from(kind.to_string())))?
            .focus
            .clone()
    }

    /// Everything `agent_id` has on screen that can be searched: each pane's
    /// shown tab, the one holding the keyboard first. With panes the active tab
    /// is only one of what is on screen — a file open in the right pane stays
    /// there while the user works in the left — so the app's search shortcut
    /// cannot stop at the active tab and call it nothing.
    fn searches_on_screen(
        &self,
        agent_id: &AgentId,
        cx: &App,
    ) -> Vec<(extension::TabSearch, Option<gpui::FocusHandle>)> {
        let Some(record) = self.state.agent(agent_id) else {
            return Vec::new();
        };
        let active = self.active_tab(agent_id, cx);
        let mut shown: Vec<String> = (self.panes(record, cx).tabs().iter())
            .filter_map(|tabs| self.pane_tab(agent_id, tabs))
            .collect();
        // A stable sort that keeps the keyboard's tab in front, and the rest
        // in pane order.
        shown.sort_by_key(|tab| tab != &active);
        shown.dedup();
        shown
            .into_iter()
            .filter_map(|tab| {
                let (search, focus) = match self.opened_tab(agent_id, &tab) {
                    Some(opened) => (opened.search.clone(), opened.focus.clone()),
                    None => {
                        let kind = tab.strip_prefix(EXTENSION_TAB_PREFIX)?;
                        let view = self
                            .extension_views
                            .get(&(agent_id.clone(), SharedString::from(kind.to_string())))?;
                        (view.search.clone(), view.focus.clone())
                    }
                };
                // A tab with nothing to search — an image — and a terminal, which
                // is not an opened tab at all, are left out.
                Some((search?, focus))
            })
            .collect()
    }

    /// Show `agent` with its extension tab `kind`, opening the tab's view
    /// the first time. Nothing happens for an agent that is gone or does
    /// not have the tab.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the review extension is its first user")
    )]
    pub(crate) fn select_tab(
        &mut self,
        agent: &AgentId,
        tab: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_agent(agent, cx)
            || self
                .extension_tabs(agent, cx)
                .all(|(kind, _)| kind.id.as_ref() != tab)
        {
            return;
        }
        if self.selected.as_ref() != Some(agent) {
            self.select_agent(agent, window, cx);
        }
        self.show_tab(
            agent.clone(),
            format!("{EXTENSION_TAB_PREFIX}{tab}"),
            window,
            cx,
        );
    }

    /// Open the extension tab `kind`'s view for `agent` if it has none.
    fn open_extension_view(
        &mut self,
        agent: &AgentId,
        kind: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = (agent.clone(), SharedString::from(kind.to_string()));
        if self.extension_views.contains_key(&key) {
            return;
        }
        let Some(tab) = self
            .extension_tab_kinds
            .iter()
            .find(|tab| tab.id.as_ref() == kind)
        else {
            return;
        };
        let view = (tab.open)(agent, window, cx);
        self.extension_views.insert(key, view);
    }

    /// See [`crate::extension::Host::open_tab`].
    pub(crate) fn open_tab(
        &mut self,
        agent: &AgentId,
        title: SharedString,
        view: extension::TabView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        if !self.has_agent(agent, cx) {
            return None;
        }
        let id = format!("{OPENED_TAB_PREFIX}{}", uuid::Uuid::new_v4());
        let beside = self.active_tab(agent, cx);
        self.join_pane(agent, &id, &beside);
        self.opened_tabs
            .entry(agent.clone())
            .or_default()
            .push(OpenedTab {
                id: id.clone(),
                title,
                _watch: Self::watch_edits(view.edits.as_ref(), cx),
                edits: view.edits,
                search: view.search,
                view: view.view,
                focus: view.focus,
                unseen: true,
            });
        self.reveal_opened_tab(agent, &id, window, cx);
        Some(id)
    }

    /// See [`crate::extension::Host::open_file`].
    pub(crate) fn open_file(
        &mut self,
        agent: &AgentId,
        path: String,
        done: extension::OpenDone,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let opened = match (self.file_opener.clone(), self.agent(agent, cx)) {
            (None, _) => Err("files cannot be opened: harmonium was built without file_view"),
            (_, None) => Err("the agent is gone"),
            (Some(opener), Some(info)) => Ok((opener, info)),
        };
        match opened {
            // After this update: the opener reaches back through the Host.
            Ok((opener, info)) => {
                window.defer(cx, move |window, cx| opener(&info, path, done, window, cx))
            }
            Err(error) => cx.defer(move |cx| done(Err(error.into()), cx)),
        }
    }

    /// See [`crate::extension::Host::opens_files`].
    pub(crate) fn opens_files(&self) -> bool {
        self.file_opener.is_some()
    }

    /// See [`crate::extension::Host::replace_tab`].
    pub(crate) fn replace_tab(
        &mut self,
        agent: &AgentId,
        tab: &str,
        title: SharedString,
        view: extension::TabView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(opened) = self
            .opened_tabs
            .get_mut(agent)
            .and_then(|tabs| tabs.iter_mut().find(|opened| opened.id == tab))
        else {
            return false;
        };
        opened.title = title;
        opened._watch = Self::watch_edits(view.edits.as_ref(), cx);
        opened.edits = view.edits;
        opened.search = view.search;
        opened.view = view.view;
        opened.focus = view.focus;
        opened.unseen = true;
        self.reveal_opened_tab(agent, tab, window, cx);
        true
    }

    /// Make the opened tab `tab` the one `agent` shows: now, if the agent is
    /// selected, otherwise once the user comes to it, without taking them
    /// away from the agent they are looking at.
    fn reveal_opened_tab(
        &mut self,
        agent: &AgentId,
        tab: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected.as_ref() == Some(agent) {
            self.show_tab(agent.clone(), tab.to_string(), window, cx);
        } else {
            self.set_active_tab(agent, tab.to_string());
            cx.notify();
        }
    }

    /// Whether any tab opened for `agent` has something the user has not
    /// seen.
    fn has_unseen_tab(&self, agent: &AgentId) -> bool {
        self.opened_tabs
            .get(agent)
            .is_some_and(|tabs| tabs.iter().any(|opened| opened.unseen))
    }

    /// The user has `agent`'s tab `tab` on screen now.
    fn mark_tab_seen(&mut self, agent: &AgentId, tab: &str) {
        if let Some(opened) = self
            .opened_tabs
            .get_mut(agent)
            .and_then(|tabs| tabs.iter_mut().find(|opened| opened.id == tab))
        {
            opened.unseen = false;
        }
    }

    /// The opened tab `tab` of `agent`'s, if it is still open.
    fn opened_tab(&self, agent: &str, tab: &str) -> Option<&OpenedTab> {
        self.opened_tabs
            .get(agent)?
            .iter()
            .find(|opened| opened.id == tab)
    }

    /// Redraw whenever `edits` come or go, so the tab's mark follows them.
    /// Not on every change: the view changes with every key typed into it.
    fn watch_edits(
        edits: Option<&extension::TabEdits>,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Subscription> {
        let edits = edits?.clone();
        let workspace = cx.entity().downgrade();
        let shown = std::cell::Cell::new(edits.unsaved(cx));
        let watched = edits.clone();
        Some(edits.observe(
            move |cx| {
                let unsaved = watched.unsaved(cx);
                if shown.replace(unsaved) != unsaved {
                    workspace.update(cx, |_, cx| cx.notify()).ok();
                }
            },
            cx,
        ))
    }

    /// The tab's ×: closed at once, unless its view has unsaved edits,
    /// which the user is asked to save first.
    fn ask_close_opened_tab(
        &mut self,
        agent: &AgentId,
        tab: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let opened = self
            .opened_tabs
            .get(agent)
            .and_then(|tabs| tabs.iter().find(|opened| opened.id == tab));
        let Some((title, edits)) = opened.and_then(|opened| {
            let edits = opened.edits.clone().filter(|edits| edits.unsaved(cx))?;
            Some((opened.title.clone(), edits))
        }) else {
            return self.close_opened_tab(agent, tab, cx);
        };
        let (agent, tab) = (agent.clone(), tab.to_string());
        dialogs::confirm_or(
            format!("Save your changes to {title}?"),
            Some("They are lost if you close it without saving.".into()),
            "Save",
            "Don't save",
            move |this: &mut Self, answer, window, cx| {
                if answer.alternative {
                    this.close_opened_tab(&agent, &tab, cx);
                } else if answer.confirmed {
                    let workspace = cx.entity().downgrade();
                    let (agent, tab) = (agent.clone(), tab.clone());
                    // Closed once saved; left open, saying why, if not.
                    edits.save(
                        // Deferred: a save may answer at once, from inside
                        // this update.
                        Box::new(move |saved, cx| {
                            if saved {
                                cx.defer(move |cx| {
                                    workspace
                                        .update(cx, |this, cx| {
                                            this.close_opened_tab(&agent, &tab, cx)
                                        })
                                        .ok();
                                });
                            }
                        }),
                        window,
                        cx,
                    );
                }
            },
            window,
            cx,
        );
    }

    fn close_opened_tab(&mut self, agent: &AgentId, tab: &str, cx: &mut Context<Self>) {
        self.forget_tab(agent, tab, cx);
        if let Some(tabs) = self.opened_tabs.get_mut(agent) {
            tabs.retain(|opened| opened.id != tab);
            if tabs.is_empty() {
                self.opened_tabs.remove(agent);
            }
        }
        cx.notify();
    }

    /// What extensions add to the form `form` describes.
    fn form_sections(
        &self,
        form: &extension::AgentForm,
        window: &mut Window,
        cx: &mut App,
    ) -> Vec<extension::FormSection> {
        self.extensions
            .iter()
            .filter_map(|extension| extension.agent_form_section(form, window, cx))
            .collect()
    }

    /// Hand the agent to what extensions' sections of its form save, after
    /// this update: they may use the [`Host`].
    fn save_sections(
        saves: Vec<std::rc::Rc<dyn Fn(&AgentId, &mut App)>>,
        agent: &AgentId,
        cx: &mut App,
    ) {
        if saves.is_empty() {
            return;
        }
        let agent = agent.clone();
        cx.defer(move |cx| {
            for save in saves {
                save(&agent, cx);
            }
        });
    }

    pub(crate) fn extension_row(&self, agent: &AgentId, cx: &App) -> RowDecoration {
        let mut row = RowDecoration::default();
        for extension in &self.extensions {
            let more = extension.agent_row(agent, cx);
            row.subtitle = row.subtitle.or(more.subtitle);
            row.attention |= more.attention;
        }
        row.attention |= self.has_unseen_tab(agent);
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
        self.store_activity(agent, activity, cx);
    }

    /// The one place the activity map changes, so every change is told.
    fn store_activity(&mut self, agent: &str, activity: Option<Activity>, cx: &mut Context<Self>) {
        let before = match activity {
            Some(activity) => self.activities.insert(agent.to_string(), activity),
            None => self.activities.remove(agent),
        };
        if before != activity {
            let turn_finished = activity == Some(Activity::Done)
                && matches!(before, Some(Activity::Working | Activity::Waiting));
            if turn_finished && self.state.settings.raise_project_on_turn_finish {
                self.raise_project_of(agent, cx);
            }
            cx.emit(WorkspaceEvent::ActivityChanged {
                agent: agent.to_string(),
                activity,
            });
            cx.notify();
        }
    }

    /// Move the project holding `agent` to the top of the sidebar.
    fn raise_project_of(&mut self, agent: &str, cx: &mut Context<Self>) {
        let Some(index) = self
            .state
            .projects
            .iter()
            .position(|project| project.agents.iter().any(|record| record.id == agent))
        else {
            return;
        };
        if index != 0 {
            self.move_project(index, 0, cx);
        }
    }

    fn session_running(&self, id: &str, cx: &App) -> bool {
        self.terminals
            .get(id)
            .is_some_and(|view| !view.read(cx).terminal.read(cx).exited)
    }

    pub(crate) fn agents(&self, cx: &App) -> Vec<AgentInfo> {
        self.state
            .projects
            .iter()
            .flat_map(|project| project.agents.iter().map(move |agent| (project, agent)))
            .map(|(project, agent)| self.info_of(project, agent, cx))
            .collect()
    }

    /// One agent as [`Self::agents`] reports it, if it is still there.
    pub(crate) fn agent(&self, agent: &AgentId, cx: &App) -> Option<AgentInfo> {
        let project = self.state.project_for_agent(agent)?;
        let record = project.agents.iter().find(|record| &record.id == agent)?;
        Some(self.info_of(project, record, cx))
    }

    fn info_of(&self, project: &ProjectRecord, agent: &AgentRecord, cx: &App) -> AgentInfo {
        AgentInfo {
            id: agent.id.clone(),
            name: agent.name.clone(),
            project: project.name.clone(),
            project_path: project.path.clone(),
            group: project.group_of(agent).map(str::to_string),
            branch: agent.branch.clone(),
            workdir: agent.workdir.clone(),
            preset: agent.preset.clone(),
            // One whose preset has gone has no command to report; it will
            // not start until it is given one.
            command: agent
                .launch(&self.state.settings.presets)
                .map(|launch| launch.start)
                .unwrap_or_default(),
            env: agent.env.clone(),
            env_presets: agent.env_presets.clone(),
            running: self.session_running(&agent.id, cx),
            activity: self.activities.get(&agent.id).copied(),
        }
    }

    /// Asks git for each project's default branch, so not for every frame.
    pub(crate) fn projects(&self, _cx: &App) -> Vec<ProjectInfo> {
        self.state
            .projects
            .iter()
            .map(|project| ProjectInfo {
                name: project.name.clone(),
                path: project.path.clone(),
                default_branch: git::default_branch(&project.path),
                agent_count: project.agents.len(),
                groups: project
                    .groups
                    .iter()
                    .map(|group| group.id.clone())
                    .collect(),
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
        let dialog = self.new_task_form(
            request.project_path.clone(),
            None,
            Placement::Card,
            window,
            cx,
        );
        dialog.update(cx, |dialog, cx| dialog.prefill(&request, window, cx));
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
                            cx.defer(move |cx| done(outcome, cx));
                        }
                    })),
                    window,
                    cx,
                ),
                NewAgentEvent::Cancel => {
                    if let Some(done) = done.borrow_mut().take() {
                        cx.defer(move |cx| done(SpawnOutcome::Cancelled, cx));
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
        let Some(terminal) = self
            .terminals
            .get(id)
            .map(|view| view.read(cx).terminal.clone())
        else {
            return;
        };
        let Some(PendingAnswers { launched, answers }) = self.auto_answers.get_mut(id) else {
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
        self.history_task = Some(cx.spawn(async move |this, cx| loop {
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
    fn agent_env(&self, record: &AgentRecord, cx: &App) -> state::EnvChain {
        let own = record
            .launch(&self.state.settings.presets)
            .map(|launch| launch.env)
            .unwrap_or_default();
        self.environment_with(&record.env_presets, &own, cx)
    }

    /// The environments `ticked`, the user's and extensions' alike, in the
    /// order they are offered, with `own` laid over them.
    fn environment_with(
        &self,
        ticked: &[state::EnvId],
        own: &state::EnvChain,
        cx: &App,
    ) -> state::EnvChain {
        let offered = self.offered_environments(cx);
        let ordered: Vec<state::EnvId> = offered
            .iter()
            .map(|preset| preset.id.clone())
            .filter(|id| ticked.contains(id))
            .collect();
        let mut chain = state::resolve_env_presets(&ordered, &offered);
        chain.extend(own.iter().cloned());
        chain
    }

    /// What starting `id` needs from state, read now so that resolving it
    /// and running its setups can happen off the UI thread. `command` is
    /// what to run — `None` resolves the environment alone, for its shell
    /// tabs — and `extra_args` go after it.
    ///
    /// Read from state at every start, so resume and lazy restore see what
    /// the first spawn saw — the owning project's path included, which the
    /// agent record doesn't store — and an edited preset or environment
    /// reaches the agent on its next start.
    fn launch_plan(
        &self,
        id: &str,
        command: Option<&str>,
        extra_args: Vec<String>,
        cx: &App,
    ) -> Option<launch::LaunchPlan> {
        let project = self.state.project_for_agent(id)?;
        let record = project.agents.iter().find(|agent| agent.id == id)?;
        let task = launch::task_env(
            Some(&record.id),
            &project.name,
            &project.path,
            &record.workdir,
            record.branch.as_deref(),
        );
        // Test/debug override: replaces the preset command entirely. Scoped
        // to agent sessions so it can't hijack shell tabs.
        let command = command.map(|command| {
            std::env::var("HARMONIUM_AGENT_BIN").unwrap_or_else(|_| command.to_string())
        });
        let preset_setup = record
            .launch(&self.state.settings.presets)
            .ok()
            .and_then(|launch| {
                let preset = record.preset.as_ref().and_then(|id| {
                    let presets = &self.state.settings.presets;
                    presets.iter().find(|preset| preset.id == *id)
                });
                let from = match preset {
                    Some(preset) => format!("preset `{}`", preset.name),
                    None => format!("agent `{}`", record.name),
                };
                state::PresetSetup::new(from, &launch.setup)
            });
        Some(launch::LaunchPlan {
            task,
            chain: self.agent_env(record, cx),
            setups: state::resolve_env_setups(&record.env_presets, &self.offered_environments(cx)),
            preset_setup,
            workdir: record.workdir.clone(),
            command,
            extra_args,
        })
    }

    /// What this agent would start, as a dialog over the one that asked.
    ///
    /// Resolved by the same [`Self::launch_plan`] a start goes through, so
    /// what is shown is what would run, not a second rendering of it that
    /// could drift. The setup scripts are listed, never run.
    ///
    /// Resolving runs any `$(…)` in an environment value, exactly as a start
    /// does: a value that asks a password manager will ask it, and the
    /// secret it returns is then displayed. Opening this panel is a
    /// deliberate act with that consequence — see [`launch::ResolvedLaunch`]
    /// — which is why nothing opens it but the button. It is resolved off
    /// the UI thread, and the panel opens once it is.
    fn show_resolved(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.state.agent(id).map(|record| record.name.clone()) else {
            return;
        };
        let Some((plan, problem)) = self.resolved_launch_plan(id, cx) else {
            return;
        };
        cx.spawn_in(window, async move |this, cx| {
            let launch = cx
                .background_spawn(async move { plan.describe(problem) })
                .await;
            this.update_in(cx, |_, window, cx| {
                let dialog = cx.new(|cx| dialogs::ResolvedDialog::new(name, launch, cx));
                cx.subscribe_in(&dialog, window, |this, _, event, window, cx| match event {
                    dialogs::ConfirmEvent::Confirm | dialogs::ConfirmEvent::Cancel => {
                        this.close_dialog(window, cx)
                    }
                })
                .detach();
                dialogs::present(dialog, dialogs::AGENT_WIDTH, window, cx);
            })
            .ok();
        })
        .detach();
    }

    /// The plan the resolved panel describes: the command the *next* start
    /// uses. A session that has run before resumes, which is every saved
    /// agent and the common case for this panel; a first spawn also appends
    /// the task, which cannot be known here and is the one difference the
    /// heading names. With the preset gone, the environment alone, and why.
    fn resolved_launch_plan(
        &self,
        id: &str,
        cx: &App,
    ) -> Option<(launch::LaunchPlan, Option<String>)> {
        let record = self.state.agent(id)?;
        let (command, problem) = match record.launch(&self.state.settings.presets) {
            Ok(launch) => (Some(launch.resume), None),
            Err(problem) => (None, Some(problem)),
        };
        Some((
            self.launch_plan(id, command.as_deref(), Vec::new(), cx)?,
            problem,
        ))
    }

    /// Start an agent's session — `command` and `extra_args` — and the shell
    /// tabs in `tabs`, `(tab id, directory)`, once its environment is
    /// resolved and its setups have run, off the UI thread. With no
    /// `command`, only the environment is resolved, for the tabs.
    ///
    /// The process environment it resolves to, with what the setups exported,
    /// is kept for the agent's shell tabs, which get the session's environment
    /// without resolving it — and running its `$(…)` and setups — once more.
    fn start_agent(
        &mut self,
        id: &str,
        command: Option<String>,
        extra_args: Vec<String>,
        tabs: Vec<(String, PathBuf)>,
        cx: &mut Context<Self>,
    ) {
        let starting = command.is_some();
        if starting && !self.starting.insert(id.to_string()) {
            // Already on its way up: a second start would race the first.
            return;
        }
        let Some(plan) = self.launch_plan(id, command.as_deref(), extra_args, cx) else {
            self.starting.remove(id);
            return;
        };
        let auto_answers = if starting {
            self.launch_extensions(id, cx)
        } else {
            Vec::new()
        };
        let id = id.to_string();
        cx.spawn(async move |this, cx| {
            let (prepared, setup) = cx
                .background_spawn(async move {
                    let mut prepared = plan.resolve();
                    let setup = if starting {
                        plan.run_setups(&mut prepared.env)
                    } else {
                        Ok(())
                    };
                    (prepared, setup)
                })
                .await;
            this.update(cx, |this, cx| {
                this.finish_start(&id, starting, prepared, setup, auto_answers, tabs, cx)
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Tell the extensions a session is being launched, and collect the
    /// prompts they want answered on its way up.
    fn launch_extensions(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
    ) -> Vec<extension::AutoAnswer> {
        // Whatever the last session was doing, this one has not started on.
        self.store_activity(id, None, cx);
        let Some(agent) = self.agent(&id.to_string(), cx) else {
            return Vec::new();
        };
        self.extensions
            .iter()
            .flat_map(|extension| extension.launch(&agent, cx).auto_answers)
            .collect()
    }

    /// The second half of [`Self::start_agent`], back on the UI thread.
    #[allow(clippy::too_many_arguments)]
    fn finish_start(
        &mut self,
        id: &str,
        starting: bool,
        prepared: launch::Prepared,
        setup: Result<(), String>,
        auto_answers: Vec<extension::AutoAnswer>,
        tabs: Vec<(String, PathBuf)>,
        cx: &mut Context<Self>,
    ) {
        // Torn down while it was being prepared.
        if self.state.agent(id).is_none() || (starting && !self.starting.remove(id)) {
            return;
        }
        let Some(workdir) = self.state.agent(id).map(|record| record.workdir.clone()) else {
            return;
        };
        self.agent_envs.insert(id.to_string(), prepared.env.clone());
        if starting {
            let started = match (setup, Spawn::new(prepared.argv, prepared.env.clone())) {
                (Err(error), _) => Err(error),
                // An empty command would run the task as one.
                (Ok(()), None) => Err("Empty agent command".to_string()),
                (Ok(()), Some(spawn)) => {
                    self.start_terminal(
                        id,
                        launch::replaying_scrollback(id, spawn),
                        workdir,
                        false,
                        cx,
                    );
                    Ok(())
                }
            };
            match started {
                Ok(()) if self.terminals.contains_key(id) && !auto_answers.is_empty() => {
                    let launched = std::time::Instant::now();
                    let pending = PendingAnswers {
                        launched,
                        answers: auto_answers,
                    };
                    self.auto_answers.insert(id.to_string(), pending);
                }
                Ok(()) => {
                    self.auto_answers.remove(id);
                }
                Err(error) => self.show_error(error, cx),
            }
            if !self.terminals.contains_key(id) {
                // Without the snapshot of the session it replaced dropped,
                // the "No live session / Resume" pane would be unreachable
                // for a retry.
                self.outgoing_terminals.remove(id);
            }
        }
        for (tab, directory) in tabs {
            // Guard against restoring a tab that was just spawned by hand.
            if !self.terminals.contains_key(&tab) {
                self.start_shell_tab(&tab, &directory, prepared.env.clone(), cx);
            }
        }
        cx.notify();
    }

    /// Respawn the live processes for a saved agent: the agent session with
    /// its resume command, plus one shell per saved tab replaying that tab's
    /// history. Done lazily on first selection rather than for every saved
    /// agent at startup, which would mean dozens of PTYs before the first
    /// frame. A no-op once the agent has been restored this session.
    fn restore_agent(&mut self, id: &AgentId, cx: &mut Context<Self>) {
        if self.restored.contains(id) {
            return;
        }
        let Some(record) = self.state.agent(id).cloned() else {
            return;
        };
        self.restored.insert(id.clone());
        let command = if self.terminals.contains_key(id) {
            None
        } else {
            match record.launch(&self.state.settings.presets) {
                Ok(launch) => Some(launch.resume),
                Err(message) => {
                    self.show_error(message, cx);
                    None
                }
            }
        };
        let tabs = record
            .terminals
            .iter()
            .map(|tab| {
                // Back where the shell was left, as long as that is still a
                // directory — a worktree removed since, or a path inside
                // one, falls back to the agent's own workdir rather than
                // failing to spawn.
                let directory = tab
                    .cwd
                    .clone()
                    .filter(|cwd| cwd.is_dir())
                    .unwrap_or_else(|| record.workdir.clone());
                (tab.id.clone(), directory)
            })
            .collect();
        self.start_agent(id, command, Vec::new(), tabs, cx);
        if !self.has_shown_tab(id) {
            self.set_active_tab(id, id.clone());
        }
    }

    /// Spawn a shell tab, replaying any saved history file into the PTY first.
    /// Shell tabs get the same environment as the agent — the `HARMONIUM_TASK_*`
    /// variables and the text values of its environment, since a shell
    /// sitting in the agent's workdir wants the same mounts, paths and
    /// settings.
    fn start_shell_tab(
        &mut self,
        id: &str,
        workdir: &Path,
        task_env: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        let spawn = launch::shell_tab(id, task_env);
        self.start_terminal(id, spawn, workdir.to_path_buf(), true, cx);
    }

    fn set_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        let new_size =
            (theme::base_font_size(cx) + delta).clamp(theme::MIN_FONT_SIZE, theme::MAX_FONT_SIZE);
        cx.set_global(theme::FontSettings { base: new_size });
        // The corner radius the library's widgets round by is a fraction of
        // the rem resolved to pixels, so it has to be re-resolved whenever
        // the rem moves.
        theme::sync_component_theme(cx);
        self.state.settings.font_size = new_size;
        self.persist(cx);
        // Terminals re-measure their cell size on next paint; wake them up.
        self.redraw_terminals(cx);
        cx.notify();
    }

    /// Wake every terminal view: they measure their cells on paint, so a
    /// change to the font or the theme reaches them only when they redraw.
    fn redraw_terminals(&self, cx: &mut Context<Self>) {
        for view in self.terminals.values() {
            view.update(cx, |_, cx| cx.notify());
        }
    }

    fn set_theme(&mut self, mode: theme::ThemeMode, cx: &mut Context<Self>) {
        theme::set_mode(mode, cx);
        self.state.settings.theme = mode;
        self.persist(cx);
        self.redraw_terminals(cx);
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
                self.status = Some(Status {
                    message,
                    level: log::Level::Error,
                });
                cx.notify();
            }
            Err(error) => self.show_error(format!("Failed to save state: {error}"), cx),
        }
    }

    /// Take the status line down. The message is in the log either way —
    /// `show_error` writes it there — so dismissing loses nothing.
    fn dismiss_status(&mut self, cx: &mut Context<Self>) {
        self.status = None;
        cx.notify();
    }

    /// Put `message` in the status line, and in the log, where it stays
    /// after the line is dismissed.
    fn show_error(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message = message.into();
        log::error(message.clone());
        self.status = Some(Status {
            message,
            level: log::Level::Error,
        });
        cx.notify();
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
                        this.show_error(format!("File picker failed: {error}"), cx);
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
            self.show_error(format!("Not a directory: {}", path.display()), cx);
            return;
        }
        if !git::is_git_repo(&path) {
            self.show_error(format!("Not a git repository: {}", path.display()), cx);
            return;
        }
        if self.state.projects.iter().any(|p| p.path == path) {
            self.show_error("Project already added", cx);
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
            self.show_error(
                format!(
                    "{name}: still has {tasks} task{} — remove {} first",
                    if tasks == 1 { "" } else { "s" },
                    if tasks == 1 { "it" } else { "them" }
                ),
                cx,
            );
            return;
        }
        // An inline edit is positional for groups: the indices behind this
        // project have just shifted out from under it.
        self.inline_edit = None;
        let project = self.state.projects.remove(index);
        let orphaned: Vec<u64> = self
            .drafts
            .iter()
            .filter(|draft| draft.project_path(cx) == project.path)
            .map(|draft| draft.id)
            .collect();
        for id in orphaned {
            self.drafts.retain(|draft| draft.id != id);
            if self.shown_draft == Some(id) {
                self.shown_draft = None;
            }
        }
        for agent in &project.agents {
            self.teardown_agent(agent, cx);
        }
        self.persist(cx);
        cx.emit(WorkspaceEvent::ProjectRemoved { path: project.path });
        cx.notify();
    }

    // ---- Agents ----

    // ---- Settings ----

    fn open_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<SettingsView> {
        if let Some(open) = self.settings_view.clone() {
            return open;
        }
        let sections: Vec<SettingsSection> = self
            .extensions
            .iter()
            .filter_map(|extension| extension.settings_section(window, cx))
            .collect();
        let (views, saves): (Vec<_>, Vec<_>) = sections
            .into_iter()
            .map(|section| ((section.title, section.view), section.save))
            .unzip();
        let saves = std::cell::RefCell::new(saves);
        let provided = self.extension_environments(cx);
        let dialog = cx.new(|cx| {
            let mut dialog = SettingsView::new(&self.state.settings, window, cx);
            dialog.extra_sections = views;
            dialog.show_provided_environments(
                &provided,
                &self.state.settings.env_additions,
                window,
                cx,
            );
            dialog
        });
        cx.subscribe_in(
            &dialog,
            window,
            move |this, dialog, event, window, cx| match event {
                SettingsEvent::Save => {
                    for save in saves.borrow_mut().drain(..) {
                        save(cx);
                    }
                    let values = dialog.read(cx).values(cx);
                    this.save_settings(values, window, cx);
                }
                SettingsEvent::Cancel => this.close_settings(window, cx),
                // Font size and theme apply immediately, not on save: the state
                // they change is the workspace's (and the theme globals'), which
                // is why the dialog only asks for the change.
                SettingsEvent::AdjustFontSize(delta) => this.set_font_size(*delta, cx),
                SettingsEvent::SetTheme(mode) => this.set_theme(*mode, cx),
            },
        )
        .detach();
        // The view replaces the terminal on screen, so it has to take the
        // keyboard too: otherwise typing goes into a PTY nobody can see.
        let focus = dialog.read(cx).first_focus(cx);
        self.settings_view = Some(dialog.clone());
        window.focus(&focus, cx);
        cx.notify();
        // Handed back for the focus test; every in-app caller drops it.
        dialog
    }

    /// Leave the settings for what was on screen before them.
    fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_view = None;
        self.focus_active_terminal(window, cx);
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
    /// With no terminal to go to, the workspace itself takes the keyboard,
    /// so that its shortcuts still reach it.
    fn focus_active_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The settings and a draft are what the window shows instead of a
        // terminal, so the keyboard goes back to them.
        if let Some(settings) = &self.settings_view {
            let focus = settings.read(cx).first_focus(cx);
            window.focus(&focus, cx);
            return;
        }
        if let Some(focus) = self
            .shown_draft()
            .map(|draft| draft.form.read(cx).first_focus(cx))
        {
            window.focus(&focus, cx);
            return;
        }
        let focus = self
            .selected
            .clone()
            .and_then(|id| self.active_focus(&id, cx));
        window.focus(&focus.unwrap_or_else(|| self.focus_handle.clone()), cx);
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
            environment_order,
            planner_preset,
            planner_env_presets,
            default_preset,
            raise_project_on_turn_finish,
        } = values;
        // Agents follow presets by id, so a renamed one keeps its agents. A
        // removed one does not hand them to anything: they keep its id and
        // refuse to start, saying so, until they are given another — not
        // quietly run a different command than yesterday.
        self.state.settings.presets = presets;
        for (id, additions) in env_additions {
            match additions {
                Some(additions) => self.state.settings.env_additions.insert(id, additions),
                None => self.state.settings.env_additions.remove(&id),
            };
        }
        // Agents hold environments by id as well: one that is gone has to
        // stop being referenced rather than silently resolving to nothing
        // on the next start.
        let provided: Vec<state::EnvId> = self
            .provided_environments(cx)
            .into_iter()
            .map(|provided| provided.id)
            .collect();
        let exists = |id: &state::EnvId| {
            env_presets.iter().any(|preset| preset.id == *id) || provided.contains(id)
        };
        for agent in self.state.agents_mut() {
            agent.env_presets.retain(exists);
        }
        for preset in &mut self.state.settings.presets {
            preset.env_presets.retain(exists);
        }
        let mut planner_env_presets = planner_env_presets;
        planner_env_presets.retain(exists);
        self.state.settings.planner_env_presets = planner_env_presets;
        self.state.settings.env_presets = env_presets;
        self.state.settings.environment_order = environment_order;
        self.state.settings.planner_preset = planner_preset;
        self.state.settings.default_preset = default_preset;
        self.state.settings.planner_command = planner_command;
        self.state.settings.planner_model = planner_model;
        self.state.settings.terminal_font = terminal_font;
        self.state.settings.ui_font = ui_font;
        self.state.settings.raise_project_on_turn_finish = raise_project_on_turn_finish;
        self.apply_fonts(cx);
        self.close_settings(window, cx);
        self.persist(cx);
        cx.notify();
    }

    /// The preset `project_path`'s last task was spawned with.
    fn last_spawned_preset(&self, project_path: &Path) -> Option<state::PresetId> {
        let project = self
            .state
            .projects
            .iter()
            .find(|p| p.path == project_path)?;
        project.last_spawned_preset.clone()
    }

    /// Push the configured font families into the theme and wake every
    /// terminal so it re-measures its cell size, like a font-size change.
    fn apply_fonts(&mut self, cx: &mut Context<Self>) {
        theme::set_fonts(
            &self.state.settings.ui_font,
            &self.state.settings.terminal_font,
        );
        self.redraw_terminals(cx);
    }

    /// Plan and spawn what the form describes. `done` is for a form that
    /// isn't the modal dialog: it hears of the spawn instead of the dialog
    /// being closed.
    fn spawn_agent(
        &mut self,
        dialog: &Entity<NewAgentForm>,
        done: Option<SpawnDone>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if dialog.read(cx).planning {
            return;
        }
        let form = dialog.read(cx).form(cx);
        if form.task.is_empty() {
            return;
        }
        dialog.update(cx, |dialog, cx| dialog.set_planning(cx));
        // A preset never to be preselected is not remembered either: the
        // next task opens on the one used before it.
        let remembered = form.picked.clone().filter(|id| {
            self.state
                .settings
                .presets
                .iter()
                .any(|p| p.id == *id && !p.never_default)
        });
        if let Some(name) = remembered {
            let project = self
                .state
                .projects
                .iter_mut()
                .find(|p| p.path == form.project_path);
            if let Some(project) = project {
                project.last_spawned_preset = Some(name);
            }
        }
        self.persist(cx);
        cx.notify();

        let planner_settings = self.planner_settings(&form.project_path, cx);
        // Where the form is on screen, for a form that is not a draft: the
        // new agent is switched to only if the user is still there.
        let origin = self.shown_place(cx);
        // Weak: escape may close the dialog while the planner runs, and a
        // dead handle is how the completion learns the error has nowhere to
        // go but the status line.
        let dialog = dialog.downgrade();
        cx.spawn_in(window, async move |this, cx| {
            let repo_for_bg = form.project_path.clone();
            let task_for_bg = form.task.clone();
            let base = form.base_branch.clone();
            let (fetch, remote, workspace_mode) =
                (form.fetch, form.remote.clone(), form.workspace_mode);
            let (fast_forward, allow_behind) = (form.fast_forward, form.allow_behind);
            let result = cx
                .background_executor()
                .spawn(async move {
                    let planner_settings = planner_settings();
                    // Before the planner, not alongside it: the planner
                    // picks the base branch, and the whole point is that what
                    // it picks is compared against a current remote. A
                    // failure here stops the spawn rather than quietly
                    // measuring against a stale ref — the box exists for
                    // working offline.
                    if let Some(remote) = remote.as_deref().filter(|_| fetch) {
                        git::fetch_remote(&repo_for_bg, remote)?;
                    }
                    // Checked before the planner is paid for: a typo here
                    // is the user's to fix, not the LLM's to guess around.
                    if let Some(base) = &base {
                        git::base_start_point(&repo_for_bg, base)?;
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
                    let check = planner::BaseCheck {
                        remote: remote.as_deref(),
                        fast_forward,
                        allow_behind,
                    };
                    planner::resolve_workspace(&repo_for_bg, &plan, &task_for_bg, check)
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
                            Err((
                                format!(
                                    "`{}` is already working {place} — resume that task, or {advice}",
                                    existing.name
                                ),
                                false,
                            ))
                        }
                        None => Ok(workspace),
                    },
                    Err(spawn_error) => Err((
                        format!("{spawn_error:#}"),
                        spawn_error.downcast_ref::<planner::BaseBehind>().is_some(),
                    )),
                };
                match outcome {
                    Ok(workspace) => {
                        let still_there = match done {
                            None => this.draft_spawned(&dialog),
                            Some(_) => this.shown_place(cx) == origin,
                        };
                        let spawned = this.finish_spawn(form, workspace, still_there, window, cx);
                        if let (Some(done), Some(spawned)) = (done, spawned) {
                            done(spawned, cx);
                        }
                    }
                    Err((message, ignorable)) => {
                        // Keep the dialog open so the task text isn't lost;
                        // show the error inline for a retry.
                        match dialog.upgrade() {
                            Some(dialog) => {
                                log::error(message.clone());
                                dialog.update(cx, |dialog, cx| {
                                    dialog.fail(message, ignorable, cx)
                                });
                            }
                            None => this.show_error(message, cx),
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
    /// exists. Matched by id rather than index so reordering or editing the
    /// list around it doesn't silently repoint the planner at another agent.
    fn planner_preset(&self) -> Option<state::Resolved> {
        let id = self.state.settings.planner_preset.as_ref()?;
        let presets = &self.state.settings.presets;
        presets
            .iter()
            .find(|preset| preset.id == *id)
            // Flattened like a spawn's, so planning runs through the same
            // wrapper and environment the work will.
            .map(|preset| preset.resolved(presets))
    }

    /// How the planner runs for `repo`, as a function to call off the UI
    /// thread: building it reads state, calling it resolves the planner's
    /// environment, which runs bash and any `$(…)` in it.
    fn planner_settings(
        &self,
        repo: &Path,
        cx: &App,
    ) -> impl FnOnce() -> planner::PlannerSettings + Send + 'static {
        let model = self.state.settings.planner_model.clone();
        let command = self.state.settings.planner_command.clone();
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
        let task_vars = launch::planner_task_env(&name, repo);
        // The planner is a one-shot run of the same agent, so it runs with
        // the preset's environment the way an agent would: the user's
        // environments the preset extends — an extension's are for agents —
        // those ticked for the planner, and the preset's own over them.
        let preset = self.planner_preset().map(|preset| {
            let own = &self.state.settings.env_presets;
            let ticked: Vec<state::EnvId> = preset
                .env_presets
                .iter()
                .filter(|id| own.iter().any(|env| env.id == **id))
                .chain(&self.state.settings.planner_env_presets)
                .cloned()
                .collect();
            // What an extension itself has bash read sets up an agent's
            // session, so the planner goes without it even where its
            // environment is ticked.
            let agents_only: Vec<String> = self
                .extension_environments(cx)
                .iter()
                .flat_map(|provided| provided.agent_only.clone())
                .collect();
            let chain = state::chain_without(
                self.environment_with(&ticked, &preset.env, cx),
                &agents_only,
            );
            (preset, chain)
        });
        move || {
            let (preset_argv, env) = match preset {
                Some((preset, chain)) => {
                    let resolved = launch::resolve_env(&chain, &task_vars);
                    let mut vars = task_vars;
                    vars.extend(resolved.env());
                    // All of them, the task variables too: bash fills in
                    // what the command names from the planner's
                    // environment, and the arrays ahead of it.
                    (
                        launch::planner_argv(&resolved.prelude(), &preset, &model),
                        vars,
                    )
                }
                // A command of its own, or the default: still bash, so still
                // given the task variables to name.
                None => (Vec::new(), task_vars),
            };
            planner::PlannerSettings {
                command,
                preset_argv,
                env,
                model,
            }
        }
    }

    /// The agent already working in `workspace`, if any. One task per
    /// directory, the project's own checkout included: two agents editing the
    /// same files is the hazard, and it doesn't get safer just because the
    /// directory happens to be the repository root rather than a worktree.
    fn occupant_of(&self, workspace: &planner::Workspace) -> Option<&AgentRecord> {
        self.state
            .agents()
            .find(|agent| agent.workdir == workspace.workdir)
    }

    /// What the main pane shows: the agent selected and its tab, or `None`
    /// on a draft.
    fn shown_place(&self, cx: &App) -> Option<(AgentId, Option<String>)> {
        if self.shown_draft.is_some() {
            return None;
        }
        let agent = self.selected.clone()?;
        let tab = self
            .has_shown_tab(&agent)
            .then(|| self.active_tab(&agent, cx));
        Some((agent, tab))
    }

    /// Add the agent `form` describes in the place the planner found, and
    /// start it, switching to it if `show`. `None` when its project went
    /// away while planning.
    fn finish_spawn(
        &mut self,
        form: dialogs::SpawnForm,
        workspace: planner::Workspace,
        show: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<SpawnOutcome> {
        let dialogs::SpawnForm {
            agent: id,
            project_path,
            task,
            group,
            runs,
            env_presets,
            section_saves,
            ..
        } = form;
        // The form's sections were given this id; one already taken would
        // be a form spawned twice, which then gets a fresh one.
        let id = if self.state.agent(&id).is_some() {
            state::new_agent_id()
        } else {
            id
        };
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
            self.show_error("Project disappeared while planning", cx);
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
        cx.emit(WorkspaceEvent::AgentAdded { agent: id.clone() });
        // Spawned from a group header: land in that group, unless it was
        // renamed or deleted while the planner was running.
        if let Some(group) = group.filter(|id| project.group_index(id).is_some()) {
            if let Some(agent) = project.agents.last_mut() {
                agent.group = Some(group);
            }
            project.normalize_agent_order();
        }
        self.persist(cx);

        // Whatever the status line said came before this spawn.
        self.status = None;
        match launch {
            // The task goes after the prompt flag, if the CLI wants one.
            Ok(launch) => {
                self.start_agent(&id, Some(launch.with_task()), vec![task], Vec::new(), cx)
            }
            // The preset was removed while the planner ran. The agent is
            // there, with its worktree; it starts once it is given another.
            Err(message) => self.show_error(message, cx),
        }
        Self::save_sections(section_saves, &id, cx);
        // A brand-new agent has nothing saved to restore.
        self.restored.insert(id.clone());
        self.set_active_tab(&id, id.clone());
        if show {
            self.select_agent(&id, window, cx);
        }
        Some(SpawnOutcome::Spawned {
            agent: id,
            name: workspace.agent_name,
        })
    }

    /// The `+` in a tab bar, and its ctrl-shift-t binding: append a
    /// "Shell N" tab to an agent, in the pane tab `beside` is in, or the
    /// one with the keyboard. No-op for an unknown agent.
    fn add_next_shell_tab(
        &mut self,
        agent_id: AgentId,
        beside: Option<String>,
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
        let beside = beside.unwrap_or_else(|| self.active_tab(&agent_id, cx));
        self.add_terminal_tab(agent_id, format!("Shell {next}"), Some(beside), window, cx);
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
        self.add_next_shell_tab(agent_id, None, window, cx);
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
        // Nothing to search in without a live terminal on the tab that has the
        // keyboard. What the other panes show may search itself: the shortcut
        // goes to a tab the user is looking at, which answers for its own
        // text, in preference to complaining about a terminal that is not
        // there.
        if self
            .selected
            .as_ref()
            .and_then(|id| self.active_terminal(id, cx))
            .is_none()
        {
            let shown = self
                .selected
                .clone()
                .and_then(|id| self.searches_on_screen(&id, cx).into_iter().next());
            match shown {
                Some((search, focus)) => {
                    // The bar is in the tab, so the keyboard has to be too.
                    if let Some(focus) = focus {
                        window.focus(&focus, cx);
                    }
                    search.find(window, cx);
                }
                None => self.show_error("Nothing to search on screen", cx),
            }
            return;
        }
        // Reopening keeps the previous query and options; only the focus and
        // the stale result line are reset. The weak handle upgrades only
        // while the dialog layer still shows the dialog, so this can't
        // stack a second panel.
        if let Some(dialog) = self
            .search_dialog
            .as_ref()
            .and_then(|dialog| dialog.upgrade())
        {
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
        cx.subscribe_in(
            &dialog,
            window,
            |this, dialog, event, window, cx| match event {
                SearchEvent::Search { forward } => this.find_in_terminal(dialog, *forward, cx),
                SearchEvent::Close => this.close_dialog(window, cx),
            },
        )
        .detach();
        dialogs::present_focused(&dialog, dialogs::SEARCH_WIDTH, window, cx);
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
            .and_then(|id| self.active_terminal(&id, cx))
            .cloned()
        else {
            return;
        };
        let terminal = view.read(cx).terminal.clone();
        let outcome = terminal.update(cx, |terminal, cx| terminal.search(&query, options, cx));
        let message = match outcome {
            Ok(crate::terminal::SearchOutcome::Found { wrapped: true }) => Some(if forward {
                "Wrapped to the top".to_string()
            } else {
                "Wrapped to the bottom".to_string()
            }),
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
        beside: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(record) = self.state.agent(&agent_id).cloned() else {
            return;
        };
        let tab_id = uuid::Uuid::new_v4().to_string();
        match self.agent_envs.get(&agent_id) {
            Some(env) => {
                let env = env.clone();
                self.start_shell_tab(&tab_id, &record.workdir, env, cx);
            }
            None => self.start_agent(
                &agent_id,
                None,
                Vec::new(),
                vec![(tab_id.clone(), record.workdir.clone())],
                cx,
            ),
        }
        if let Some(record) = self.state.agent_mut(&agent_id) {
            record.terminals.push(TerminalTabRecord {
                id: tab_id.clone(),
                name: name.clone(),
                cwd: None,
            });
        }
        if let Some(beside) = beside {
            self.join_pane(&agent_id, &tab_id, &beside);
        }
        self.set_active_tab(&agent_id, tab_id.clone());
        self.select_agent(&agent_id, window, cx);
        self.persist(cx);
    }

    /// Remove a terminal tab. Refuses to remove the agent's own first tab.
    fn remove_terminal_tab(&mut self, agent_id: AgentId, tab_id: String, cx: &mut Context<Self>) {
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
        self.forget_tab(&agent_id, &tab_id, cx);
        if let Some(record) = self.state.agent_mut(&agent_id) {
            record.terminals.retain(|t| t.id != tab_id);
            record.tab_order.retain(|id| *id != tab_id);
        }
        self.persist(cx);
        cx.notify();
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
                            this.store_activity(&terminal_id, None, cx);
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
                // The one an agent's selection is waiting for — its active
                // tab — is up.
                if self
                    .pending_focus
                    .as_ref()
                    .is_some_and(|pending| self.active_terminal(&pending.agent, cx).is_some())
                {
                    if let Some(pending) = self.pending_focus.take() {
                        pending.ready.send(()).ok();
                    }
                }
            }
            Err(error) => {
                self.show_error(format!("Failed to spawn terminal: {error}"), cx);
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
        if !self.session_running(&id, cx) {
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
        // A start already on its way up is left to finish, rather than its
        // session being replaced before it exists.
        if self.starting.contains(&id) {
            return;
        }
        let Some(record) = self.state.agent(&id).cloned() else {
            return;
        };
        let launch = match record.launch(&self.state.settings.presets) {
            Ok(launch) => launch,
            Err(message) => {
                // Refused before the old session is touched: one that is
                // still running is left running, and a dead one stays on
                // screen with its Resume button for after the fix.
                self.show_error(message, cx);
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
                let rule = launch::restart_rule(terminal.size.cols());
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

        let (resume, how) = if fresh {
            (launch.start, "starting over with")
        } else {
            (launch.resume, "resuming with")
        };
        log::info(format!("agent {}: {how} `{resume}`", record.name));
        self.start_agent(&id, Some(resume), Vec::new(), Vec::new(), cx);
        self.restored.insert(id.clone());
        self.set_active_tab(&id, id.clone());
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
    fn teardown_agent(&mut self, record: &AgentRecord, cx: &mut Context<Self>) {
        let id = &record.id;
        let tab_ids = record.terminals.iter().map(|tab| tab.id.clone());
        for terminal_id in std::iter::once(id.clone()).chain(tab_ids) {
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
        self.recent_tabs.remove(id);
        self.restored.remove(id);
        self.store_activity(id, None, cx);
        self.auto_answers.remove(id);
        self.starting.remove(id);
        self.agent_envs.remove(id);
        if self.selected.as_ref() == Some(id) {
            self.selected = None;
        }
        if self
            .pending_focus
            .as_ref()
            .is_some_and(|pending| &pending.agent == id)
        {
            self.pending_focus = None;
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
            .agents()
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
    /// operation rather than being thrown away, and the refusal is returned
    /// for the caller to show. The branch survives either way, so anything
    /// committed is still reachable afterwards.
    ///
    /// The one way an agent is removed: the sidebar's × and an agent closing
    /// itself (`Host::remove_agent`) both come here, so a check that should
    /// stop a removal belongs here and holds for both.
    pub(crate) fn remove_agent(
        &mut self,
        id: &AgentId,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(record) = self.state.agent(id).cloned() else {
            return Err(format!("no agent {id}"));
        };
        if let Some((repo, workdir)) = self.owned_worktree(id, &record) {
            match git::is_dirty(&workdir) {
                Ok(true) => {
                    return Err(format!(
                        "{}: worktree has uncommitted changes — commit or discard them in {} first",
                        record.name,
                        workdir.display()
                    ));
                }
                Err(error) => {
                    return Err(format!(
                        "{}: cannot check the worktree: {error:#}",
                        record.name
                    ));
                }
                Ok(false) => {}
            }
            // Before the teardown below: if git refuses, nothing has been
            // killed yet and the agent is left exactly as it was.
            if let Err(error) = git::remove_worktree(&repo, &workdir) {
                return Err(format!(
                    "{}: cannot remove the worktree: {error:#}",
                    record.name
                ));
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
        self.teardown_agent(&record, cx);
        for project in &mut self.state.projects {
            project.agents.retain(|a| a.id != *id);
        }
        self.inline_edit = None;
        self.extension_views.retain(|(agent, _), _| agent != id);
        self.opened_tabs.remove(id);
        self.persist(cx);
        cx.emit(WorkspaceEvent::AgentRemoved { agent: id.clone() });
        cx.notify();
        Ok(())
    }

    fn active_terminal(&self, agent_id: &str, cx: &App) -> Option<&Entity<TerminalView>> {
        self.terminals.get(&self.active_tab(agent_id, cx))
    }

    /// Unfold whatever is hiding an agent's row — its project, its group — so
    /// the agent on screen always has a row in the panel to match.
    fn reveal_agent(&mut self, id: &AgentId) -> bool {
        for project in &mut self.state.projects {
            let Some(agent) = project.agents.iter().find(|agent| &agent.id == id) else {
                continue;
            };
            let group = agent.group.clone().and_then(|id| project.group_index(&id));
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

    pub(crate) fn has_agent(&self, agent: &AgentId, _cx: &App) -> bool {
        self.state.agent(agent).is_some()
    }

    /// Show the agent, as clicking its row would. Nothing happens for one
    /// that is gone.
    pub(crate) fn select_agent(
        &mut self,
        agent: &AgentId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_agent(agent, cx) {
            return;
        }
        let id = agent.clone();
        self.selected = Some(id.clone());
        self.shown_draft = None;
        self.before_draft = None;
        self.inline_edit = None;
        if self.has_shown_tab(&id) {
            let tab = self.active_tab(&id, cx);
            self.mark_tab_seen(&id, &tab);
        }
        if self.reveal_agent(&id) {
            self.persist(cx);
        }
        // Saved agents get their processes spawned the first time they are
        // looked at, not all at once during startup.
        self.restore_agent(&id, cx);
        // Whatever an earlier selection was still waiting for is moot.
        self.pending_focus = None;
        if let Some(handle) = self.active_focus(&id, cx) {
            window.focus(&handle, cx);
            cx.notify();
            return;
        }
        // The terminal is still starting. Until it is up the keyboard waits
        // on the workspace: out of wherever it was, so nothing typed meanwhile
        // lands there — in the filter, say — and still where the workspace's
        // own shortcuts reach.
        window.focus(&self.focus_handle, cx);
        let (ready, started) = futures::channel::oneshot::channel();
        self.pending_focus = Some(PendingFocus {
            agent: id.clone(),
            ready,
        });
        cx.spawn_in(window, async move |this, cx| {
            if started.await.is_err() {
                return;
            }
            this.update_in(cx, |this, window, cx| {
                // Only if nobody has put the keyboard anywhere else — a
                // dialog, the filter — in the meantime. Another agent opened
                // meanwhile, or this one removed, has already called it off.
                if !this.focus_handle.is_focused(window) {
                    return;
                }
                if let Some(view) = this.active_terminal(&id, cx) {
                    window.focus(&view.focus_handle(cx), cx);
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// A Page Up or Down, `action`, that nothing the keyboard is in took —
    /// it is in the sidebar, say — for the tab on screen, which keeps the
    /// keyboard where it is. It comes back here when that tab has no use
    /// for it either, and is dropped.
    fn forward_page(
        &mut self,
        action: Box<dyn gpui::Action>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.forwarding_page {
            return;
        }
        let Some(focus) = (self.selected.as_ref()).and_then(|agent| self.active_focus(agent, cx))
        else {
            return;
        };
        if focus.contains_focused(window, cx) {
            return;
        }
        let this = cx.entity().downgrade();
        window.defer(cx, move |window, cx| {
            let forwarding = |on, cx: &mut App| {
                this.update(cx, |this, _| this.forwarding_page = on).ok();
            };
            forwarding(true, cx);
            focus.dispatch_action(&*action, window, cx);
            forwarding(false, cx);
        });
    }

    fn show_tab(
        &mut self,
        agent_id: AgentId,
        tab_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(kind) = tab_id.strip_prefix(EXTENSION_TAB_PREFIX) {
            self.open_extension_view(&agent_id, kind, window, cx);
        }
        self.mark_tab_seen(&agent_id, &tab_id);
        self.set_active_tab(&agent_id, tab_id);
        self.inline_edit = None;
        // A contributed tab without a focus of its own: typing must not go
        // on into the terminal that is no longer on screen.
        let focus = self
            .active_focus(&agent_id, cx)
            .unwrap_or_else(|| self.focus_handle.clone());
        window.focus(&focus, cx);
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
        let runs = record.runs();
        let (name, attached) = (record.name.clone(), record.env_presets.clone());
        // Cloned because the dialog outlives this borrow of state, and a
        // preset edited later must not change what this dialog offers.
        let presets = self.state.settings.presets.clone();
        let env_presets = self.offered_environments(cx);
        let project = self.state.project_for_agent(&id)?;
        let form = extension::AgentForm {
            project_path: project.path.clone(),
            agent: id.clone(),
            group: project.group_of(record).map(str::to_string),
        };
        let sections = self.form_sections(&form, window, cx);
        let dialog = cx.new(|cx| AgentDialog::new(&presets, &env_presets, window, cx));
        dialog.update(cx, |dialog, cx| {
            dialog.sections = sections;
            dialog.set_values(&name, &runs, &attached, window, cx)
        });
        cx.subscribe_in(
            &dialog,
            window,
            move |this, dialog, event, window, cx| match event {
                AgentEvent::Cancel => this.close_dialog(window, cx),
                AgentEvent::ShowResolved => this.show_resolved(&id, window, cx),
                AgentEvent::Save => {
                    let values = dialog.read(cx).values(cx);
                    if let Some(record) = this.state.agent_mut(&id) {
                        if !values.name.is_empty() {
                            record.name = values.name;
                        }
                        record.set_runs(values.runs);
                        record.env_presets = values.env_presets;
                        cx.emit(WorkspaceEvent::AgentChanged { agent: id.clone() });
                        let saves = dialog
                            .read(cx)
                            .sections
                            .iter()
                            .map(|s| s.save.clone())
                            .collect();
                        Self::save_sections(saves, &id, cx);
                    }
                    this.close_dialog(window, cx);
                    this.persist(cx);
                    cx.notify();
                }
            },
        )
        .detach();
        dialogs::present_focused(&dialog, dialogs::AGENT_WIDTH, window, cx);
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
                    if !text.is_empty() && record.name != text {
                        record.name = text.to_string();
                        cx.emit(WorkspaceEvent::AgentChanged { agent: id.clone() });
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
                            if let Some(group) = project.remove_group(*group) {
                                cx.emit(WorkspaceEvent::GroupRemoved { group: group.id });
                            }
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
                    if let Some(group) = record.remove_group(group) {
                        cx.emit(WorkspaceEvent::GroupRemoved { group: group.id });
                    }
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
        let removed = project.remove_group(group);
        // Indices behind it have shifted; an edit still pointing at one would
        // rename the wrong group.
        self.inline_edit = None;
        self.persist(cx);
        if let Some(group) = removed {
            cx.emit(WorkspaceEvent::GroupRemoved { group: group.id });
        }
        cx.notify();
    }
}

/// The record a spawn creates. A preset it follows is held by id and
/// nothing of the preset's own is copied beside it — there would only be a
/// copy to drift from it; a command of its own is held as given.
fn new_agent_record(
    id: AgentId,
    task: &str,
    workspace: &planner::Workspace,
    runs: state::Runs,
    env_presets: Vec<state::EnvId>,
) -> AgentRecord {
    let mut record = AgentRecord {
        id,
        name: workspace.agent_name.clone(),
        description: task.to_string(),
        workdir: workspace.workdir.clone(),
        branch: workspace.branch.clone(),
        preset: None,
        command: None,
        // Never written: derived from `command` by `resume_command()`.
        resume_command: None,
        env: state::Env::default(),
        cli: state::AgentCli::default(),
        setup: Default::default(),
        env_presets,
        terminals: Vec::new(),
        tab_order: Vec::new(),
        panes: Vec::new(),
        group: None,
    };
    record.set_runs(runs);
    record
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
            self.apply_drag_target(window, cx);
        }
        if !cx.has_active_drag() {
            self.finish_resize(cx);
        }
        self.ready_shown_tabs(window, cx);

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
            .bg(theme::surface())
            .text_size(theme::ui_font_size(cx))
            .font_family(theme::ui_font().family.clone())
            // Before whatever has the keyboard: a terminal would take the
            // escape that gives up on a dragged tab.
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" && this.cancel_tab_drag(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_action(cx.listener(Self::new_terminal_tab))
            .on_action(cx.listener(Self::new_task))
            .on_action(cx.listener(Self::search_terminal))
            .on_action(cx.listener(Self::focus_filter))
            .on_action(cx.listener(|this, _: &PageUp, window, cx| {
                this.forward_page(Box::new(PageUp), window, cx)
            }))
            .on_action(cx.listener(|this, _: &PageDown, window, cx| {
                this.forward_page(Box::new(PageDown), window, cx)
            }))
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                if this.resizing_sidebar {
                    if event.pressed_button == Some(gpui::MouseButton::Left) {
                        this.state.settings.sidebar_width =
                            f32::from(event.position.x).clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH);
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The settings take the whole window while they are open. Drawn from
        // here rather than inside the workspace, so that typing in them does
        // not rebuild a workspace that isn't even on screen.
        if let Some(settings) = self.workspace.read(cx).settings_view.clone() {
            return div()
                .relative()
                .size_full()
                .text_size(theme::ui_font_size(cx))
                .font_family(theme::ui_font().family.clone())
                .child(settings);
        }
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
    use crate::shell;
    use crate::state::PresetRecord;

    impl Workspace {
        /// An agent's process environment, resolved here and now.
        fn agent_task_env(&self, id: &str, cx: &App) -> Vec<(String, String)> {
            self.launch_plan(id, None, Vec::new(), cx)
                .map(|plan| plan.resolve().env)
                .unwrap_or_default()
        }

        /// What "Show resolved" would show, resolved here and now.
        fn resolved_launch(&self, id: &str, cx: &App) -> Option<launch::ResolvedLaunch> {
            let (plan, problem) = self.resolved_launch_plan(id, cx)?;
            Some(plan.describe(problem))
        }
    }

    fn vars() -> Vec<(String, String)> {
        launch::task_env(
            Some("agent-1"),
            // Renamed in the UI, so it is not the directory's name: what the
            // variable carries is the project's own.
            "Harmonium",
            Path::new("/repos/harmonium"),
            Path::new("/data/worktrees/fix-login"),
            Some("fix-login"),
        )
    }

    /// What the program `argv` — as [`shell::bash_command`] builds it — starts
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
        argv[3] = format!(
            "command_not_found_handle() {{ printf '%s\n' \"$@\"; }}; {}",
            argv[3]
        );
        assert_eq!(
            argv[0],
            shell::bash_path(),
            "spawned by path, not found through PATH"
        );
        let output = std::process::Command::new(shell::bash_path())
            .args(&argv[1..])
            .args(extra)
            .envs(vars.iter().cloned())
            // Nothing found, so nothing real runs, `claude` least of all.
            .env("PATH", "/nonexistent")
            .output()
            .expect("bash runs");
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::to_string)
                .collect())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).into_owned())
        }
    }

    fn launched(command: &str, vars: &[(&str, &str)]) -> Result<Vec<String>, String> {
        launched_with("", command, vars)
    }

    fn launched_with(
        prelude: &str,
        command: &str,
        vars: &[(&str, &str)],
    ) -> Result<Vec<String>, String> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        received(&shell::bash_command(prelude, command), &vars, &["the task"])
    }

    /// What became of the variables bash reads, now that nothing is
    /// written into the command.
    ///
    /// A value is resolved where it is defined, so what reaches the command
    /// is a finished string; whether it is one argument or several is
    /// decided by the quoting where the command names it. The thing that
    /// goes with the old inlining is a second parse: quotes *inside* a
    /// value are characters now, because nothing re-reads them.
    #[gpui::test]
    fn a_value_is_words_or_one_argument_by_how_the_command_quotes_it(
        _cx: &mut gpui::TestAppContext,
    ) {
        let base = vec![("PATHY".to_string(), "/some dir".to_string())];
        let env = state::env_of([("FLAGS", "\"--x --y=$PATHY\"")]);
        let resolved = launch::resolve_env(std::slice::from_ref(&env), &base).env();
        assert_eq!(
            resolved,
            vec![("FLAGS".to_string(), "--x --y=/some dir".to_string())],
            "a reference inside a value is resolved when the value is"
        );

        let vars: Vec<(&str, &str)> = vec![("PATHY", "/some dir"), ("FLAGS", "--x --y=/some dir")];
        assert_eq!(
            launched("claude $FLAGS", &vars).unwrap(),
            ["claude", "--x", "--y=/some", "dir", "the task"],
            "named bare, the value is split on whitespace by bash"
        );
        assert_eq!(
            launched("claude \"$FLAGS\"", &vars).unwrap(),
            ["claude", "--x --y=/some dir", "the task"],
            "named in quotes, it is one argument"
        );

        // No second parse: quotes in a value are characters, not grouping.
        let quoted: Vec<(&str, &str)> = vec![("Q", "--a 'b c'")];
        assert_eq!(
            launched("claude $Q", &quoted).unwrap(),
            ["claude", "--a", "'b", "c'", "the task"],
            "the old inlining re-read these; bash does not"
        );
    }

    #[test]
    fn a_command_is_read_by_bash() {
        let vars = [("PATHY", "/some dir"), ("EMPTY", "")];
        // Quoting is bash's: single quotes keep `$` as it is.
        assert_eq!(
            launched("claude '$PATHY' \"$PATHY\" a\\ b", &vars).unwrap(),
            ["claude", "$PATHY", "/some dir", "a b", "the task"]
        );
        // A line break is a space, as it was before bash read commands.
        assert_eq!(
            launched("claude\n  --x \\\n  --y", &vars).unwrap(),
            ["claude", "--x", "--y", "the task"]
        );
        // An empty value disappears where it is named bare, and is an
        // empty argument where it is quoted — bash's rule, now that
        // nothing quotes a reference on the way past.
        assert_eq!(
            launched("claude $EMPTY", &vars).unwrap(),
            ["claude", "the task"]
        );
        assert_eq!(
            launched("claude \"$EMPTY\"", &vars).unwrap(),
            ["claude", "", "the task"]
        );
        // Leading assignments reach only this process.
        assert_eq!(
            launched("A=1 printf '%s\\n' \"$PATHY\"", &vars).unwrap(),
            ["/some dir", "the task"]
        );
        // One nobody set is an error naming it; where nothing is fine, the
        // command says so.
        let error = launched("claude $HARMONIUM_NOT_SET", &vars).unwrap_err();
        assert!(error.contains("HARMONIUM_NOT_SET"), "{error}");
        assert_eq!(
            launched(
                "claude ${HARMONIUM_NOT_SET:-} ${HARMONIUM_NOT_SET:---x}",
                &vars
            )
            .unwrap(),
            ["claude", "--x", "the task"]
        );
        // A substitution is a command of its own, by bash's rules.
        assert_eq!(
            launched("claude $(printf '%s' \"$PATHY\")", &vars).unwrap(),
            ["claude", "/some", "dir", "the task"]
        );
        // And a value is never taken for a pattern of file names.
        assert_eq!(
            launched("claude *", &vars).unwrap(),
            ["claude", "*", "the task"]
        );
    }

    #[test]
    fn task_env_vars() {
        assert_eq!(
            vars(),
            vec![
                (
                    "HARMONIUM_PROJECT_NAME".to_string(),
                    "Harmonium".to_string()
                ),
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
        let base = launch::task_env(None, "harmonium", root, root, None);
        assert!(base.iter().all(|(k, _)| k != "HARMONIUM_TASK_BRANCH"));
        assert!(base.iter().all(|(k, _)| k != "HARMONIUM_TASK_AGENT_ID"));
        assert_eq!(base, launch::planner_task_env("harmonium", root));
        // The project is named whether or not there is a task in it — unlike
        // the branch and the agent id, which the planner runs without.
        assert!(base
            .iter()
            .any(|(k, v)| k == "HARMONIUM_PROJECT_NAME" && v == "harmonium"));
    }

    /// A name set twice in *one* environment is two assignments, and
    /// resolves exactly as two environments setting it would: nothing
    /// distinguishes the two cases, because resolution walks entries and
    /// neither the entries nor the walk know which environment they came
    /// from. That is why nothing has to rule a repeated name out.
    #[gpui::test]
    fn a_name_set_twice_in_one_environment_resolves_like_two(_cx: &mut gpui::TestAppContext) {
        let twice = state::Env::from_vars([
            state::EnvVar::expanded("MOUNTS", "\"-v /a:/a\""),
            state::EnvVar::expanded("MOUNTS", "\"$MOUNTS -v /b:/b\""),
        ]);
        let apart = [
            state::env_of([("MOUNTS", "\"-v /a:/a\"")]),
            state::env_of([("MOUNTS", "\"$MOUNTS -v /b:/b\"")]),
        ];
        // The process gets the second, built out of the first.
        let expected = vec![("MOUNTS".to_string(), "-v /a:/a -v /b:/b".to_string())];
        assert_eq!(launch::resolve_env(&[twice], &[]).env(), expected);
        assert_eq!(launch::resolve_env(&apart, &[]).env(), expected);

        // Including `PATH`, which the shell doing the resolving is not
        // found through — see `bash_path`.
        assert_eq!(
            launch::resolve_env(
                &[state::env_of([("PATH", "/nowhere"), ("KEEP", "$PATH/x")])],
                &[]
            )
            .env(),
            vec![
                ("PATH".to_string(), "/nowhere".to_string()),
                ("KEEP".to_string(), "/nowhere/x".to_string()),
            ]
        );
    }

    /// A value is bash source, evaluated with everything before it. That one
    /// rule replaced three expanders: `$NAME`, `${NAME:-default}`, quoting
    /// and `$(command)` are bash's, so they are tested here only as far as
    /// harmonium's part in them — that the environment is handed over, in
    /// order, and the result taken back byte for byte.
    #[gpui::test]
    fn a_value_is_bash_source_evaluated_in_order(_cx: &mut gpui::TestAppContext) {
        let resolve = |entries: &[(&str, &str)]| {
            let env = state::Env::from_vars(
                entries
                    .iter()
                    .map(|(name, value)| state::EnvVar::expanded(*name, *value)),
            );
            launch::resolve_env(&[env], &vars()).env()
        };

        // Task variables reach it, and the result is exactly what bash
        // printed — no trailing newline, nothing re-read.
        assert_eq!(
            resolve(&[("ROOT", "$HARMONIUM_TASK_GIT_ROOT/sub")]),
            vec![("ROOT".into(), "/repos/harmonium/sub".to_string())]
        );

        // An entry sees the ones before it, so a later value may extend what
        // it overrides by naming it — which is what the splice used to do.
        assert_eq!(
            resolve(&[("A", "one"), ("B", "$A-two")]),
            vec![
                ("A".into(), "one".to_string()),
                ("B".into(), "one-two".to_string())
            ]
        );

        // Bash's own syntax, not ours: a default, and a command.
        assert_eq!(
            resolve(&[("D", "${NOPE_UNSET:-fallback}")]),
            vec![("D".into(), "fallback".to_string())]
        );
        assert_eq!(
            resolve(&[("E", "$(printf hello)")]),
            vec![("E".into(), "hello".to_string())]
        );

        // The right-hand side of an assignment, so bash's quoting: double
        // quotes keep spaces and expand, single quotes keep everything, a
        // backslash keeps a `$` a `$`. Nothing is split or globbed.
        assert_eq!(
            resolve(&[("T", "\"a  b\"'$c'\\$1-*")]),
            vec![("T".into(), "a  b$c$1-*".to_string())]
        );
        // An unquoted space ends the assignment, and bash runs the rest as
        // a command — an error naming it, rather than a value guessed at.
        assert_eq!(resolve(&[("U", "hello there")]), Vec::new());
        // An array is the command's alone: not in the environment, which
        // holds strings, but resolved all the same.
        let arrays = launch::resolve_env(
            &[state::env_of([
                ("A", "(-e 'CARGO_*' -v '/a b:/w')"),
                ("B", "(\"${A[@]}\" --x)"),
            ])],
            &[],
        );
        assert_eq!(arrays.env(), Vec::new());
        let empty = launch::resolve_env(&[state::env_of([("E", "()")])], &[]);
        assert!(matches!(
            &empty.vars[0].result,
            Ok(launch::Resolution::Array { elements, .. }) if elements.is_empty()
        ));
        assert!(matches!(
            &arrays.vars[1].result,
            Ok(launch::Resolution::Array { elements, .. })
                if elements == &["-e", "CARGO_*", "-v", "/a b:/w", "--x"]
        ));
        assert_eq!(
            launched_with(&arrays.prelude(), "claude \"${B[@]}\"", &[]).unwrap(),
            ["claude", "-e", "CARGO_*", "-v", "/a b:/w", "--x", "the task"]
        );

        // A literal value is not evaluated at all — no `$`, no `\\`, no
        // `$(…)` means anything in it — and naming it from an evaluated
        // one hands over those characters, which are not evaluated either.
        let literal = state::Env::from_vars([
            state::EnvVar::literal("L", "$1 \\$1 $(echo no) $NOPE_UNSET"),
            state::EnvVar::expanded("M", "[$L]"),
        ]);
        assert_eq!(
            launch::resolve_env(&[literal], &[]).env(),
            vec![
                ("L".into(), "$1 \\$1 $(echo no) $NOPE_UNSET".to_string()),
                ("M".into(), "[$1 \\$1 $(echo no) $NOPE_UNSET]".to_string()),
            ]
        );

        // A value that cannot be evaluated is left out rather than guessed
        // at — `-u` makes an unknown name an error, where the old expander
        // kept the text and passed `$NOPE` to the process.
        assert_eq!(resolve(&[("F", "$NOPE_UNSET")]), Vec::new());
    }

    #[test]
    fn preset_env_is_parsed_and_expanded() {
        let vars = vars();
        assert_eq!(
            launch::resolve_env(
                &[state::test_env(
                    "FOO=bar CLAUDE_CONFIG_DIR=$HARMONIUM_TASK_WORKDIR/.claude"
                )],
                &vars
            )
            .env(),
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
            launch::resolve_env(
                &[state::env_of([
                    ("GREETING", "\"hello there\""),
                    ("LOUD", "$GREETING!")
                ])],
                &vars
            )
            .env(),
            vec![
                ("GREETING".to_string(), "hello there".to_string()),
                ("LOUD".to_string(), "hello there!".to_string()),
            ]
        );
        // Non-assignments are dropped rather than silently becoming something.
        assert_eq!(
            launch::resolve_env(&[state::test_env("")], &vars).env(),
            Vec::new()
        );
    }

    /// The other half of preset inheritance: `PresetRecord::resolved` puts the
    /// parent's environment in front of the child's, and this is what that
    /// ordering buys — the child overrides a name its parent set, and can
    /// build a new value out of one.
    #[test]
    fn an_inherited_environment_lets_the_child_win() {
        // Two environments, the second extending the first: the chain keeps
        // them apart, so the child's value can read the parent's.
        let env = launch::resolve_env(
            &[
                state::test_env("HOST=localhost MODE=sandbox"),
                state::test_env("HOST=builder MODE=$MODE-remote"),
            ],
            &[],
        )
        .env();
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
    fn an_agents_environment_presets_are_applied_ahead_of_its_own(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            let env_preset = |name: &str, env: &str, extends: &[&str]| state::EnvPresetRecord {
                id: name.into(),
                name: name.into(),
                env: state::test_env(env),
                extends: extends
                    .iter()
                    .map(|name| state::EnvId::from(*name))
                    .collect(),
                agents_only: false,
                valid_for: Default::default(),
                setup: String::new(),
            };
            this.state.settings.env_presets = vec![
                env_preset("cluster", "ACCOUNT=proj01 MODE=batch", &[]),
                env_preset("gpu", "GPUS=4", &["cluster"]),
                env_preset("debug", "MODE=debug", &[]),
            ];
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            let mut record = agent("a1", None);
            record.env = state::test_env("MODE=$MODE-mine");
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
        assert_eq!(value("ACCOUNT"), Some("proj01"));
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
            id: name.into(),
            name: name.to_string(),
            command: format!("${} --{name}", state::PARENT_COMMAND_VAR),
            resume_command: None,
            env: state::test_env(env),
            parent: parent.map(state::PresetId::from),
            template: false,
            never_default: false,
            env_presets: Vec::new(),
            cli: Default::default(),
            setup: Default::default(),
        };
        let mut root = preset("root", "ROOT=grandparent MODE=sandbox", None);
        root.command = "wrapper".to_string();
        let presets = vec![
            root,
            preset("middle", "MODE=$MODE-mid", Some("root")),
            preset("leaf", "MODE=$MODE-leaf SEEN=$ROOT", Some("middle")),
        ];

        let resolved = presets[2].resolved(&presets);
        let env = launch::resolve_env(&resolved.env, &[]).env();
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

    /// `$(…)` in an environment value is run by bash and replaced with what
    /// it printed — the point being to get a shell and everything a shell
    /// does inside the parentheses.
    #[test]
    fn a_command_in_an_environment_value_is_run() {
        let vars = vec![("HARMONIUM_TASK_WORKDIR".to_string(), "/".to_string())];
        let value = |entries: &[(&str, &str)]| {
            let env = state::Env::from_vars(
                entries
                    .iter()
                    .map(|(name, value)| state::EnvVar::expanded(*name, *value)),
            );
            launch::resolve_env(&[env], &vars)
                .env()
                .into_iter()
                .find(|(name, _)| name == "V")
                .map(|(_, value)| value)
                .unwrap_or_default()
        };

        assert_eq!(value(&[("V", "$(echo hello)")]), "hello");
        // Trailing newlines go, as a shell drops them.
        assert_eq!(value(&[("V", "$(printf 'a\n\n')")]), "a");
        // Around other text, and more than once.
        assert_eq!(value(&[("V", "pre-$(echo mid)-post")]), "pre-mid-post");
        assert_eq!(value(&[("V", "$(echo a)$(echo b)")]), "ab");
        // Nested, which is why the closing paren is matched rather than
        // found with `find`.
        assert_eq!(value(&[("V", "$(echo $(echo inner))")]), "inner");
        // A paren inside quotes is text, not the end of the substitution —
        // including when something quoted follows it, which is what tells
        // the escaping where the inner command really ends.
        assert_eq!(value(&[("V", "$(echo 'a)b')")]), "a)b");
        assert_eq!(value(&[("V", "$(echo 'a)b' \"c\")")]), "a)b c");
        assert_eq!(value(&[("V", "$(echo \"a)b\" 'c')")]), "a)b c");
        // What a command prints is data. A `$` in it is a character the
        // command produced, not something to expand — a secret holding one
        // is the case that matters, and a shell does not re-expand either.
        assert_eq!(value(&[("V", "$(printf 'pw-a$HOME-b')")]), "pw-a$HOME-b");
        assert_eq!(
            value(&[("V", "$(printf '%s' '$(echo nested)')")]),
            "$(echo nested)"
        );
        // The text *around* a substitution is still expanded as always.
        assert_eq!(value(&[("W", "w"), ("V", "$W-$(echo s)-$W")]), "w-s-w");
        // The shell gets the variables resolved so far, so it can use them.
        assert_eq!(
            value(&[("W", "from-w"), ("V", "$(echo \"[$W]\")")]),
            "[from-w]",
            "a substitution has to see the entries above it"
        );
        // And the task variables.
        assert_eq!(value(&[("V", "$(echo $HARMONIUM_TASK_WORKDIR)")]), "/");
    }

    /// The other half of the same ordering: a preset's Env entry overrides a
    /// task variable of the same name, and that has to hold for what reads it
    /// as well as for what the process is given. Overriding a value for the
    /// agent but not for the command line that mounts it is the worst of both.
    #[test]
    fn an_override_is_what_later_references_see() {
        let mut vars = launch::task_env(
            Some("agent-1"),
            "harmonium",
            Path::new("/repos/harmonium"),
            Path::new("/data/worktrees/fix-login"),
            None,
        );
        let preset = launch::resolve_env(
            &[state::test_env("HARMONIUM_TASK_WORKDIR=/elsewhere")],
            &vars,
        )
        .env();
        vars.extend(preset);
        assert_eq!(
            launch::resolve_env(
                &[state::test_env("MOUNT=-v$HARMONIUM_TASK_WORKDIR:/w")],
                &vars
            )
            .env(),
            vec![("MOUNT".to_string(), "-v/elsewhere:/w".to_string())],
            "a later reference sees the override, not the task variable"
        );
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
        cx.update(|cx| {
            gpui_component::init(cx);
            init_filter_keys(cx);
            dialogs::init(cx);
            crate::ui::init_keys(cx);
            crate::paging::init(cx);
        });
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
            tab_order: Vec::new(),
            panes: Vec::new(),
            env_presets: Vec::new(),
            group: None,
            cli: Default::default(),
            setup: Default::default(),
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
            .read_with(cx, |this, _| {
                this.inline_edit.as_ref().map(|e| e.target.clone())
            })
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
                this.state
                    .agent("a1")
                    .unwrap()
                    .terminals
                    .iter()
                    .map(|tab| (tab.id.clone(), tab.name.clone()))
                    .collect::<Vec<_>>()
            })
        };

        workspace.update(cx, |this, cx| {
            // A drag reorders the tabs while the rename sits open on one.
            this.state.agent_mut("a1").unwrap().terminals.swap(0, 1);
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
                tab_order: Vec::new(),
                panes: Vec::new(),
                env_presets: Vec::new(),
                group: None,
                cli: Default::default(),
                setup: Default::default(),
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
                    &crate::state::Runs::Own {
                        command: "claude --x".into(),
                        env: state::test_env("MODE=sandbox"),
                        cli: Default::default(),
                        setup: Default::default(),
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
        assert_eq!(state::env_text(agent.env.vars()), "MODE=sandbox");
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
            record.agents = agents
                .iter()
                .map(|agent| super::tests::agent(agent, None))
                .collect();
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
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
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
            other.agents = vec![
                agent("some_pattern_agent", None),
                agent("another-agent", None),
            ];

            this.state.projects = vec![named, other];
            cx.notify();
        });
        cx.run_until_parked();

        fn drawn(cx: &mut gpui::VisualTestContext, what: &'static str) -> bool {
            cx.debug_bounds(what).is_some()
        }

        // Nothing typed: both projects, and the folded one shows no agents.
        assert!(drawn(cx, "project:some_pattern_bla"));
        assert!(
            !drawn(cx, "agent:unrelated-one"),
            "a folded project shows no agents"
        );

        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.filter.update(cx, |state, cx| {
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

    /// The keyboard way through the filter: tab steps through the agents it
    /// shows in the order they are drawn — a group's after the ungrouped,
    /// whatever order they were added in — and wraps; shift-tab steps back;
    /// enter opens the highlighted one and empties the filter.
    #[gpui::test]
    fn tab_steps_through_the_filters_matches_and_enter_opens_one(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, cx| {
            this.unspawned_terminals = Some(Vec::new());
            let mut first = ProjectRecord::new(PathBuf::from("/repos/first"));
            first.name = "first".into();
            let group = AgentGroup::new("g");
            first.agents = vec![
                agent("grouped-hit", Some(&group.id)),
                agent("loose-hit", None),
                agent("miss", None),
            ];
            first.groups = vec![group];
            let mut second = ProjectRecord::new(PathBuf::from("/repos/second"));
            second.name = "second".into();
            second.agents = vec![agent("other-hit", None)];
            this.state.projects = vec![first, second];
            cx.notify();
        });
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.filter.update(cx, |state, cx| {
                    state.set_value("hit".to_string(), window, cx)
                });
                window.focus(&this.filter.focus_handle(cx), cx);
            })
        });
        cx.run_until_parked();

        let highlight = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |this, _| this.filter_highlight.clone())
        };
        let id = |name: &str| Some(AgentId::from(name));
        cx.simulate_keystrokes("tab");
        assert_eq!(
            highlight(cx),
            id("loose-hit"),
            "ungrouped rows are drawn first"
        );
        cx.simulate_keystrokes("tab");
        assert_eq!(highlight(cx), id("grouped-hit"));
        cx.simulate_keystrokes("tab");
        assert_eq!(highlight(cx), id("other-hit"), "then the next project's");
        cx.simulate_keystrokes("tab");
        assert_eq!(
            highlight(cx),
            id("loose-hit"),
            "the last wraps to the first"
        );
        cx.simulate_keystrokes("shift-tab");
        assert_eq!(highlight(cx), id("other-hit"), "and back");

        cx.simulate_keystrokes("enter");
        workspace.read_with(cx, |this, cx| {
            assert_eq!(
                this.selected,
                id("other-hit"),
                "enter opens the highlighted match"
            );
            assert_eq!(this.filter.read(cx).value(), "", "and empties the filter");
            assert_eq!(this.filter_highlight, None);
        });

        // Without a highlight, enter takes the first match.
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.filter.update(cx, |state, cx| {
                    state.set_value("hit".to_string(), window, cx)
                });
                window.focus(&this.filter.focus_handle(cx), cx);
            })
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        workspace.read_with(cx, |this, _| assert_eq!(this.selected, id("loose-hit")));

        // Escape gives up: the filter empties and nothing else is opened.
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.filter.update(cx, |state, cx| {
                    state.set_value("hit".to_string(), window, cx)
                });
                window.focus(&this.filter.focus_handle(cx), cx);
            })
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("tab escape");
        workspace.read_with(cx, |this, cx| {
            assert_eq!(
                this.filter.read(cx).value(),
                "",
                "escape empties the filter"
            );
            assert_eq!(this.filter_highlight, None);
            assert_eq!(this.selected, id("loose-hit"), "and opens nothing");
        });
    }

    /// The shortcut into the filter works before anything has been clicked,
    /// and after whatever had the keyboard has gone — with nothing focused,
    /// gpui would hand it to the window's root and not to the workspace.
    #[gpui::test]
    fn the_filter_shortcut_works_with_nothing_clicked_and_after_focus_is_lost(
        cx: &mut gpui::TestAppContext,
    ) {
        let (workspace, cx) = test_window(cx);
        cx.run_until_parked();
        let filter_focused = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                workspace
                    .read(cx)
                    .filter
                    .focus_handle(cx)
                    .is_focused(window)
            })
        };

        cx.simulate_keystrokes(crate::platform::keys::FOCUS_FILTER);
        assert!(filter_focused(cx), "a fresh window ignored the shortcut");

        // Whatever had the keyboard is gone.
        cx.update(|window, cx| window.blur(cx));
        cx.run_until_parked();
        cx.simulate_keystrokes(crate::platform::keys::FOCUS_FILTER);
        assert!(filter_focused(cx), "the shortcut died with the focus");
    }

    /// An agent opened before its terminal is up: the keyboard waits on the
    /// workspace — not in the filter it was opened from — and moves into the
    /// terminal once it starts, unless something else happened meanwhile.
    #[gpui::test]
    fn the_keyboard_follows_an_opened_agent_into_its_terminal_once_it_starts(
        cx: &mut gpui::TestAppContext,
    ) {
        let (workspace, cx) = test_window(cx);
        let _ptys = crate::terminal::tests::RealPtys::allow(&cx.executor());
        workspace.update(cx, |this, _| {
            let mut project = ProjectRecord::new(std::env::temp_dir());
            for name in ["plain", "superseded", "chosen", "interrupted", "removed"] {
                let mut record = agent(name, None);
                record.workdir = std::env::temp_dir();
                record.command = Some("/bin/true".into());
                project.agents.push(record);
            }
            this.state.projects.push(project);
        });
        cx.run_until_parked();
        let select = |cx: &mut gpui::VisualTestContext, name: &str| {
            let id = AgentId::from(name);
            cx.update(|window, cx| {
                workspace.update(cx, |this, cx| this.select_agent(&id, window, cx))
            });
        };
        let focused = |cx: &mut gpui::VisualTestContext, name: &str| {
            cx.update(|window, cx| {
                let this = workspace.read(cx);
                match name {
                    "filter" => this.filter.focus_handle(cx).is_focused(window),
                    "workspace" => this.focus_handle.is_focused(window),
                    agent => this
                        .terminals
                        .get(agent)
                        .is_some_and(|view| view.focus_handle(cx).is_focused(window)),
                }
            })
        };

        // Opened from the filter: out of it at once, into the terminal later.
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                window.focus(&this.filter.focus_handle(cx), cx)
            })
        });
        select(cx, "plain");
        assert!(
            focused(cx, "workspace"),
            "the keyboard stayed in the filter"
        );
        cx.run_until_parked();
        assert!(
            focused(cx, "plain"),
            "the started terminal did not get the keyboard"
        );

        // Another agent opened before the first one's terminal is up.
        select(cx, "superseded");
        select(cx, "chosen");
        cx.run_until_parked();
        assert!(
            focused(cx, "chosen"),
            "the later selection lost the keyboard"
        );

        // The keyboard put somewhere else while the terminal starts.
        select(cx, "interrupted");
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                window.focus(&this.filter.focus_handle(cx), cx)
            })
        });
        cx.run_until_parked();
        assert!(
            focused(cx, "filter"),
            "the terminal took the keyboard back from the filter"
        );

        // The agent removed while its terminal starts.
        select(cx, "removed");
        workspace.update(cx, |this, cx| {
            let record = this.state.agent("removed").unwrap().clone();
            this.teardown_agent(&record, cx);
        });
        cx.run_until_parked();
        assert!(
            focused(cx, "workspace"),
            "a removed agent's terminal took the keyboard"
        );
    }

    /// A match below the fold is no use highlighted where it cannot be seen:
    /// stepping to it scrolls the list to show it.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn tab_scrolls_the_highlighted_match_into_view(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, cx| {
            let mut project = ProjectRecord::new(PathBuf::from("/repos/many"));
            project.name = "many".into();
            project.agents = (0..200).map(|i| agent(&format!("hit-{i}"), None)).collect();
            this.state.projects = vec![project];
            cx.notify();
        });
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.filter.update(cx, |state, cx| {
                    state.set_value("hit".to_string(), window, cx)
                });
                window.focus(&this.filter.focus_handle(cx), cx);
            })
        });
        cx.run_until_parked();

        let visible = |cx: &mut gpui::VisualTestContext, what: &'static str| {
            let list = workspace.read_with(cx, |this, _| this.sidebar_scroll.bounds());
            let row = cx.debug_bounds(what).expect("the row is drawn");
            row.top() >= list.top() && row.bottom() <= list.bottom()
        };
        assert!(
            !visible(cx, "agent:hit-199"),
            "the test needs a list taller than the window"
        );

        // Shift-tab from nothing goes to the last match, at the very bottom.
        cx.simulate_keystrokes("shift-tab");
        cx.run_until_parked();
        assert!(
            visible(cx, "agent:hit-199"),
            "the highlighted row was left off screen"
        );

        // And wrapping round brings the top back.
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        assert!(visible(cx, "agent:hit-0"));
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
    /// be put away. Nothing is lost: `show_error` writes every message to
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
            this.register_extension(Provides);
            this.state.settings.presets.push(PresetRecord {
                id: "with-flags".into(),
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
                let settings = this.planner_settings(Path::new("/repo"), cx)();
                received(&settings.preset_argv, &settings.env, &["the prompt"]).unwrap()
            })
        };
        assert_eq!(
            planner(cx),
            [
                "isol",
                "--",
                "claude",
                "/repo",
                "-p",
                "--model",
                "haiku",
                "the prompt"
            ]
        );
        workspace.update(cx, |this, _| {
            this.state.settings.planner_env_presets = vec!["provided".into()];
        });
        assert_eq!(
            planner(cx),
            [
                "isol",
                "-v",
                "/x:/x",
                "--",
                "claude",
                "/repo",
                "-p",
                "--model",
                "haiku",
                "the prompt"
            ]
        );
    }

    /// opencode as it is exec'd, argument by argument: its task after
    /// `--prompt` and as one argument however many words it has, `--continue`
    /// to resume, and `run --model provider/model` to plan.
    #[gpui::test]
    fn an_opencode_preset_runs_with_its_own_flags(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = one_agent(cx);
        workspace.update(cx, |this, _| {
            this.state.settings.presets.push(PresetRecord {
                id: "oc".into(),
                name: "oc".into(),
                command: "opencode".into(),
                cli: state::AgentCli {
                    prompt_flag: Some("--prompt".into()),
                    oneshot_flags: Some("run".into()),
                    ..Default::default()
                },
                ..PresetRecord::default()
            });
            this.state.settings.planner_preset = Some("oc".into());
            this.state.settings.planner_model = "anthropic/claude-haiku-4-5".into();
            this.state.agent_mut("a1").unwrap().preset = Some("oc".into());
        });
        let argv = |first: bool, cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |this, cx| {
                let launch = this
                    .state
                    .agent("a1")
                    .unwrap()
                    .launch(&this.state.settings.presets)
                    .unwrap();
                let (command, task) = match first {
                    true => (launch.with_task(), vec!["fix the $bug".to_string()]),
                    false => (launch.resume, Vec::new()),
                };
                let prepared = this
                    .launch_plan("a1", Some(&command), task, cx)
                    .unwrap()
                    .resolve();
                received(&prepared.argv, &prepared.env, &[]).unwrap()
            })
        };
        assert_eq!(argv(true, cx), ["opencode", "--prompt", "fix the $bug"]);
        assert_eq!(argv(false, cx), ["opencode", "--continue"]);
        let planner = workspace.read_with(cx, |this, cx| {
            let settings = this.planner_settings(Path::new("/repo"), cx)();
            received(&settings.preset_argv, &settings.env, &["the prompt"]).unwrap()
        });
        assert_eq!(
            planner,
            [
                "opencode",
                "run",
                "--model",
                "anthropic/claude-haiku-4-5",
                "the prompt"
            ]
        );
    }

    /// One agent, `a1`, with no session yet.
    fn one_agent(
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<Workspace>, &mut gpui::VisualTestContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.agents.push(agent("a1", None));
            this.state.projects.push(project);
        });
        (workspace, cx)
    }

    fn reported(workspace: &Entity<Workspace>, cx: &mut gpui::VisualTestContext) -> AgentInfo {
        workspace.read_with(cx, |this, cx| this.agents(cx).remove(0))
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

    /// Start `a1` running `command`, in a directory that exists, and wait
    /// for the start to land.
    fn start(workspace: &Entity<Workspace>, command: &str, cx: &mut gpui::VisualTestContext) {
        workspace.update(cx, |this, cx| {
            this.state.agent_mut("a1").unwrap().workdir = std::env::temp_dir();
            this.start_agent("a1", Some(command.into()), Vec::new(), Vec::new(), cx)
        });
        cx.run_until_parked();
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
                id: "sandbox".into(),
                name: "sandbox".into(),
                env: state::env_of([
                    ("MOUNT", "\"-v $HARMONIUM_TASK_WORKDIR:/w\""),
                    ("EXTRA", "(-e 'CARGO_*' -v '/a b:/w')"),
                    ("BROKEN", "$NOT_SET_ANYWHERE"),
                ]),
                extends: Vec::new(),
                agents_only: false,
                valid_for: Default::default(),
                setup: "mkdir -p $HARMONIUM_TASK_WORKDIR/private".into(),
            }];
            let agent = &mut this.state.projects[0].agents[0];
            agent.env_presets = vec!["sandbox".into()];
            agent.command = Some("claude --where $MOUNT \"${EXTRA[@]}\"".into());
        });

        let resolved = workspace
            .read_with(cx, |this, cx| this.resolved_launch("a1", cx))
            .expect("the agent exists");

        assert_eq!(resolved.problem, None);
        // The command is handed to bash as written, the arrays declared
        // ahead of it in bash's own words — nothing quoted by harmonium.
        let declaration =
            "declare -a EXTRA=([0]=\"-e\" [1]=\"CARGO_*\" [2]=\"-v\" [3]=\"/a b:/w\")";
        assert_eq!(
            resolved.argv,
            vec![
                shell::bash_path().to_string(),
                "-euf".into(),
                "-c".into(),
                format!("{declaration}\nclaude --where $MOUNT \"${{EXTRA[@]}}\" --continue \"$@\""),
                "bash".into(),
            ],
            "the argv is what the next start spawns — a resume — command and all"
        );
        // The same function the launch calls, so the two cannot disagree.
        let spawned = workspace.read_with(cx, |this, cx| {
            let command = "claude --where $MOUNT \"${EXTRA[@]}\" --continue";
            this.launch_plan("a1", Some(command), Vec::new(), cx)
                .unwrap()
                .resolve()
        });
        assert_eq!(resolved.argv, spawned.argv, "shown is what runs");
        // And what bash makes of it, word by word: the text value split
        // where the command names it bare, the array element by element.
        assert_eq!(
            resolved.words,
            Some(Ok([
                "claude",
                "--where",
                "-v",
                "/repo:/w",
                "-e",
                "CARGO_*",
                "-v",
                "/a b:/w",
                "--continue"
            ]
            .map(String::from)
            .to_vec()))
        );
        let result = |name: &str| {
            resolved
                .vars
                .iter()
                .find(|resolved| resolved.var.name == name)
                .unwrap()
                .result
                .clone()
        };
        assert_eq!(
            result("MOUNT"),
            Ok(launch::Resolution::Text("-v /repo:/w".into()))
        );
        assert!(matches!(
            result("EXTRA"),
            Ok(launch::Resolution::Array { elements, .. }) if elements == ["-e", "CARGO_*", "-v", "/a b:/w"]
        ));
        let error = result("BROKEN").unwrap_err();
        assert!(
            error.contains("NOT_SET_ANYWHERE"),
            "bash's own message, naming it: {error}"
        );
        assert!(
            resolved
                .task
                .iter()
                .any(|(k, _)| k == "HARMONIUM_TASK_WORKDIR"),
            "including the task variables the rest is written in terms of"
        );
        assert_eq!(
            resolved.setups,
            [state::Setup {
                environment: "sandbox".into(),
                script: "mkdir -p $HARMONIUM_TASK_WORKDIR/private".into(),
            }],
            "setup is listed as written — this shows what runs, it does not run it"
        );
    }

    /// The command's words are what bash makes of them and nothing more:
    /// read as the inside of an array assignment, a second command after a
    /// `;` or a pipe is a syntax error, not something started.
    #[test]
    fn expanding_the_command_runs_nothing_but_its_substitutions() {
        let dir = std::env::temp_dir().join(format!("harmonium-words-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("ran");
        let words = |command: &str| launch::command_words("", command, &[], &dir);
        assert_eq!(
            words("claude $(printf x) 'a b'").unwrap(),
            ["claude", "x", "a b"]
        );
        assert_eq!(words("${NOTHING:-}").unwrap(), Vec::<String>::new());
        for command in [
            format!("claude; touch {}", marker.display()),
            format!("claude | touch {}", marker.display()),
            format!("claude > {}", marker.display()),
        ] {
            assert!(words(&command).is_err(), "{command}");
        }
        assert!(!marker.exists(), "nothing after the first command ran");
        let _ = std::fs::remove_dir_all(dir);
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
                id: "needs a mount".into(),
                name: "needs a mount".into(),
                env: state::Env::default(),
                extends: Vec::new(),
                agents_only: false,
                valid_for: Default::default(),
                setup: "echo 'no such directory' >&2; exit 3".into(),
            }];
            let agent = &mut this.state.projects[0].agents[0];
            agent.env_presets = vec!["needs a mount".into()];
        });

        start(&workspace, "/bin/true", cx);

        workspace.read_with(cx, |this, _| {
            let Status { message, level } = this.status.clone().expect("the refusal is shown");
            assert_eq!(level, log::Level::Error, "{message}");
            assert!(
                message.contains("needs a mount"),
                "names the environment: {message}"
            );
            assert!(
                message.contains("exited 3"),
                "says how it failed: {message}"
            );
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
        assert_eq!(
            reported(&workspace, cx).activity,
            Some(Activity::Done),
            "last one wins"
        );
        set(&workspace, None, cx);
        assert_eq!(reported(&workspace, cx).activity, None, "unset");

        set(&workspace, Some(Activity::Done), cx);
        start(&workspace, "sleep 30", cx);
        assert_eq!(reported(&workspace, cx).activity, None, "started again");

        set(&workspace, Some(Activity::Done), cx);
        workspace.update(cx, |this, cx| {
            let record = this.state.agent("a1").unwrap().clone();
            this.teardown_agent(&record, cx)
        });
        assert_eq!(reported(&workspace, cx).activity, None, "torn down");
    }

    /// With the setting on, a finished turn moves the agent's project to the
    /// top; with it off, or for word that is no turn ending, nothing moves.
    #[gpui::test]
    fn a_finished_turn_raises_the_project(cx: &mut gpui::TestAppContext) {
        let _ptys = crate::terminal::tests::RealPtys::allow(&cx.executor());
        let (workspace, cx) = one_agent(cx);
        workspace.update(cx, |this, _| {
            this.state
                .projects
                .insert(0, ProjectRecord::new(PathBuf::from("/other")));
        });
        let first = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |this, _| this.state.projects[0].path.clone())
        };
        start(&workspace, "sleep 30", cx);

        set(&workspace, Some(Activity::Working), cx);
        set(&workspace, Some(Activity::Done), cx);
        assert_eq!(first(cx), PathBuf::from("/other"), "off by default");

        workspace.update(cx, |this, _| {
            this.state.settings.raise_project_on_turn_finish = true
        });
        set(&workspace, None, cx);
        set(&workspace, Some(Activity::Done), cx);
        assert_eq!(first(cx), PathBuf::from("/other"), "no turn was running");

        set(&workspace, Some(Activity::Working), cx);
        assert_eq!(
            first(cx),
            PathBuf::from("/other"),
            "a turn starting is no news"
        );
        set(&workspace, Some(Activity::Done), cx);
        assert_eq!(first(cx), PathBuf::from("/repo"), "raised");
    }

    /// Everything `host` delivers, recorded by a handler that also reads
    /// harmonium through the host, which it may: it runs after the update.
    fn listen(
        workspace: &Entity<Workspace>,
        cx: &mut gpui::VisualTestContext,
    ) -> (
        std::rc::Rc<std::cell::RefCell<Vec<WorkspaceEvent>>>,
        gpui::Subscription,
    ) {
        let heard = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let host = crate::extension::Host::new(workspace.downgrade());
        let record = heard.clone();
        let subscription = cx.update(|_, cx| {
            host.clone().subscribe(cx, move |event, cx| {
                // What the event says is already what the host reports.
                if let WorkspaceEvent::ActivityChanged { agent, activity } = event {
                    let reported = host.agent(agent, cx).and_then(|info| info.activity);
                    assert_eq!(reported, *activity, "heard before the update was over");
                }
                if let WorkspaceEvent::AgentRemoved { agent } = event {
                    assert!(
                        !host.has_agent(agent, cx),
                        "heard before the agent was gone"
                    );
                }
                host.agents(cx);
                record.borrow_mut().push(event.clone());
            })
        });
        (heard, subscription)
    }

    /// Extensions hear each change once, whoever made it (another
    /// extension, or the session starting), and nothing that changes
    /// nothing.
    #[gpui::test]
    fn extensions_hear_every_change_of_activity(cx: &mut gpui::TestAppContext) {
        let _ptys = crate::terminal::tests::RealPtys::allow(&cx.executor());
        let (workspace, cx) = one_agent(cx);
        let (heard, _subscription) = listen(&workspace, cx);
        set(&workspace, Some(Activity::Done), cx);
        start(&workspace, "sleep 30", cx);
        set(&workspace, Some(Activity::Working), cx);
        set(&workspace, Some(Activity::Working), cx);
        set(&workspace, Some(Activity::Done), cx);
        start(&workspace, "sleep 30", cx);
        let changed = |activity| WorkspaceEvent::ActivityChanged {
            agent: "a1".into(),
            activity,
        };
        assert_eq!(
            *heard.borrow(),
            [
                changed(Some(Activity::Working)),
                changed(Some(Activity::Done)),
                changed(None)
            ],
            "not running, then working, done, and cleared by the restart"
        );
    }

    /// Removing an agent is heard once it is gone, and so are a rename and
    /// a new agent.
    #[gpui::test]
    fn extensions_hear_agents_come_change_and_go(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = one_agent(cx);
        let (heard, _subscription) = listen(&workspace, cx);
        let a1: AgentId = "a1".into();
        workspace.update(cx, |this, cx| {
            this.commit_inline_edit(&EditTarget::Agent(a1.clone()), "renamed", cx);
            this.commit_inline_edit(&EditTarget::Agent(a1.clone()), "renamed", cx);
        });
        workspace
            .update(cx, |this, cx| this.remove_agent(&a1, cx))
            .unwrap();
        assert_eq!(
            *heard.borrow(),
            [
                WorkspaceEvent::AgentChanged { agent: a1.clone() },
                WorkspaceEvent::AgentRemoved { agent: a1 },
            ],
            "the second rename changed nothing"
        );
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
            assert!(
                std::time::Instant::now() < deadline,
                "the session never exited"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
            cx.run_until_parked();
        }
        cx.run_until_parked();
        assert_eq!(reported(&workspace, cx).activity, None);
    }

    /// An extension giving agents one tab, `notes`, shown while `shown`
    /// says so.
    struct Notes {
        shown: std::rc::Rc<std::cell::Cell<bool>>,
    }
    struct Blank;
    impl Render for Blank {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }
    struct Focused(gpui::FocusHandle);
    impl Render for Focused {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .track_focus(&self.0)
                .debug_selector(|| "notes-view".into())
        }
    }
    impl Extension for Notes {
        fn agent_tab_kinds(&self) -> Vec<AgentTabKind> {
            let shown = self.shown.clone();
            vec![AgentTabKind {
                id: "notes".into(),
                label: Box::new(move |_, _| {
                    shown.get().then(|| TabLabel {
                        title: "Notes".into(),
                        badge: Some(2),
                        attention: true,
                    })
                }),
                open: Box::new(|_, _, cx| {
                    let focus = cx.focus_handle();
                    crate::extension::TabView {
                        view: cx.new(|_| Focused(focus.clone())).into(),
                        focus: Some(focus),
                        edits: None,
                        search: None,
                    }
                }),
            }]
        }
    }

    /// The agent's tab row: its session, its shell tabs with their close
    /// buttons, an extension's tab with its badge, and the "+".
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn the_tab_row_draws_every_kind_of_tab(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = one_agent(cx);
        let shown = std::rc::Rc::new(std::cell::Cell::new(true));
        workspace.update(cx, |this, _| {
            this.register_extension(Notes {
                shown: shown.clone(),
            });
            this.unspawned_terminals = Some(Vec::new());
            this.state.agent_mut("a1").unwrap().terminals = ["t1", "t2"]
                .map(|id| TerminalTabRecord {
                    id: id.into(),
                    name: id.into(),
                    cwd: None,
                })
                .into();
        });
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.select_agent(&"a1".into(), window, cx))
        });
        cx.run_until_parked();
        let drawn = |cx: &mut gpui::VisualTestContext, what: &'static str| cx.debug_bounds(what);
        let agent = drawn(cx, "tab:agent").expect("the session tab");
        let t1 = drawn(cx, "tab:t1").expect("a shell tab");
        let t2 = drawn(cx, "tab:t2").expect("the other shell tab");
        let notes = drawn(cx, "tab:ext:notes").expect("the extension's tab");
        let add = drawn(cx, "add-terminal-tab").expect("the +");
        let xs = [agent, t1, t2, notes, add].map(|bounds| bounds.origin.x);
        assert!(xs.is_sorted(), "out of order: {xs:?}");
        assert!(drawn(cx, "close:t1").is_some() && drawn(cx, "close:t2").is_some());
        assert!(
            drawn(cx, "tab-badge").is_some(),
            "the extension tab's badge"
        );

        shown.set(false);
        workspace.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert!(
            drawn(cx, "tab:ext:notes").is_none(),
            "a tab its extension took away"
        );
    }

    /// Extension tabs move along the row like shell tabs, and keep their
    /// place while their extension has them hidden; the session stays first.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn an_extension_tab_moves_among_the_shell_tabs(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = one_agent(cx);
        let shown = std::rc::Rc::new(std::cell::Cell::new(true));
        workspace.update(cx, |this, _| {
            this.register_extension(Notes {
                shown: shown.clone(),
            });
            this.unspawned_terminals = Some(Vec::new());
            this.state.agent_mut("a1").unwrap().terminals = ["t1", "t2"]
                .map(|id| TerminalTabRecord {
                    id: id.into(),
                    name: id.into(),
                    cwd: None,
                })
                .into();
        });
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.select_agent(&"a1".into(), window, cx))
        });
        let a1 = "a1".to_string();
        let order = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |this, cx| {
                this.tab_order(this.state.agent("a1").unwrap(), cx)
            })
        };

        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.move_tab(
                    &a1,
                    "ext:notes",
                    Place::Bar { pane: 0, index: 1 },
                    window,
                    cx,
                )
            })
        });
        assert_eq!(order(cx), ["ext:notes", "t1", "t2"]);
        cx.run_until_parked();
        let xs = ["tab:agent", "tab:ext:notes", "tab:t1", "tab:t2"]
            .map(|what| cx.debug_bounds(what).expect(what).origin.x);
        assert!(xs.is_sorted(), "out of order: {xs:?}");

        // Hidden, it is skipped; the shells move without it, and it comes
        // back where it was.
        shown.set(false);
        assert_eq!(order(cx), ["t1", "t2"]);
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.move_tab(&a1, "t2", Place::Bar { pane: 0, index: 1 }, window, cx)
            })
        });
        shown.set(true);
        assert_eq!(order(cx), ["ext:notes", "t2", "t1"]);

        // A new shell lands after the shell it follows by default.
        workspace.update(cx, |this, _| {
            this.state
                .agent_mut("a1")
                .unwrap()
                .terminals
                .push(TerminalTabRecord {
                    id: "t3".into(),
                    name: "t3".into(),
                    cwd: None,
                });
        });
        assert_eq!(order(cx), ["ext:notes", "t2", "t3", "t1"]);
    }

    /// A tab split off goes into a pane of its own, beside the first.
    /// Dragged, it leaves its row for the pointer, carried at its size,
    /// and snaps into the other pane's row, where letting go leaves it; the
    /// pane it emptied goes.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn a_tab_split_off_is_dragged_back_into_the_other_panes_row(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = one_agent(cx);
        workspace.update(cx, |this, _| {
            this.unspawned_terminals = Some(Vec::new());
            this.state.agent_mut("a1").unwrap().terminals = ["t1", "t2"]
                .map(|id| TerminalTabRecord {
                    id: id.into(),
                    name: id.into(),
                    cwd: None,
                })
                .into();
        });
        let a1 = "a1".to_string();
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.select_agent(&a1, window, cx);
                this.split_tab(&a1, "t2", true, window, cx);
            })
        });
        cx.run_until_parked();
        let drawn = |cx: &mut gpui::VisualTestContext, what: &'static str| cx.debug_bounds(what);
        let panes = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |this, _| this.state.agent("a1").unwrap().panes.clone())
        };
        assert_eq!(panes(cx).len(), 2);
        let (t1, t2) = (drawn(cx, "tab:t1").unwrap(), drawn(cx, "tab:t2").unwrap());
        let first = drawn(cx, "pane-content-0")
            .expect("the first pane")
            .center();
        let own = drawn(cx, "pane-content-1")
            .expect("the second pane")
            .center();
        assert!(t2.origin.x > t1.right(), "not beside: {t1:?} {t2:?}");
        assert!(
            drawn(cx, "focused-pane:1").is_some(),
            "the keyboard went with it"
        );

        let modifiers = gpui::Modifiers::default();
        let held = |cx: &mut gpui::VisualTestContext, at: gpui::Point<Pixels>| {
            cx.simulate_mouse_move(at, gpui::MouseButton::Left, modifiers);
            cx.run_until_parked();
        };
        cx.simulate_mouse_down(t2.center(), gpui::MouseButton::Left, modifiers);
        held(cx, t2.center() + gpui::point(px(4.), px(0.)));
        // Well below every row, in the middle of its own pane: nowhere.
        held(cx, own);
        assert!(drawn(cx, "tab:t2").is_none(), "still in its row");
        let ghost = drawn(cx, "tab-ghost").expect("the tab at the pointer");
        assert_eq!(ghost.size, t2.size);
        // In the middle of the other: into it, at the end of its row.
        held(cx, first);
        assert!(
            drawn(cx, "into-pane").is_some(),
            "where it goes is not shown"
        );
        assert!(drawn(cx, "tab:t2").unwrap().origin.x > t1.right() - px(1.));

        // Over the right half of t1: into the first row, after it.
        let over = gpui::point(t1.center().x + t1.size.width / 4., t1.center().y);
        held(cx, over);
        assert!(drawn(cx, "tab-ghost").is_none(), "drawn twice");
        let previewed = drawn(cx, "tab:t2").expect("snapped into the row");
        assert!(previewed.origin.x >= t1.right() - px(1.));
        assert_eq!(panes(cx).len(), 2, "the preview wrote to state");

        cx.simulate_mouse_up(over, gpui::MouseButton::Left, modifiers);
        cx.run_until_parked();
        assert!(panes(cx).is_empty(), "the emptied pane stayed");
        let order = workspace.read_with(cx, |this, cx| {
            this.tab_order(this.state.agent("a1").unwrap(), cx)
        });
        assert_eq!(order, ["t1", "t2"]);

        // Dropped on a pane's right edge: a pane of its own there.
        let t1 = drawn(cx, "tab:t1").unwrap();
        let content = drawn(cx, "pane-content-0").expect("the pane's content");
        let edge = gpui::point(content.right() - px(10.), content.center().y);
        cx.simulate_mouse_down(t1.center(), gpui::MouseButton::Left, modifiers);
        held(cx, t1.center() + gpui::point(px(4.), px(0.)));
        held(cx, edge);
        assert!(
            drawn(cx, "split-right").is_some(),
            "where it goes is not shown"
        );
        assert!(drawn(cx, "tab-ghost").is_some());
        cx.simulate_mouse_up(edge, gpui::MouseButton::Left, modifiers);
        cx.run_until_parked();
        let tabs: Vec<Vec<String>> = panes(cx).into_iter().map(|pane| pane.tabs).collect();
        assert_eq!(tabs, [vec!["a1", "t2"], vec!["t1"]]);
        assert!(drawn(cx, "tab:t1").unwrap().origin.x > drawn(cx, "tab:t2").unwrap().right());
    }

    /// `a1` with the shells t1 and t2 and the Notes tab, its view split as
    /// `panes` says, opened as it would be after a restart.
    fn split_agent<'a>(
        cx: &'a mut gpui::TestAppContext,
        panes: &[&[&str]],
    ) -> (
        Entity<Workspace>,
        std::rc::Rc<std::cell::Cell<bool>>,
        &'a mut gpui::VisualTestContext,
    ) {
        let (workspace, cx) = one_agent(cx);
        let shown = std::rc::Rc::new(std::cell::Cell::new(true));
        workspace.update(cx, |this, _| {
            this.register_extension(Notes {
                shown: shown.clone(),
            });
            this.unspawned_terminals = Some(Vec::new());
            let record = this.state.agent_mut("a1").unwrap();
            record.terminals = ["t1", "t2"]
                .map(|id| TerminalTabRecord {
                    id: id.into(),
                    name: id.into(),
                    cwd: None,
                })
                .into();
            record.panes = (panes.iter())
                .map(|tabs| state::PaneRecord {
                    tabs: tabs.iter().map(|id| id.to_string()).collect(),
                    share: 1.,
                })
                .collect();
        });
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.select_agent(&"a1".into(), window, cx))
        });
        cx.run_until_parked();
        (workspace, shown, cx)
    }

    /// Each pane shows a tab, opened if it is an extension's, and a tab
    /// moved, wherever to, is shown with the keyboard. The keyboard stays
    /// in a pane whose tab closes, and what is added goes where it is.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn every_pane_shows_a_tab_and_the_keyboard_follows_what_is_moved(
        cx: &mut gpui::TestAppContext,
    ) {
        let (workspace, _shown, cx) = split_agent(cx, &[&["a1", "t1", "t2"], &["ext:notes"]]);
        let a1 = "a1".to_string();
        let drawn = |cx: &mut gpui::VisualTestContext, what: &'static str| cx.debug_bounds(what);
        assert!(
            drawn(cx, "notes-view").is_some(),
            "a pane shows a tab never clicked"
        );
        assert!(drawn(cx, "focused-pane:0").is_some());
        let active = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |this, cx| this.active_tab(&a1, cx))
        };
        let pane_of = |cx: &mut gpui::VisualTestContext, tab: &str| {
            workspace.read_with(cx, |this, cx| {
                this.panes(this.state.agent("a1").unwrap(), cx).pane_of(tab)
            })
        };
        let move_tab = |cx: &mut gpui::VisualTestContext, tab: &'static str, place| {
            cx.update(|window, cx| {
                workspace.update(cx, |this, cx| this.move_tab(&a1, tab, place, window, cx))
            });
            cx.run_until_parked();
        };

        // Into the other pane, and into the pane with the keyboard.
        move_tab(cx, "t2", Place::Bar { pane: 1, index: 0 });
        assert_eq!(active(cx), "t2");
        assert!(drawn(cx, "focused-pane:1").is_some());
        assert!(drawn(cx, "notes-view").is_none(), "t2 is not what it shows");
        move_tab(cx, "t1", Place::Bar { pane: 1, index: 9 });
        assert_eq!(active(cx), "t1");

        // Its tab closed, the keyboard stays in the pane.
        workspace.update(cx, |this, cx| {
            this.remove_terminal_tab(a1.clone(), "t1".into(), cx)
        });
        assert_eq!(active(cx), "t2");

        // "+" in a pane adds the shell there, and a file opened goes to the
        // pane with the keyboard, then leaves no trace.
        cx.run_until_parked();
        let add = drawn(cx, "add-terminal-tab:1").expect("the second pane's +");
        cx.simulate_click(add.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        let shell = active(cx);
        assert_eq!(pane_of(cx, &shell), Some(1));
        let opened = cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                let view = cx.new(|_| Blank).into();
                let view = extension::TabView {
                    view,
                    focus: None,
                    edits: None,
                    search: None,
                };
                this.open_tab(&a1, "f.png".into(), view, window, cx)
            })
        });
        let opened = opened.expect("a tab");
        assert_eq!(pane_of(cx, &opened), Some(1));
        let saved = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |this, _| {
                serde_json::to_string(&this.state.agent("a1").unwrap().panes).unwrap()
            })
        };
        assert!(!saved(cx).contains(OPENED_TAB_PREFIX), "{}", saved(cx));
        workspace.update(cx, |this, cx| this.close_opened_tab(&a1, &opened, cx));
        let kept = workspace.read_with(cx, |this, _| this.state.agent("a1").unwrap().panes.clone());
        assert!(kept.iter().all(|pane| !pane.tabs.contains(&opened)));

        // The pane's last tabs closed, the view is whole again.
        for tab in ["ext:notes", "t2", &shell] {
            let tab = tab.to_string();
            move_tab_owned(&workspace, cx, &tab);
        }
        assert!(workspace.read_with(cx, |this, _| this
            .state
            .agent("a1")
            .unwrap()
            .panes
            .is_empty()));
        assert!(drawn(cx, "pane-content-1").is_none());
    }

    /// Move `a1`'s tab `tab` to the end of its first pane.
    fn move_tab_owned(workspace: &Entity<Workspace>, cx: &mut gpui::VisualTestContext, tab: &str) {
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                let place = Place::Bar {
                    pane: 0,
                    index: usize::MAX,
                };
                this.move_tab(&"a1".into(), tab, place, window, cx)
            })
        });
        cx.run_until_parked();
    }

    /// An extension's tab alone in a pane takes the pane with it while it
    /// is hidden, and the keyboard goes to a tab that is there.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn a_hidden_tab_takes_its_pane_and_not_the_keyboard_with_it(cx: &mut gpui::TestAppContext) {
        let (workspace, shown, cx) = split_agent(cx, &[&["a1", "t1", "t2"], &["ext:notes"]]);
        let a1 = "a1".to_string();
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.show_tab(a1.clone(), "ext:notes".into(), window, cx)
            })
        });
        shown.set(false);
        workspace.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert!(cx.debug_bounds("pane-content-1").is_none());
        let active = workspace.read_with(cx, |this, cx| this.active_tab(&a1, cx));
        assert_eq!(active, "a1");

        shown.set(true);
        workspace.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("pane-content-1").is_some(),
            "it came back alone"
        );
        assert!(cx.debug_bounds("notes-view").is_some());
    }

    /// A tab brought into a row lands beside the tab it is over, on the
    /// side of the half it is over, and escape gives up on the drag.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn a_tab_entering_a_row_lands_where_the_pointer_is(cx: &mut gpui::TestAppContext) {
        let (workspace, _shown, cx) = split_agent(cx, &[&["a1", "t1", "t2"], &["ext:notes"]]);
        let drawn = |cx: &mut gpui::VisualTestContext, what: &'static str| {
            cx.debug_bounds(what)
                .unwrap_or_else(|| panic!("{what} not drawn"))
        };
        let (t1, t2, notes) = (
            drawn(cx, "tab:t1"),
            drawn(cx, "tab:t2"),
            drawn(cx, "tab:ext:notes"),
        );
        let modifiers = gpui::Modifiers::default();
        let held = |cx: &mut gpui::VisualTestContext, at: gpui::Point<Pixels>| {
            cx.simulate_mouse_move(at, gpui::MouseButton::Left, modifiers);
            cx.run_until_parked();
        };
        cx.simulate_mouse_down(notes.center(), gpui::MouseButton::Left, modifiers);
        held(cx, notes.center() + gpui::point(px(4.), px(0.)));
        // Straight onto the right half of t1, which is not the row's last.
        held(cx, gpui::point(t1.right() - px(3.), t1.center().y));
        let at = drawn(cx, "tab:ext:notes").origin.x;
        assert!(
            at >= t1.right() - px(1.) && at < drawn(cx, "tab:t2").origin.x,
            "not after t1"
        );
        assert!(
            t2.origin.x < drawn(cx, "tab:t2").origin.x,
            "t2 did not make room"
        );

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(!cx.update(|_, cx| cx.has_active_drag()), "still dragging");
        assert_eq!(
            drawn(cx, "tab:ext:notes").origin.x,
            notes.origin.x,
            "not put back"
        );
        let panes = workspace.read_with(cx, |this, _| this.state.agent("a1").unwrap().panes.len());
        assert_eq!(panes, 2);
    }

    /// Splitting a lone tab opens a new shell beside it. Dragging the
    /// divider between panes resizes them, and the widths are kept.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn splitting_a_lone_tab_opens_a_shell_and_the_divider_resizes_the_panes(
        cx: &mut gpui::TestAppContext,
    ) {
        let (workspace, cx) = one_agent(cx);
        workspace.update(cx, |this, _| this.unspawned_terminals = Some(Vec::new()));
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.select_agent(&"a1".into(), window, cx))
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.split_tab(&"a1".into(), "a1", true, window, cx)
            })
        });
        cx.run_until_parked();
        let shell = workspace.read_with(cx, |this, cx| this.active_tab("a1", cx));
        assert_ne!(shell, "a1", "no shell was opened");
        let tabs = workspace.read_with(cx, |this, cx| {
            this.panes(this.state.agent("a1").unwrap(), cx)
                .tabs()
                .to_vec()
        });
        assert_eq!(tabs, [vec!["a1".to_string()], vec![shell]]);

        let width = |cx: &mut gpui::VisualTestContext, pane: &'static str| {
            cx.debug_bounds(pane).expect(pane).size.width
        };
        let before = width(cx, "pane-content-0");
        assert!(
            (before - width(cx, "pane-content-1")).abs() < px(1.),
            "not even"
        );
        let divider = cx.debug_bounds("pane-divider:0").expect("the divider");
        let modifiers = gpui::Modifiers::default();
        cx.simulate_mouse_down(divider.center(), gpui::MouseButton::Left, modifiers);
        for dx in [4., 100.] {
            let at = divider.center() + gpui::point(px(dx), px(0.));
            cx.simulate_mouse_move(at, gpui::MouseButton::Left, modifiers);
            cx.run_until_parked();
        }
        let at = divider.center() + gpui::point(px(100.), px(0.));
        cx.simulate_mouse_up(at, gpui::MouseButton::Left, modifiers);
        cx.run_until_parked();
        let after = width(cx, "pane-content-0");
        assert!(
            (after - before - px(100.)).abs() < px(1.),
            "{before:?} to {after:?}"
        );
        let shares = workspace.read_with(cx, |this, _| {
            let panes = &this.state.agent("a1").unwrap().panes;
            panes.iter().map(|pane| pane.share).collect::<Vec<_>>()
        });
        assert!(shares[0] > shares[1], "not kept: {shares:?}");
    }

    /// Let go of a tab away from every row and edge, and nothing moves.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn a_tab_let_go_nowhere_stays_where_it_was(cx: &mut gpui::TestAppContext) {
        let (workspace, _shown, cx) = split_agent(cx, &[&["a1", "t1"], &["t2", "ext:notes"]]);
        let before = workspace.read_with(cx, |this, _| this.state.agent("a1").unwrap().clone());
        let t1 = cx.debug_bounds("tab:t1").unwrap();
        let content = cx.debug_bounds("pane-content-0").unwrap();
        let modifiers = gpui::Modifiers::default();
        cx.simulate_mouse_down(t1.center(), gpui::MouseButton::Left, modifiers);
        for at in [t1.center() + gpui::point(px(4.), px(0.)), content.center()] {
            cx.simulate_mouse_move(at, gpui::MouseButton::Left, modifiers);
            cx.run_until_parked();
        }
        cx.simulate_mouse_up(content.center(), gpui::MouseButton::Left, modifiers);
        cx.run_until_parked();
        workspace.read_with(cx, |this, _| {
            let after = this.state.agent("a1").unwrap();
            assert_eq!(after.panes, before.panes);
            assert_eq!(after.tab_order, before.tab_order);
            assert!(this.drag_target.is_none());
        });
        assert!(cx.debug_bounds("tab:t1").is_some());
    }

    #[gpui::test]
    fn an_extension_tab_is_opened_when_selected_and_kept_until_its_agent_goes(
        cx: &mut gpui::TestAppContext,
    ) {
        let (workspace, cx) = test_window(cx);
        let shown = std::rc::Rc::new(std::cell::Cell::new(false));
        workspace.update(cx, |this, _| {
            this.register_extension(Notes {
                shown: shown.clone(),
            });
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.agents.push(agent("a1", None));
            this.state.projects.push(project);
        });
        let a1: AgentId = "a1".into();
        let tabs = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |this, cx| {
                this.extension_tabs(&"a1".to_string(), cx)
                    .map(|(kind, _)| kind.id.to_string())
                    .collect::<Vec<_>>()
            })
        };
        // The views the workspace keeps: one per tab opened.
        let views = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |this, _| {
                this.extension_views
                    .values()
                    .map(|tab| tab.view.entity_id())
                    .collect::<Vec<_>>()
            })
        };

        // A label that says None is no tab: there is nothing to select.
        assert!(tabs(cx).is_empty());
        let host = extension::Host::new(workspace.downgrade());
        cx.update(|window, cx| host.select_tab(&a1, "notes", window, cx));
        assert!(
            views(cx).is_empty(),
            "a tab the agent does not have was opened"
        );
        assert_eq!(
            workspace.read_with(cx, |this, _| this.selected.clone()),
            None
        );

        // Drawing does not open it; selecting it does, once.
        shown.set(true);
        assert_eq!(tabs(cx), ["notes"]);
        cx.run_until_parked();
        assert!(views(cx).is_empty(), "opened before it was selected");
        cx.update(|window, cx| host.select_tab(&a1, "notes", window, cx));
        let opened = views(cx);
        assert_eq!(opened.len(), 1, "selecting it did not open it");
        cx.update(|window, cx| host.select_tab(&a1, "notes", window, cx));
        assert_eq!(views(cx), opened, "opened again rather than kept");
        workspace.read_with(cx, |this, cx| {
            assert_eq!(
                this.selected.as_ref(),
                Some(&a1),
                "the agent is not selected"
            );
            assert_eq!(
                this.active_tab(&a1, cx),
                format!("{EXTENSION_TAB_PREFIX}notes")
            );
            assert!(this.extension_view(&a1, "notes", cx).is_some());
        });
        // The keyboard is the tab's own, not the workspace's.
        cx.update(|window, cx| {
            let view = workspace.read(cx).extension_view(&a1, "notes", cx).unwrap();
            let focus = view.downcast::<Focused>().unwrap().read(cx).0.clone();
            assert!(focus.is_focused(window), "the tab has no keyboard");
        });

        // A tab that has gone away while selected leaves the pane to the
        // session; its view is still kept for when it comes back.
        shown.set(false);
        workspace.read_with(cx, |this, cx| {
            assert!(this.extension_view(&a1, "notes", cx).is_none());
            assert_eq!(this.extension_views.len(), 1);
        });

        workspace
            .update(cx, |this, cx| this.remove_agent(&a1, cx))
            .unwrap();
        workspace.read_with(cx, |this, _| {
            assert!(
                this.extension_views.is_empty(),
                "the view outlived its agent"
            )
        });
    }

    /// A tab that pages, as a file shown is: rows enough for a few screens.
    struct Paged {
        focus: gpui::FocusHandle,
        scroll: ScrollHandle,
    }

    impl Render for Paged {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let rows = div()
                .id("paged")
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .children((0..500).map(|row| div().child(format!("row {row}"))));
            crate::paging::pages(
                div().size_full().track_focus(&self.focus),
                self.scroll.clone(),
                cx.entity_id(),
            )
            .child(rows)
        }
    }

    /// Page Up and Down page the tab on screen: from the keyboard it is
    /// given as it is shown, and from the sidebar's filter, which keeps the
    /// keyboard.
    #[gpui::test]
    fn the_tab_on_screen_pages_wherever_the_keyboard_is(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.agents.push(agent("a1", None));
            this.state.projects.push(project);
            this.unspawned_terminals = Some(Vec::new());
        });
        let a1: AgentId = "a1".into();
        cx.update(|window, cx| workspace.update(cx, |this, cx| this.select_agent(&a1, window, cx)));
        let host = extension::Host::new(workspace.downgrade());
        let scroll = ScrollHandle::new();
        let kept = scroll.clone();
        cx.update(|window, cx| {
            let view = cx.new(|cx| Paged {
                focus: cx.focus_handle(),
                scroll: kept,
            });
            let focus = Some(view.read(cx).focus.clone());
            let view = extension::TabView {
                view: view.into(),
                focus,
                edits: None,
                search: None,
            };
            host.open_tab(&a1, "notes.md".into(), view, window, cx)
        })
        .expect("a tab");
        cx.run_until_parked();
        let top = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            -scroll.offset().y
        };
        let screen = scroll.bounds().size.height;
        assert!(screen > px(0.), "the tab was never drawn");

        cx.simulate_keystrokes("pagedown");
        assert_eq!(top(cx), screen, "a screen down, from the tab's own focus");

        let filter = workspace.read_with(cx, |this, cx| this.filter.focus_handle(cx));
        cx.update(|window, cx| window.focus(&filter, cx));
        cx.simulate_keystrokes("pagedown pagedown pageup");
        assert_eq!(top(cx), screen * 2., "paged from the sidebar's filter");
        assert!(
            cx.update(|window, _| filter.is_focused(window)),
            "the keyboard was taken out of the filter"
        );
    }

    gpui::actions!(searched_tab, [FindHere]);

    /// A tab whose text can be searched, counting the two ways it can be
    /// asked: its own key binding, and the workspace routing the app's
    /// shortcut to it.
    struct Searched {
        focus: gpui::FocusHandle,
        asked: usize,
        by_key: usize,
    }

    impl Render for Searched {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .key_context("Searched")
                .track_focus(&self.focus)
                .on_action(cx.listener(|this, _: &FindHere, _, _| this.by_key += 1))
                .child(format!("asked {}", self.asked))
        }
    }

    impl extension::Searchable for Searched {
        fn find(&mut self, _: &mut Window, cx: &mut Context<Self>) {
            self.asked += 1;
            cx.notify();
        }
    }

    /// The chord the app binds its search to, and the one a file tab binds its
    /// find bar to, are the same keys on macOS (`cmd-f`) and differ on Linux.
    /// A tab that has the keyboard has to answer it itself: the workspace must
    /// not take the key to search a scrollback that is not on screen, which is
    /// what left a user with "No terminal to search" over an open document.
    #[gpui::test]
    fn a_tab_holding_the_keyboard_answers_its_own_search_key(cx: &mut gpui::TestAppContext) {
        use std::rc::Rc;

        // As `main` binds the app's shortcut, and an extension then binds its
        // own, on the same keys, for its own context.
        cx.update(|cx| {
            cx.bind_keys([gpui::KeyBinding::new(
                crate::platform::keys::SEARCH_TERMINAL,
                crate::SearchTerminal,
                Some("!Input"),
            )]);
            cx.bind_keys([gpui::KeyBinding::new(
                crate::platform::keys::FIND,
                FindHere,
                Some("Searched"),
            )]);
        });
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.agents.push(agent("a1", None));
            this.state.projects.push(project);
            this.unspawned_terminals = Some(Vec::new());
        });
        let a1: AgentId = "a1".into();
        cx.update(|window, cx| workspace.update(cx, |this, cx| this.select_agent(&a1, window, cx)));
        let host = extension::Host::new(workspace.downgrade());
        let kept = Rc::new(std::cell::RefCell::new(None));
        let hold = kept.clone();
        cx.update(|window, cx| {
            let view = cx.new(|cx| Searched {
                focus: cx.focus_handle(),
                asked: 0,
                by_key: 0,
            });
            *hold.borrow_mut() = Some(view.clone());
            let tab = extension::TabView {
                focus: Some(view.read(cx).focus.clone()),
                search: Some(extension::TabSearch::of(&view)),
                view: view.into(),
                edits: None,
            };
            host.open_tab(&a1, "a.md".into(), tab, window, cx)
        });
        cx.run_until_parked();
        let view = kept.borrow().clone().expect("the view");
        let counts = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |view, _| (view.by_key, view.asked))
        };

        // The keyboard is in the tab: its own binding answers, and the
        // workspace never sees the key.
        cx.update(|window, cx| {
            let focus = view.read(cx).focus.clone();
            window.focus(&focus, cx)
        });
        cx.simulate_keystrokes(crate::platform::keys::FIND);
        assert_eq!(
            counts(cx),
            (1, 0),
            "the workspace took the key from the tab"
        );

        // The keyboard is elsewhere: the app's shortcut reaches the tab on
        // screen rather than complaining about a terminal.
        cx.update(|window, cx| {
            let focus = workspace.read(cx).focus_handle.clone();
            window.focus(&focus, cx)
        });
        cx.simulate_keystrokes(crate::platform::keys::FIND);
        assert_eq!(counts(cx), (1, 1), "the tab on screen was not searched");
    }

    /// A search shortcut in a split: the file on screen is in the pane that
    /// does not have the keyboard, which is what left a user with "No terminal
    /// to search" over an open document. The workspace has to look past the
    /// active tab to what the panes show, and a tab that does hold the keyboard
    /// still answers the chord itself.
    #[gpui::test]
    fn the_search_key_reaches_a_file_in_another_pane(cx: &mut gpui::TestAppContext) {
        use std::rc::Rc;

        // The app's shortcut, and the binding a file tab puts on the same keys
        // for its own context, as `main` and an extension install them.
        cx.update(|cx| {
            cx.bind_keys([gpui::KeyBinding::new(
                crate::platform::keys::SEARCH_TERMINAL,
                crate::SearchTerminal,
                Some("!Input"),
            )]);
            cx.bind_keys([gpui::KeyBinding::new(
                crate::platform::keys::FIND,
                FindHere,
                Some("Searched"),
            )]);
        });
        let (workspace, cx) = one_agent(cx);
        workspace.update(cx, |this, _| this.unspawned_terminals = Some(Vec::new()));
        let a1: AgentId = "a1".into();
        cx.update(|window, cx| workspace.update(cx, |this, cx| this.select_agent(&a1, window, cx)));
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.split_tab(&a1, "a1", true, window, cx))
        });
        cx.run_until_parked();

        let host = extension::Host::new(workspace.downgrade());
        let kept = Rc::new(std::cell::RefCell::new(None));
        let hold = kept.clone();
        let file = cx
            .update(|window, cx| {
                let view = cx.new(|cx| Searched {
                    focus: cx.focus_handle(),
                    asked: 0,
                    by_key: 0,
                });
                *hold.borrow_mut() = Some(view.clone());
                let tab = extension::TabView {
                    focus: Some(view.read(cx).focus.clone()),
                    search: Some(extension::TabSearch::of(&view)),
                    view: view.into(),
                    edits: None,
                };
                host.open_tab(&a1, "a.md".into(), tab, window, cx)
            })
            .expect("a tab");
        cx.run_until_parked();
        let view = kept.borrow().clone().expect("the view");
        let counts = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |view, _| (view.by_key, view.asked))
        };

        // The file, and the pane that shows it, stay on screen while the
        // keyboard goes back to the agent's own tab — which has no terminal
        // here, as the session was never started.
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.show_tab(a1.clone(), "a1".into(), window, cx)
            })
        });
        cx.run_until_parked();
        workspace.read_with(cx, |this, cx| {
            assert_eq!(this.active_tab("a1", cx), "a1", "the keyboard moved");
            let shown: Vec<String> = (this
                .panes(this.state.agent("a1").unwrap(), cx)
                .tabs()
                .iter())
            .filter_map(|tabs| this.pane_tab("a1", tabs))
            .collect();
            assert!(shown.contains(&file), "the file left the screen: {shown:?}");
        });

        // So the shortcut has to find it in the other pane, and give it the
        // keyboard, since its bar is where the typing goes.
        cx.simulate_keystrokes(crate::platform::keys::SEARCH_TERMINAL);
        assert_eq!(
            counts(cx),
            (0, 1),
            "the file in the other pane was not searched"
        );
        let focused = cx.update(|window, cx| view.read(cx).focus.is_focused(window));
        assert!(focused, "the keyboard stayed out of the tab");

        // With the keyboard in the tab, its own binding answers the same chord
        // and the workspace never sees it.
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.show_tab(a1.clone(), file.clone(), window, cx)
            })
        });
        cx.run_until_parked();
        cx.simulate_keystrokes(crate::platform::keys::SEARCH_TERMINAL);
        assert_eq!(counts(cx), (1, 1), "the tab did not answer its own key");
    }

    /// The app's search shortcut searches the tab on screen, whatever has the
    /// keyboard; a tab with nothing to search is what leaves the message.
    #[gpui::test]
    fn the_search_key_searches_what_is_on_screen(cx: &mut gpui::TestAppContext) {
        use std::rc::Rc;

        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.agents.push(agent("a1", None));
            this.state.projects.push(project);
            this.unspawned_terminals = Some(Vec::new());
        });
        let a1: AgentId = "a1".into();
        cx.update(|window, cx| workspace.update(cx, |this, cx| this.select_agent(&a1, window, cx)));
        let host = extension::Host::new(workspace.downgrade());
        let kept = Rc::new(std::cell::RefCell::new(None));
        let hold = kept.clone();
        let tab = cx
            .update(|window, cx| {
                let view = cx.new(|cx| Searched {
                    focus: cx.focus_handle(),
                    asked: 0,
                    by_key: 0,
                });
                let (focus, search) = (
                    Some(view.read(cx).focus.clone()),
                    extension::TabSearch::of(&view),
                );
                *hold.borrow_mut() = Some(view.clone());
                let view = extension::TabView {
                    view: view.into(),
                    focus,
                    edits: None,
                    search: Some(search),
                };
                host.open_tab(&a1, "a.md".into(), view, window, cx)
            })
            .expect("a tab");
        cx.run_until_parked();
        let view = kept.borrow().clone().expect("the view");
        let asked = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |view, _| view.asked);

        // The keyboard is in the workspace, not the tab, and the key itself
        // is bound in `main`: what is asked here is what the app's search
        // shortcut does with the tab on screen.
        let search = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.dispatch_action(Box::new(crate::SearchTerminal), cx));
            cx.run_until_parked();
        };
        cx.update(|window, cx| {
            let focus = workspace.read(cx).focus_handle.clone();
            window.focus(&focus, cx)
        });
        search(cx);
        assert_eq!(asked(cx), 1, "the tab on screen was not searched");

        // A tab with no text to search — an image — is what leaves the
        // message, which used to say only that no terminal was open.
        cx.update(|window, cx| {
            let plain = cx.new(|cx| Searched {
                focus: cx.focus_handle(),
                asked: 0,
                by_key: 0,
            });
            let view = extension::TabView {
                focus: Some(plain.read(cx).focus.clone()),
                view: plain.into(),
                edits: None,
                search: None,
            };
            host.replace_tab(&a1, &tab, "b.png".into(), view, window, cx)
        });
        cx.run_until_parked();
        search(cx);
        workspace.read_with(cx, |this, _| {
            let said = this.status.as_ref().map(|status| status.message.clone());
            assert_eq!(said.as_deref(), Some("Nothing to search on screen"));
        });
        assert_eq!(asked(cx), 1, "a tab without search was asked anyway");
    }

    /// A view with edits of its own: `text` against what was `saved`.
    struct Draft {
        text: &'static str,
        saved: &'static str,
        /// Saving fails, as when the file changed meanwhile.
        fails: bool,
    }

    impl Render for Draft {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    impl extension::Unsaved for Draft {
        fn unsaved(&self, _: &App) -> bool {
            self.text != self.saved
        }
        fn save(&mut self, done: extension::SaveDone, _: &mut Window, cx: &mut Context<Self>) {
            if !self.fails {
                self.saved = self.text;
            }
            cx.notify();
            done(!self.fails, cx);
        }
    }

    /// A tab whose view has unsaved edits is marked, and its × asks: Don't
    /// save closes it as it is, Save closes it once saved, and only then;
    /// without edits it closes at once.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn closing_a_tab_with_unsaved_edits_asks_to_save_them(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.agents.push(agent("a1", None));
            this.state.projects.push(project);
            this.unspawned_terminals = Some(Vec::new());
        });
        let a1: AgentId = "a1".into();
        cx.update(|window, cx| workspace.update(cx, |this, cx| this.select_agent(&a1, window, cx)));
        let host = extension::Host::new(workspace.downgrade());
        let open = |fails: bool, cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                let draft = cx.new(|_| Draft {
                    text: "a",
                    saved: "a",
                    fails,
                });
                let view = extension::TabView {
                    edits: Some(extension::TabEdits::of(&draft)),
                    view: draft.clone().into(),
                    focus: None,
                    search: None,
                };
                let tab = host.open_tab(&a1, "plan.md".into(), view, window, cx);
                (draft, tab.expect("a tab"))
            })
        };
        let title = |tab: &str, cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |this, cx| {
                let tabs = this.opened_tabs.get("a1");
                let opened = tabs.and_then(|tabs| tabs.iter().find(|opened| opened.id == tab));
                opened.map(|opened| Workspace::opened_tab_title(opened, cx))
            })
        };
        let click = |what: String, cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            let what: &'static str = Box::leak(what.into_boxed_str());
            let at = cx
                .debug_bounds(what)
                .unwrap_or_else(|| panic!("{what} is not drawn"));
            cx.simulate_click(at.center(), gpui::Modifiers::default());
            cx.run_until_parked();
        };
        let edit = |draft: &Entity<Draft>, cx: &mut gpui::VisualTestContext| {
            draft.update(cx, |draft, cx| {
                draft.text = "b";
                cx.notify();
            });
            cx.run_until_parked();
        };

        let (draft, tab) = open(false, cx);
        assert_eq!(title(&tab, cx).as_deref(), Some("plan.md"));
        edit(&draft, cx);
        assert_eq!(title(&tab, cx).as_deref(), Some("\u{25cf} plan.md"));
        click(format!("close:{tab}"), cx);
        assert!(title(&tab, cx).is_some(), "closed without asking");
        click("dialog-cancel".into(), cx);
        assert!(title(&tab, cx).is_some(), "closed on Cancel");
        click(format!("close:{tab}"), cx);
        click("dialog-alternative".into(), cx);
        assert_eq!(title(&tab, cx), None, "left open on Don't save");
        assert_eq!(
            draft.read_with(cx, |draft, _| draft.saved),
            "a",
            "saved anyway"
        );

        let (draft, tab) = open(false, cx);
        edit(&draft, cx);
        click(format!("close:{tab}"), cx);
        click("dialog-submit".into(), cx);
        assert_eq!(draft.read_with(cx, |draft, _| draft.saved), "b");
        assert_eq!(title(&tab, cx), None, "left open once saved");

        let (draft, tab) = open(true, cx);
        edit(&draft, cx);
        click(format!("close:{tab}"), cx);
        click("dialog-submit".into(), cx);
        assert!(title(&tab, cx).is_some(), "closed though not saved");

        let (_, tab) = open(false, cx);
        click(format!("close:{tab}"), cx);
        assert_eq!(title(&tab, cx), None, "asked with nothing to save");
    }

    #[gpui::test]
    fn an_opened_tab_is_shown_until_closed_and_goes_with_its_agent(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.agents.push(agent("a1", None));
            project.agents.push(agent("a2", None));
            this.state.projects.push(project);
            this.unspawned_terminals = Some(Vec::new());
        });
        let (a1, a2): (AgentId, AgentId) = ("a1".into(), "a2".into());
        let host = extension::Host::new(workspace.downgrade());
        cx.update(|window, cx| workspace.update(cx, |this, cx| this.select_agent(&a2, window, cx)));
        let open = |cx: &mut gpui::VisualTestContext, agent: &AgentId| {
            cx.update(|window, cx| {
                let view = cx.new(|_| Blank).into();
                host.open_tab(agent, "shot.png".into(), view, window, cx)
            })
        };

        // Opened for an agent not on screen: it waits there as its shown
        // tab, and the user stays where they are.
        let first = open(cx, &a1).expect("a tab");
        let second = open(cx, &a1).expect("another tab");
        assert_ne!(first, second);
        workspace.read_with(cx, |this, cx| {
            assert_eq!(this.selected.as_ref(), Some(&a2), "the user was taken away");
            assert_eq!(this.active_tab(&a1, cx), second);
            assert_eq!(this.opened_tabs[&a1].len(), 2);
        });

        // Replaced in place: same tab, new view, shown again.
        workspace.update(cx, |this, _| {
            this.set_active_tab(&a1, a1.clone());
        });
        let replaced = cx.update(|window, cx| {
            let view = cx.new(|_| Blank).into();
            host.replace_tab(&a1, &first, "new.png".into(), view, window, cx)
        });
        assert!(replaced);
        workspace.read_with(cx, |this, cx| {
            assert_eq!(this.active_tab(&a1, cx), first);
            assert_eq!(this.opened_tabs[&a1].len(), 2, "replacing opened another");
            assert_eq!(
                this.opened_tab(&a1, &first).unwrap().title.as_ref(),
                "new.png"
            );
        });
        // Only the agent's own tabs.
        let elsewhere = cx.update(|window, cx| {
            let view = cx.new(|_| Blank).into();
            host.replace_tab(&a2, &first, "x".into(), view, window, cx)
        });
        assert!(!elsewhere, "replaced another agent's tab");

        // Unseen until on screen: coming to the agent sees the tab it
        // shows, clicking the other sees that one.
        workspace.read_with(cx, |this, cx| {
            assert!(this.opened_tabs[&a1].iter().all(|opened| opened.unseen));
            assert!(
                this.extension_row(&a1, cx).attention,
                "the agent's row does not say so"
            );
        });
        cx.update(|window, cx| workspace.update(cx, |this, cx| this.select_agent(&a1, window, cx)));
        workspace.read_with(cx, |this, cx| {
            assert!(
                !this.opened_tab(&a1, &first).unwrap().unseen,
                "shown but still unseen"
            );
            assert!(this.opened_tab(&a1, &second).unwrap().unseen);
            assert!(this.extension_row(&a1, cx).attention);
        });
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.show_tab(a1.clone(), second.clone(), window, cx)
            })
        });
        workspace.read_with(cx, |this, cx| {
            assert!(
                !this.extension_row(&a1, cx).attention,
                "everything seen but still marked"
            );
        });
        // Replaced while on screen: seen at once.
        cx.update(|window, cx| {
            let view = cx.new(|_| Blank).into();
            host.replace_tab(&a1, &second, "newer.png".into(), view, window, cx)
        });
        workspace.read_with(cx, |this, _| {
            assert!(!this.opened_tab(&a1, &second).unwrap().unseen);
        });

        workspace.update(cx, |this, _| {
            this.set_active_tab(&a1, second.clone());
        });

        // Closing the one shown falls back to the one shown before it.
        workspace.update(cx, |this, cx| this.close_opened_tab(&a1, &second, cx));
        workspace.read_with(cx, |this, cx| {
            assert_eq!(this.active_tab(&a1, cx), first);
            assert!(this.opened_tab(&a1, &first).is_some());
            assert!(this.opened_tab(&a1, &second).is_none());
        });
        let closed = cx.update(|window, cx| {
            let view = cx.new(|_| Blank).into();
            host.replace_tab(&a1, &second, "x".into(), view, window, cx)
        });
        assert!(!closed, "a closed tab came back");

        assert_eq!(
            open(cx, &"gone".into()),
            None,
            "a tab for an agent that is not there"
        );
        workspace
            .update(cx, |this, cx| this.remove_agent(&a1, cx))
            .unwrap();
        workspace.read_with(cx, |this, _| {
            assert!(this.opened_tabs.is_empty(), "the tab outlived its agent")
        });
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
                    state::EnvVar::literal("EXT_DIR", "/x"),
                    state::EnvVar::expanded("EXT_FILE", "/x/$HARMONIUM_TASK_AGENT_ID.json"),
                    state::EnvVar::expanded("EXT_FLAGS", "\"--file=$EXT_FILE --on\""),
                ]),
                default_additions: state::Env::from_vars([state::EnvVar::expanded(
                    "EXT_MOUNT",
                    "\"-v $EXT_DIR:$EXT_DIR\"",
                )]),
                agent_only: Vec::new(),
                setup: String::new(),
            }]
        }
    }

    /// Ticked on an agent, an extension's environment is applied like one
    /// of the user's: offered beside them, its values resolved for that
    /// agent, and the agent's own entry winning where it sets the same name.
    ///
    /// It also shows what resolving in order means for an extension that
    /// builds flags out of its own variables: `EXT_FLAGS` is resolved where
    /// it is written, so it carries the `EXT_FILE` of that moment. An
    /// agent overriding `EXT_FILE` afterwards changes what names it later —
    /// the command, a setup script — and not what was already resolved.
    /// An extension that wants the agent's value in its flags composes them
    /// so the agent's entry comes first, or has the command name both.
    #[gpui::test]
    fn a_provided_environment_is_applied_like_the_users(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            this.register_extension(Provides);
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            let mut record = agent("a1", None);
            record.env_presets = vec!["provided".into()];
            record.env = state::test_env("EXT_FILE=$EXT_FILE.bak");
            project.agents.push(record);
            this.state.projects.push(project);
        });
        workspace.read_with(cx, |this, cx| {
            let offered: Vec<String> = this
                .offered_environments(cx)
                .into_iter()
                .map(|env| env.name)
                .collect();
            assert!(offered.contains(&"provided".to_string()));
            let vars = this.agent_task_env("a1", cx);
            let value = |name: &str| {
                vars.iter()
                    .rev()
                    .find(|(key, _)| key == name)
                    .map(|(_, v)| v.clone())
            };
            assert_eq!(
                value("EXT_FILE").as_deref(),
                Some("/x/a1.json.bak"),
                "the agent's entry comes last, so it is the value a process gets"
            );
            let argv = shell::bash_command("", "claude $EXT_FLAGS $EXT_MOUNT");
            assert_eq!(
                received(&argv, &vars, &[]).unwrap(),
                ["claude", "--file=/x/a1.json", "--on", "-v", "/x:/x"],
                "EXT_FLAGS was resolved where it was written, before the override"
            );
            // Resolved like every other value now: bash evaluated it with
            // the entries before it, so the process gets the mount itself
            // rather than the text of one.
            assert_eq!(
                value("EXT_MOUNT").as_deref(),
                Some("-v /x:/x"),
                "the default addition"
            );
        });
        // What the user adds replaces the default additions, and cannot
        // replace what the extension sets.
        workspace.update(cx, |this, _| {
            this.state.settings.env_additions.insert(
                "provided".into(),
                state::test_env("EXT_DIR=/elsewhere OTHER=1"),
            );
        });
        workspace.read_with(cx, |this, cx| {
            let vars = this.agent_task_env("a1", cx);
            let value = |name: &str| {
                vars.iter()
                    .rev()
                    .find(|(key, _)| key == name)
                    .map(|(_, v)| v.clone())
            };
            assert_eq!(value("EXT_DIR").as_deref(), Some("/x"));
            assert_eq!(value("OTHER").as_deref(), Some("1"));
            assert_eq!(value("EXT_MOUNT"), None);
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
            workspace.update(cx, |_, cx| {
                dialogs::confirm("Sure?", None, "Yes", None, |_, _, _, _| {}, window, cx)
            })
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
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn a_status_message_can_be_dismissed(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, cx| this.show_error("something went wrong", cx));
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("dismiss-status").is_some(),
            "a status line is drawn with a way to put it away"
        );

        workspace.update(cx, |this, cx| this.dismiss_status(cx));
        cx.run_until_parked();
        workspace.read_with(cx, |this, _| assert!(this.status.is_none()));
        assert!(
            cx.debug_bounds("dismiss-status").is_none(),
            "the line is gone"
        );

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

        cx.update(|window, cx| workspace.update(cx, |this, cx| this.toggle_log_panel(window, cx)));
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
        let (heard, _subscription) = listen(&workspace, cx);

        workspace.update(cx, |this, cx| this.remove_project(0, cx));
        workspace.read_with(cx, |this, _| {
            assert_eq!(
                this.state.projects.len(),
                2,
                "the project was removed anyway"
            );
            let status = this.status.as_ref().expect("a refusal is reported");
            assert_eq!(
                status.level,
                log::Level::Error,
                "it is an error, not a note"
            );
            assert!(
                status.message.contains("occupied") && status.message.contains("2 tasks"),
                "the message has to name the project and how many are in the way: {}",
                status.message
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
        assert_eq!(
            *heard.borrow(),
            [WorkspaceEvent::ProjectRemoved {
                path: PathBuf::from("/repos/empty")
            }],
            "extensions hear only the project that went"
        );
    }

    /// A run is dragged by its header, and the agents in it come along —
    /// they belong to a group by name and the list is drawn group by group,
    /// so nothing about the agents themselves has to move.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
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
        assert!(
            y(cx, "group:alpha") < y(cx, "group:beta"),
            "wrong starting order"
        );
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
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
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
                    Some(DragTarget::Group {
                        project: 0,
                        from: 0,
                        to: 1
                    })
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
    fn a_group_preview_released_outside_the_list_is_still_committed(cx: &mut gpui::TestAppContext) {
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
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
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
                used,
                expected,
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
                id: "probe".into(),
                name: "probe".into(),
                command: "claude --before".into(),
                env: state::test_env("MODE=before"),
                ..PresetRecord::default()
            }];
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            let mut record = agent("following", None);
            record.preset = Some("probe".into());
            project.agents.push(record);
            let mut record = agent("own", None);
            record.command = Some("claude --before".into());
            record.env = state::test_env("MODE=before");
            project.agents.push(record);
            this.state.projects.push(project);
        });
        let started = |id: &str, cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |this, cx| {
                let command = this
                    .agents(cx)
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
            this.state.settings.presets[0].env = state::test_env("MODE=after");
        });
        assert_eq!(
            started("following", cx),
            ("claude --after".to_string(), "after".to_string())
        );
        assert_eq!(
            started("own", cx),
            before,
            "an agent's own command is its own"
        );
    }

    /// An agent whose preset has been removed is not started on anything
    /// else — not the built-in, not a preset that happens to be first — and
    /// says why, on restore and on resume alike.
    #[gpui::test]
    fn an_agent_whose_preset_is_gone_is_not_started(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            this.state.settings.presets = vec![PresetRecord {
                id: "still here".into(),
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
            ("restore", |this, cx| {
                this.restore_agent(&"orphan".to_string(), cx)
            }),
            ("resume", |this, cx| {
                this.resume_agent("orphan".to_string(), false, cx)
            }),
        ];
        for (how, start) in starts {
            workspace.update(cx, |this, cx| {
                this.status = None;
                start(this, cx);
            });
            cx.run_until_parked();
            workspace.read_with(cx, |this, _| {
                assert!(
                    !this.terminals.contains_key("orphan"),
                    "{how} started it anyway"
                );
                let Status { message, level } = this.status.clone().expect("nothing said why");
                assert_eq!(level, log::Level::Error, "{how}: {message}");
                assert!(message.contains("`orphan`"), "{how}: {message}");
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
        let followed = spawn(state::Runs::Preset("probe".into()));
        assert_eq!(followed.preset, Some("probe".into()));
        assert_eq!(followed.command, None);
        assert_eq!(state::env_text(followed.env.vars()), "");
        let customized = spawn(state::Runs::Own {
            command: "claude --x".into(),
            env: state::test_env("MODE=own"),
            cli: Default::default(),
            setup: Default::default(),
        });
        assert_eq!(customized.preset, None);
        assert_eq!(customized.command.as_deref(), Some("claude --x"));
        assert_eq!(state::env_text(customized.env.vars()), "MODE=own");
    }

    /// Saved from the agent dialog, following a preset drops the agent's
    /// own command and environment rather than keeping a stale copy beside
    /// the name; customized again, it gets them back from the dialog.
    #[gpui::test]
    fn the_agent_dialog_saves_following_a_preset_and_customizing(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            this.state.settings.presets = vec![PresetRecord {
                id: "probe".into(),
                name: "probe".into(),
                command: "claude --probe".into(),
                env: state::test_env("MODE=preset"),
                ..PresetRecord::default()
            }];
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            let mut record = agent("a1", None);
            record.command = Some("claude --own".into());
            record.env = state::test_env("MODE=own");
            project.agents.push(record);
            this.state.projects.push(project);
        });
        let save = |runs: crate::state::Runs, cx: &mut gpui::VisualTestContext| {
            let dialog = cx
                .update(|window, cx| {
                    workspace.update(cx, |this, cx| {
                        this.open_agent_dialog("a1".into(), window, cx)
                    })
                })
                .expect("the dialog opens");
            cx.update(|window, cx| {
                dialog.update(cx, |dialog, cx| {
                    dialog.set_values("a1", &runs, &[], window, cx)
                })
            });
            cx.update(|_, cx| dialog.update(cx, |_, cx| cx.emit(crate::dialogs::AgentEvent::Save)));
            cx.run_until_parked();
            workspace.read_with(cx, |this, _| this.state.agent("a1").cloned().unwrap())
        };
        let linked = save(crate::state::Runs::Preset("probe".into()), cx);
        assert_eq!(linked.preset, Some("probe".into()));
        assert_eq!(linked.command, None);
        assert_eq!(state::env_text(linked.env.vars()), "");
        let own = save(
            crate::state::Runs::Own {
                command: "claude --probe".into(),
                env: state::test_env("MODE=x"),
                cli: Default::default(),
                setup: Default::default(),
            },
            cx,
        );
        assert_eq!(own.preset, None);
        assert_eq!(own.command.as_deref(), Some("claude --probe"));
        assert_eq!(state::env_text(own.env.vars()), "MODE=x");
    }

    /// A preset renamed in settings keeps the agents following it, by id;
    /// removing one leaves them holding its id, to be refused and fixed,
    /// rather than quietly following something else. A renamed environment
    /// stays on the agents given it; a removed one is taken off them.
    #[gpui::test]
    fn saving_settings_follows_a_renamed_preset_and_keeps_a_removed_one(
        cx: &mut gpui::TestAppContext,
    ) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            let preset = |name: &str| PresetRecord {
                id: name.into(),
                name: name.into(),
                command: "claude".into(),
                ..PresetRecord::default()
            };
            this.state.settings.presets = vec![preset("old"), preset("doomed")];
            this.state.settings.env_presets = ["cluster", "scratch", "gone"]
                .map(|name| state::EnvPresetRecord {
                    id: name.into(),
                    name: name.into(),
                    ..Default::default()
                })
                .into();
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.last_spawned_preset = Some("old".into());
            for (id, preset) in [("renamed", "old"), ("orphaned", "doomed")] {
                let mut record = agent(id, None);
                record.preset = Some(preset.into());
                record.env_presets = vec!["cluster".into(), "scratch".into(), "gone".into()];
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
                        id: "old".into(),
                        name: "new".into(),
                        command: "claude".into(),
                        ..PresetRecord::default()
                    }],
                    // Two swapped names, and one removed.
                    env_presets: [("scratch", "cluster"), ("cluster", "scratch")]
                        .map(|(id, name)| state::EnvPresetRecord {
                            id: id.into(),
                            name: name.into(),
                            ..Default::default()
                        })
                        .into(),
                    environment_order: Vec::new(),
                    planner_preset: None,
                    planner_env_presets: Vec::new(),
                    default_preset: Some("old".into()),
                    env_additions: Vec::new(),
                    raise_project_on_turn_finish: false,
                };
                this.save_settings(values, window, cx);
            })
        });
        workspace.read_with(cx, |this, _| {
            let preset = |id: &str| this.state.agent(id).unwrap().preset.clone();
            assert_eq!(preset("renamed"), Some("old".into()));
            assert_eq!(preset("orphaned"), Some("doomed".into()));
            assert_eq!(
                this.state.projects[0].last_spawned_preset,
                Some("old".into())
            );
            assert_eq!(this.state.settings.default_preset, Some("old".into()));
            assert_eq!(
                this.state.agent("renamed").unwrap().env_presets,
                ["cluster", "scratch"]
            );
        });
    }

    /// A draft open while the settings are saved shows the environments in
    /// their new order.
    #[gpui::test]
    fn an_open_draft_follows_the_environments_saved(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        let environments = |names: &[&str]| -> Vec<state::EnvPresetRecord> {
            names
                .iter()
                .map(|name| state::EnvPresetRecord {
                    id: (*name).into(),
                    name: name.to_string(),
                    ..Default::default()
                })
                .collect()
        };
        workspace.update(cx, |this, _| {
            this.state.settings.env_presets = environments(&["a", "b"]);
            this.state
                .projects
                .push(ProjectRecord::new(PathBuf::from("/repo")));
        });
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.open_draft(PathBuf::from("/repo"), None, window, cx)
            })
        });
        cx.run_until_parked();
        let a_first = |cx: &mut gpui::VisualTestContext| {
            let a = cx.debug_bounds("environment:a").unwrap();
            let b = cx.debug_bounds("environment:b").unwrap();
            (a.origin.y, a.origin.x) < (b.origin.y, b.origin.x)
        };
        assert!(a_first(cx));
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                let values = SettingsValues {
                    planner_command: String::new(),
                    planner_model: String::new(),
                    terminal_font: this.state.settings.terminal_font.clone(),
                    ui_font: this.state.settings.ui_font.clone(),
                    presets: Vec::new(),
                    env_presets: environments(&["a", "b"]),
                    environment_order: vec!["b".into(), "a".into()],
                    planner_preset: None,
                    planner_env_presets: Vec::new(),
                    default_preset: None,
                    env_additions: Vec::new(),
                    raise_project_on_turn_finish: false,
                };
                this.save_settings(values, window, cx);
            })
        });
        cx.run_until_parked();
        assert!(!a_first(cx), "the draft still shows the old order");
    }

    /// The same for the settings, which are no dialog but replace the whole
    /// window: typing in them must not rebuild the workspace behind them.
    #[gpui::test]
    fn the_settings_redrawing_does_not_redraw_the_workspace(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        let settings =
            cx.update(|window, cx| workspace.update(cx, |this, cx| this.open_settings(window, cx)));
        cx.run_until_parked();
        let before = workspace.read_with(cx, |this, _| this.renders);
        for _ in 0..10 {
            settings.update(cx, |_, cx| cx.notify());
            cx.run_until_parked();
        }
        assert_eq!(workspace.read_with(cx, |this, _| this.renders), before);
    }

    /// The settings are a view over the whole window, not a dialog: the
    /// layer stays empty, and the sidebar and terminal are not drawn under
    /// them until they are left.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn the_settings_replace_the_window_until_they_are_left(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        let settings =
            cx.update(|window, cx| workspace.update(cx, |this, cx| this.open_settings(window, cx)));
        cx.run_until_parked();
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
        let window = cx.update(|window, _| window.viewport_size());
        let view = cx
            .debug_bounds("settings-view")
            .expect("the settings were never drawn");
        assert_eq!(view.size, window, "the settings do not fill the window");
        assert!(
            cx.debug_bounds("dialog-buttons").is_some(),
            "no way out of them"
        );

        settings.update(cx, |_, cx| cx.emit(SettingsEvent::Cancel));
        cx.run_until_parked();
        assert!(workspace.read_with(cx, |this, _| this.settings_view.is_none()));
        assert!(
            cx.debug_bounds("settings-view").is_none(),
            "still drawn after cancel"
        );
    }

    /// Press and release `keys`, one after another. gpui clicks a focused
    /// element on the release, which `simulate_keystrokes` never sends.
    fn press_keys(cx: &mut gpui::VisualTestContext, keys: &'static str) {
        for key in keys.split(' ') {
            let Ok(keystroke) = gpui::Keystroke::parse(key) else {
                panic!("not a key: {key}");
            };
            cx.update(|window, cx| {
                window.dispatch_event(
                    gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                        keystroke: keystroke.clone(),
                        is_held: false,
                        prefer_character_input: false,
                    }),
                    cx,
                );
                window.dispatch_event(
                    gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke }),
                    cx,
                );
            });
            cx.run_until_parked();
        }
    }

    /// A yes/no opens with the keyboard on its confirm button, so enter
    /// confirms; tab moves to Cancel and shift-tab back.
    #[gpui::test]
    fn a_confirmation_answers_enter_and_tab(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        let answers = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let ask = |cx: &mut gpui::VisualTestContext| {
            let answers = answers.clone();
            cx.update(|window, cx| {
                workspace.update(cx, |_, cx| {
                    dialogs::confirm(
                        "Sure?",
                        None,
                        "Yes",
                        None,
                        move |_: &mut Workspace, answer, _, _| {
                            answers.borrow_mut().push(answer.confirmed)
                        },
                        window,
                        cx,
                    );
                })
            });
            cx.run_until_parked();
        };

        ask(cx);
        press_keys(cx, "enter");
        ask(cx);
        press_keys(cx, "tab enter");
        ask(cx);
        press_keys(cx, "tab shift-tab enter");

        assert_eq!(*answers.borrow(), vec![true, false, true]);
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
    }

    /// Escape leaves the settings for what was on screen before them.
    #[gpui::test]
    fn escape_leaves_the_settings(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        cx.update(|window, cx| workspace.update(cx, |this, cx| this.open_settings(window, cx)));
        cx.run_until_parked();

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(workspace.read_with(cx, |this, _| this.settings_view.is_none()));
    }

    /// Opening a dialog has to reach the dialog layer — the layer is the
    /// only owner of "open", and a dialog it never shows does not exist.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn opening_a_dialog_puts_it_in_the_dialog_layer(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);

        cx.update(|window, cx| {
            workspace.update(cx, |_, cx| {
                dialogs::confirm("Sure?", None, "Yes", None, |_, _, _, _| {}, window, cx);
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

        let dialog =
            cx.update(|window, cx| workspace.update(cx, |this, cx| this.open_settings(window, cx)));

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
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn a_dialog_taller_than_the_window_keeps_its_buttons_on_screen(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);

        // Far more presets than fit: each is a three-field card.
        workspace.update(cx, |this, cx| {
            this.state.settings.presets = (0..24)
                .map(|i| PresetRecord {
                    id: format!("preset-{i}").into(),
                    name: format!("preset-{i}"),
                    command: "claude".into(),
                    resume_command: None,
                    env: state::Env::default(),
                    parent: None,
                    template: false,
                    never_default: false,
                    env_presets: Vec::new(),
                    cli: Default::default(),
                    setup: Default::default(),
                })
                .collect();
            cx.notify();
        });
        let settings =
            cx.update(|window, cx| workspace.update(cx, |this, cx| this.open_settings(window, cx)));
        settings.update(cx, |view, cx| {
            view.show_page(dialogs::SettingsPage::Agents, cx)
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
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn a_dialog_covers_most_of_the_window_but_never_squeezes_its_rows(
        cx: &mut gpui::TestAppContext,
    ) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.agents.push(agent("a1", None));
            this.state.projects.push(project);
        });
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.open_agent_dialog("a1".into(), window, cx)
            })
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
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn a_long_preset_command_wraps_into_a_taller_row(cx: &mut gpui::TestAppContext) {
        fn row_height(cx: &mut gpui::TestAppContext, command: &str) -> f32 {
            let (workspace, cx) = test_window(cx);
            // Snapshotted when the dialog opens, so it has to be in place first.
            workspace.update(cx, |this, cx| {
                this.state.settings.presets = vec![PresetRecord {
                    id: "preset".into(),
                    name: "preset".into(),
                    command: command.into(),
                    resume_command: None,
                    env: state::Env::default(),
                    parent: None,
                    template: false,
                    never_default: false,
                    env_presets: Vec::new(),
                    cli: Default::default(),
                    setup: Default::default(),
                }];
                cx.notify();
            });
            let settings = cx.update(|window, cx| {
                workspace.update(cx, |this, cx| this.open_settings(window, cx))
            });
            settings.update(cx, |view, cx| {
                view.show_page(dialogs::SettingsPage::Agents, cx)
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
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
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

        let spawn = launch::replaying_scrollback(
            id,
            Spawn {
                program: "/bin/sh".to_string(),
                // Prints, then stays up: a process that exits takes the grid
                // with it before there is anything to read.
                args: vec![
                    "-c".to_string(),
                    "printf 'the new session\n'; sleep 30".to_string(),
                ],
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
            let rule = launch::restart_rule(columns);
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
        assert!(launch::restart_rule(80).contains("restarted"));
        assert!(!launch::restart_rule(10).contains("restart"));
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
            terminal.write_history_to(path.clone(), &launch::restart_rule(terminal.size.cols()));
            terminal.shutdown();
            terminal.size.cols()
        });

        let handed_over = std::fs::read_to_string(&path).expect("the hand-off file");
        let _ = std::fs::remove_file(&path);
        let output = handed_over
            .find("the old session")
            .expect("the old output is in the hand-off");
        let rule = handed_over.find('─').expect("the rule is in the hand-off");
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
        let spawn = launch::replaying_scrollback(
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

    /// A `$(…)` in an environment runs once per start — the session's —
    /// and not again for each shell tab next to it, restored or added: the
    /// tabs take the environment the session was given. A value that asks
    /// a password manager asks it once.
    #[gpui::test]
    fn a_substitution_runs_once_for_a_session_and_its_tabs(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = one_agent(cx);
        let dir = std::env::temp_dir().join(format!("harmonium-once-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let counter = dir.join("runs");
        workspace.update(cx, |this, _| {
            this.unspawned_terminals = Some(Vec::new());
            let agent = this.state.agent_mut("a1").unwrap();
            agent.workdir = dir.clone();
            agent.command = Some("claude".into());
            agent.terminals = ["t1", "t2"]
                .map(|id| TerminalTabRecord {
                    id: id.into(),
                    name: id.into(),
                    cwd: None,
                })
                .into();
            agent.env = state::Env::from_vars([state::EnvVar::expanded(
                "SECRET",
                format!("$(printf x >> {}; printf s3cret)", counter.display()),
            )]);
        });
        let runs = || std::fs::read_to_string(&counter).unwrap_or_default().len();

        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.select_agent(&"a1".into(), window, cx))
        });
        cx.run_until_parked();
        workspace.read_with(cx, |this, _| {
            assert_eq!(
                this.unspawned_terminals.as_deref(),
                Some(&["a1".to_string(), "t1".into(), "t2".into()][..]),
                "the session and both tabs started"
            );
            assert_eq!(
                this.agent_envs["a1"]
                    .iter()
                    .find(|(name, _)| name == "SECRET"),
                Some(&("SECRET".to_string(), "s3cret".to_string()))
            );
        });
        assert_eq!(
            runs(),
            1,
            "resolved once for the session and its restored tabs"
        );

        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.add_next_shell_tab("a1".into(), None, window, cx)
            })
        });
        cx.run_until_parked();
        assert_eq!(runs(), 1, "a new tab takes the session's environment");
        workspace.read_with(cx, |this, _| {
            assert_eq!(this.unspawned_terminals.as_ref().unwrap().len(), 4)
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A new agent is a draft in the sidebar, not a dialog: the user can go
    /// to another agent and come back to the description as they left it,
    /// and throwing it away goes back to where they were.
    #[gpui::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "debug selectors are only recorded in debug builds"
    )]
    fn a_new_agent_is_a_draft_the_user_can_leave_and_come_back_to(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            this.unspawned_terminals = Some(Vec::new());
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.agents.push(agent("a1", None));
            this.state.projects.push(project);
        });
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.select_agent(&"a1".into(), window, cx);
                this.open_draft(PathBuf::from("/repo"), None, window, cx);
            })
        });
        cx.run_until_parked();
        assert!(
            !cx.update(|window, cx| window.has_active_dialog(cx)),
            "a draft is no dialog"
        );
        assert!(
            cx.debug_bounds("draft:0").is_some(),
            "no sidebar entry for the draft"
        );
        assert!(
            cx.debug_bounds("new-agent-page").is_some(),
            "the form is not in the pane"
        );
        let form = workspace.read_with(cx, |this, _| this.drafts[0].form.clone());
        assert!(cx.update(|window, cx| form.read(cx).first_focus(cx).is_focused(window)));
        cx.update(|window, cx| {
            let input = form.read(cx).input.clone();
            input.update(cx, |input, cx| {
                input.set_value("look into the flaky test", window, cx)
            });
        });

        // Off to another agent: the draft stays in the sidebar.
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.select_agent(&"a1".into(), window, cx))
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("new-agent-page").is_none());
        assert!(
            cx.debug_bounds("draft:0").is_some(),
            "the draft went with the selection"
        );

        // And back, as it was left. The project's + goes to the same draft.
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.open_draft(PathBuf::from("/repo"), None, window, cx)
            })
        });
        workspace.read_with(cx, |this, cx| {
            assert_eq!(this.drafts.len(), 1, "a second draft for the same place");
            assert_eq!(this.shown_draft, Some(0));
            assert_eq!(this.selected, None);
            assert_eq!(
                this.drafts[0].form.read(cx).task(cx),
                "look into the flaky test"
            );
        });

        // Discarding it goes back to the agent shown before.
        form.update(cx, |_, cx| cx.emit(NewAgentEvent::Cancel));
        cx.run_until_parked();
        workspace.read_with(cx, |this, _| {
            assert!(this.drafts.is_empty());
            assert_eq!(this.shown_draft, None);
            assert_eq!(this.selected.as_deref(), Some("a1"));
        });
        assert!(cx.debug_bounds("draft:0").is_none());
    }

    /// A spawned draft gives way to its agent only while it is on screen:
    /// left for another agent it does not pull the user back, and returned
    /// to while the planner ran it does.
    #[gpui::test]
    fn a_spawned_draft_is_followed_to_its_agent_only_while_shown(cx: &mut gpui::TestAppContext) {
        let (workspace, cx) = test_window(cx);
        workspace.update(cx, |this, _| {
            this.unspawned_terminals = Some(Vec::new());
            let mut project = ProjectRecord::new(PathBuf::from("/repo"));
            project.agents.push(agent("a1", None));
            this.state.projects.push(project);
        });
        let open = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                workspace.update(cx, |this, cx| {
                    this.open_draft(PathBuf::from("/repo"), None, window, cx);
                    this.drafts.last().unwrap().form.downgrade()
                })
            })
        };
        let leave = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                workspace.update(cx, |this, cx| this.select_agent(&"a1".into(), window, cx))
            })
        };

        let form = open(cx);
        leave(cx);
        workspace.update(cx, |this, _| {
            assert!(!this.draft_spawned(&form), "followed from another agent");
            assert!(this.drafts.is_empty());
            assert_eq!(this.selected.as_deref(), Some("a1"));
        });

        let form = open(cx);
        leave(cx);
        open(cx);
        workspace.update(cx, |this, _| {
            assert!(this.draft_spawned(&form), "not followed once back on it");
            assert_eq!(this.shown_draft, None);
        });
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
            tab_order: Vec::new(),
            panes: Vec::new(),
            env_presets: Vec::new(),
            group: group.map(str::to_string),
            cli: Default::default(),
            setup: Default::default(),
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
                    expanded: false,
                    ..AgentGroup::new("later")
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
            // Membership by name, moved over to the groups' ids.
            project.normalize();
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
