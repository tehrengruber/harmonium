//! What an extension can see and do in harmonium, and nothing more.
//!
//! An extension is registered once at startup and is then only ever called
//! through [`Extension`]; it reaches back through a [`Host`]. Neither side
//! names anything the other implements, so a feature built this way can be
//! compiled out without the rest of harmonium noticing.
//!
//! Hooks are called while harmonium is in the middle of updating itself. An
//! extension must not call back into the [`Host`] from inside one: defer it
//! (`cx.defer`) or do it from its own task.

use std::path::PathBuf;

use gpui::{AnyView, App, SharedString, WeakEntity, Window};

use crate::state::{AgentId, WorkspaceMode};
use crate::workspace::Workspace;

pub trait Extension: 'static {
    /// Environments this extension offers next to the user's own. An agent
    /// takes part in what one stands for only by having it ticked.
    fn environments(&self) -> Vec<String> {
        Vec::new()
    }

    /// Names of the [`LaunchAdditions::split_vars`] this extension may provide.
    /// Where one isn't provided — an agent without the environment, the
    /// planner — it stands for nothing, rather than reaching the program as
    /// literal text.
    fn split_vars(&self) -> Vec<String> {
        Vec::new()
    }

    /// What the launch of an agent's session — first start and every resume
    /// alike — gets from this extension. Never words on the command line:
    /// only variables, which do nothing unless the user's command or
    /// environment names them, so everything a session runs with is written
    /// where the user can see it.
    fn launch(&self, _agent: &AgentInfo, _cx: &App) -> LaunchAdditions {
        LaunchAdditions::default()
    }

    fn agent_event(&self, _event: &AgentEvent, _cx: &mut App) {}

    /// Tabs to show after an agent's shell tabs.
    fn agent_tabs(&self, _agent: &AgentId, _cx: &App) -> Vec<TabContribution> {
        Vec::new()
    }

    fn agent_row(&self, _agent: &AgentId, _cx: &App) -> RowDecoration {
        RowDecoration::default()
    }

    /// A section for the settings dialog, built each time it opens.
    fn settings_section(&self, _window: &mut Window, _cx: &mut App) -> Option<SettingsSection> {
        None
    }
}

#[derive(Default, Clone, Debug, PartialEq)]
pub struct LaunchAdditions {
    /// Variables for the command line's `$VAR`s and the session's process,
    /// ahead of the agent's own environment, which can override them.
    pub vars: Vec<(String, String)>,
    /// Variables split into arguments, like an Env variable with that
    /// toggle on: in shell quoting, spliced into the command as text before
    /// it is split, so `$NAME` there becomes several arguments.
    pub split_vars: Vec<(String, String)>,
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

#[derive(Clone, Debug, PartialEq)]
pub enum AgentEvent {
    Created(AgentId),
    Removed(AgentId),
    SessionStarted(AgentId),
    SessionExited(AgentId),
}

pub struct TabContribution {
    /// Unique among one agent's contributed tabs.
    pub id: SharedString,
    pub title: SharedString,
    pub view: AnyView,
}

#[derive(Default, Clone, Debug, PartialEq)]
pub struct RowDecoration {
    /// Shown after the name, smaller and dimmer.
    pub subtitle: Option<SharedString>,
    /// Something here wants the user.
    pub attention: bool,
}

pub struct SettingsSection {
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
    pub workdir: PathBuf,
    pub branch: Option<String>,
    /// What a fresh session is started with.
    pub command: String,
    pub env: String,
    pub env_presets: Vec<String>,
    /// Its session has been started in this run of harmonium and not exited.
    pub running: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectInfo {
    pub name: String,
    pub path: PathBuf,
    /// What new worktrees branch off.
    pub default_branch: String,
    pub agent_count: usize,
}

/// What the spawn form opens with.
#[derive(Clone, Debug, Default)]
pub struct SpawnRequest {
    pub project_path: PathBuf,
    pub task: String,
    pub workspace: WorkspaceMode,
    pub command: String,
    pub env: String,
    pub env_presets: Vec<String>,
    /// Replaces the form's title.
    pub heading: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SpawnOutcome {
    Spawned { agent: AgentId, name: String },
    Cancelled,
}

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

    pub fn agents(&self, cx: &App) -> Vec<AgentInfo> {
        self.workspace
            .upgrade()
            .map(|workspace| workspace.read(cx).agent_infos(cx))
            .unwrap_or_default()
    }

    /// Asks git for each project's default branch, so not for every frame.
    pub fn projects(&self, cx: &App) -> Vec<ProjectInfo> {
        self.workspace
            .upgrade()
            .map(|workspace| workspace.read(cx).project_infos())
            .unwrap_or_default()
    }

    /// Start the agent's session if it isn't running — resuming it, as
    /// selecting it would.
    pub fn start_agent(&self, agent: &AgentId, cx: &mut App) {
        if let Some(workspace) = self.workspace.upgrade() {
            workspace.update(cx, |workspace, cx| workspace.ensure_running(agent, cx));
        }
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
        let workspace = self.workspace.upgrade()?;
        Some(workspace.update(cx, |workspace, cx| {
            workspace.spawn_form(request, done, window, cx)
        }))
    }

    /// Redraw: something an extension contributes has changed.
    pub fn notify(&self, cx: &mut App) {
        if let Some(workspace) = self.workspace.upgrade() {
            workspace.update(cx, |_, cx| cx.notify());
        }
    }
}

#[cfg(test)]
mod tests {
    /// Extensions are compiled out by feature, so nothing in harmonium may
    /// name one — except the line in `main.rs` that registers it.
    #[test]
    fn harmonium_does_not_name_its_extensions() {
        fn sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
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
            if relative.starts_with("collab")
                || relative.starts_with("bin")
                || relative == std::path::Path::new("main.rs")
            {
                continue;
            }
            let text = std::fs::read_to_string(&file).unwrap();
            // Split so this file does not trip over its own test.
            let path = concat!("col", "lab::");
            assert!(
                !text.contains(path),
                "{} uses collaboration directly; go through src/extension.rs",
                relative.display()
            );
        }
    }
}
