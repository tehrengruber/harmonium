//! What each agent's claude is doing — working, waiting for the user, or
//! done — as its own hooks report it.
//!
//! Ticking the environment gives an agent a `--settings` file of hooks, one
//! per Claude Code event that changes what the session is doing. Each writes
//! a word to the agent's state file; harmonium reads the files and shows the
//! word on the agent's row. Files rather than a socket so a hook needs nothing
//! but `sh` and a mount of the agent's own directory.
//!
//! Only the state file is in that directory. The settings file stays outside
//! it, where no sandbox mounts it: its hooks are shell commands, which a
//! session able to rewrite them could have run in the agent's next one.
//!
//! Any agent may write the words to `$HARMONIUM_AGENT_STATE_FILE`. opencode
//! has no hooks to do it with, so a plugin for it (`agent_state/opencode.js`)
//! is installed here, at `$HARMONIUM_AGENT_STATE_OPENCODE_PLUGIN`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use gpui::{App, Window};

use crate::extension::{
    Activity, AgentInfo, Extension, Host, LaunchAdditions, ProvidedEnvironment, WorkspaceEvent,
};
use crate::log;
use crate::state::{self, AgentId};

const ENVIRONMENT: &str = "agent state";

/// How often the state files are read. A hook writes once per event, so this
/// is how far the row may lag behind the session.
const POLL: Duration = Duration::from_millis(250);

/// Each word a hook writes, and the events that write it. `matcher` narrows
/// an event to the tools or notification types given.
///
/// What is left out, and why:
/// - Interrupting (Esc) fires no event at all, mid-answer or at a permission
///   dialog. `idle_prompt` — sent once the prompt has sat unused for a
///   minute — is what brings such a session back to done.
/// - `permission_prompt` notifications come some seconds after the dialog,
///   possibly after it has been answered; `PermissionRequest` comes with it.
///   It covers `AskUserQuestion` too.
const HOOKS: &[(&str, Option<&str>, Word)] = &[
    ("SessionStart", None, Word::Idle),
    ("UserPromptSubmit", None, Word::Working),
    ("PostToolUse", None, Word::Working),
    ("PostToolUseFailure", None, Word::Working),
    ("PermissionDenied", None, Word::Working),
    ("ElicitationResult", None, Word::Working),
    ("PermissionRequest", None, Word::Waiting),
    ("Elicitation", None, Word::Waiting),
    ("Stop", None, Word::Done),
    ("StopFailure", None, Word::Done),
    ("Notification", Some("idle_prompt"), Word::Done),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Word {
    Idle,
    Working,
    Waiting,
    Done,
}

impl Word {
    fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Done => "done",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        [Self::Idle, Self::Working, Self::Waiting, Self::Done]
            .into_iter()
            .find(|word| word.as_str() == text.trim())
    }

    fn activity(self) -> Option<Activity> {
        match self {
            Self::Idle => None,
            Self::Working => Some(Activity::Working),
            Self::Waiting => Some(Activity::Waiting),
            Self::Done => Some(Activity::Done),
        }
    }
}

pub fn install(host: &Host, window: &mut Window, cx: &mut App) {
    let dir = state::data_dir().join("agent-state");
    if let Err(error) = std::fs::create_dir_all(&dir) {
        log::error(format!(
            "agent state is off: cannot create {}: {error}",
            dir.display()
        ));
        return;
    }
    let plugin = dir.join("opencode");
    if let Err(error) = install_opencode_plugin(&plugin) {
        log::error(format!(
            "agent state: opencode's plugin is not installed in {}: {error:#}",
            plugin.display()
        ));
    }
    let shared = Rc::new(RefCell::new(Shared::default()));
    host.register_extension(
        AgentStateExtension {
            environment: environment(&dir, &plugin),
            dir: dir.clone(),
            shared: shared.clone(),
        },
        cx,
    );
    let (forget_dir, forget_shared) = (dir.clone(), shared.clone());
    host.subscribe(cx, move |event, _| {
        if let WorkspaceEvent::AgentRemoved { agent } = event {
            forget(&forget_dir, &forget_shared, agent);
        }
    })
    .detach();
    let host = host.clone();
    window
        .spawn(cx, async move |cx| loop {
            cx.background_executor().timer(POLL).await;
            if !host.is_open() {
                return;
            }
            let changed = shared.borrow_mut().poll(&dir);
            if !changed.is_empty() {
                let _ = cx.update(|_, cx| {
                    for (agent, activity) in changed {
                        host.set_activity(&agent, activity, cx);
                    }
                });
            }
        })
        .detach();
}

/// The array a command names to get the hooks, and claude-isol's to mount
/// the agent's directory they write in — each as `"${NAME[@]}"`, so a path with a space in it
/// stays one argument.
const FLAGS_VAR: &str = "HARMONIUM_AGENT_STATE_CLAUDE_FLAGS";
const SANDBOX_VAR: &str = "HARMONIUM_AGENT_STATE_CLAUDE_ISOL_FLAGS";

/// Where an agent writes its word.
const FILE_VAR: &str = "HARMONIUM_AGENT_STATE_FILE";

/// The plugin directory opencode is told to load.
const OPENCODE_PLUGIN_VAR: &str = "HARMONIUM_AGENT_STATE_OPENCODE_PLUGIN";

/// The two as a command names them.
const AGENT_FLAGS: &str = "\"${HARMONIUM_AGENT_STATE_CLAUDE_FLAGS[@]}\"";
const SANDBOX_FLAGS: &str = "\"${HARMONIUM_AGENT_STATE_CLAUDE_ISOL_FLAGS[@]}\"";

/// What the seeded presets extend and name for the hooks.
pub const SEEDED: state::SeededEnvironment = state::SeededEnvironment {
    name: ENVIRONMENT,
    claude_flags: AGENT_FLAGS,
    sandbox_flags: SANDBOX_FLAGS,
    opencode_setup: r#"[ -z "${HARMONIUM_AGENT_STATE_OPENCODE_PLUGIN:-}" ] ||
  config=$(jq -c --arg plugin "$HARMONIUM_AGENT_STATE_OPENCODE_PLUGIN" \
    '.plugin += [$plugin]' <<<"$config")"#,
};

/// opencode loads a plugin from a package directory, never a lone file.
fn install_opencode_plugin(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    let package = serde_json::json!({
        "name": "harmonium-agent-state",
        "type": "module",
        "main": "index.js",
    });
    crate::fsutil::write_atomic(
        &dir.join("package.json"),
        package.to_string().as_bytes(),
        None,
    )?;
    crate::fsutil::write_atomic(
        &dir.join("index.js"),
        include_str!("agent_state/opencode.js").as_bytes(),
        None,
    )
}

fn environment(dir: &Path, plugin: &Path) -> ProvidedEnvironment {
    let var = |name: &str, value: String| state::EnvVar::expanded(name, value);
    ProvidedEnvironment {
        name: ENVIRONMENT.into(),
        fixed: state::Env::from_vars([
            // A path: used as it is, whatever characters it holds.
            state::EnvVar::literal(
                "HARMONIUM_AGENT_STATE_DIR",
                dir.to_string_lossy().into_owned(),
            ),
            // Where `launch` writes it.
            var(
                FLAGS_VAR,
                "(--settings=\"$HARMONIUM_AGENT_STATE_DIR/$HARMONIUM_TASK_AGENT_ID.json\")".into(),
            ),
            var(
                FILE_VAR,
                "$HARMONIUM_AGENT_STATE_DIR/$HARMONIUM_TASK_AGENT_ID/state".into(),
            ),
            state::EnvVar::literal(OPENCODE_PLUGIN_VAR, plugin.to_string_lossy().into_owned()),
        ]),
        // claude-isol's, so up to the user, as collaboration's mount is.
        // The agent's own directory alone: the whole one would let a session
        // rewrite every other agent's hooks.
        default_additions: state::Env::from_vars([var(
            SANDBOX_VAR,
            "(-v \"$HARMONIUM_AGENT_STATE_DIR/$HARMONIUM_TASK_AGENT_ID:\
             $HARMONIUM_AGENT_STATE_DIR/$HARMONIUM_TASK_AGENT_ID\")"
                .into(),
        )]),
        // Both name files written per agent; the planner has none.
        agent_only: vec![FLAGS_VAR.into(), FILE_VAR.into(), SANDBOX_VAR.into()],
    }
}

fn settings_path(dir: &Path, agent: &str) -> PathBuf {
    dir.join(format!("{agent}.json"))
}

/// The directory a sandbox mounts for `agent`, holding its state file.
fn agent_dir(dir: &Path, agent: &str) -> PathBuf {
    dir.join(agent)
}

fn state_path(dir: &Path, agent: &str) -> PathBuf {
    agent_dir(dir, agent).join("state")
}

/// Claude Code settings holding nothing but the hooks that write `state`.
fn settings(state: &Path) -> serde_json::Value {
    let target = crate::shell::quote(&state.to_string_lossy());
    let mut hooks = serde_json::Map::new();
    for (event, matcher, word) in HOOKS {
        let mut entry = serde_json::json!({
            "hooks": [{
                "type": "command",
                "command": format!("printf {} > {target}", word.as_str()),
            }],
        });
        if let Some(matcher) = matcher {
            entry["matcher"] = (*matcher).into();
        }
        hooks.insert((*event).into(), serde_json::json!([entry]));
    }
    serde_json::json!({ "hooks": hooks })
}

#[derive(Default)]
struct Shared {
    /// Agents launched with the hooks, and what their file last said.
    words: HashMap<AgentId, Option<Word>>,
}

impl Shared {
    /// Read every watched agent's file: the agents whose word changed, and
    /// what each is doing now.
    fn poll(&mut self, dir: &Path) -> Vec<(AgentId, Option<Activity>)> {
        let mut changed = Vec::new();
        for (agent, word) in &mut self.words {
            // An empty or half-written file says nothing new.
            let Some(read) = std::fs::read_to_string(state_path(dir, agent))
                .ok()
                .and_then(|text| Word::parse(&text))
            else {
                continue;
            };
            if *word != Some(read) {
                *word = Some(read);
                changed.push((agent.clone(), read.activity()));
            }
        }
        changed
    }
}

struct AgentStateExtension {
    dir: PathBuf,
    environment: ProvidedEnvironment,
    shared: Rc<RefCell<Shared>>,
}

impl Extension for AgentStateExtension {
    fn environments(&self, _cx: &App) -> Vec<ProvidedEnvironment> {
        vec![self.environment.clone()]
    }

    fn launch(&self, agent: &AgentInfo, _cx: &App) -> LaunchAdditions {
        let mut shared = self.shared.borrow_mut();
        // What the last session said is not this one's.
        let state = state_path(&self.dir, &agent.id);
        let _ = std::fs::remove_file(&state);
        shared.words.remove(&agent.id);
        if !agent.has_environment(ENVIRONMENT) {
            return LaunchAdditions::default();
        }
        let path = settings_path(&self.dir, &agent.id);
        let written = std::fs::create_dir_all(agent_dir(&self.dir, &agent.id))
            .map_err(anyhow::Error::from)
            .and_then(|()| {
                crate::fsutil::write_atomic(&path, settings(&state).to_string().as_bytes(), None)
            });
        match written {
            Ok(()) => {
                shared.words.insert(agent.id.clone(), None);
            }
            Err(error) => log::error(format!(
                "agent state: cannot write {} for {}: {error:#}",
                path.display(),
                agent.name
            )),
        }
        LaunchAdditions::default()
    }
}

/// The agent is gone for good: forget what it said and its files.
fn forget(dir: &Path, shared: &RefCell<Shared>, agent: &AgentId) {
    shared.borrow_mut().words.remove(agent);
    let _ = std::fs::remove_dir_all(agent_dir(dir, agent));
    let _ = std::fs::remove_file(settings_path(dir, agent));
    // Where the state file was before each agent had a directory.
    let _ = std::fs::remove_file(dir.join(format!("{agent}.state")));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flags_a_command_names_are_the_arrays_provided() {
        assert_eq!(AGENT_FLAGS, format!("\"${{{FLAGS_VAR}[@]}}\""));
        assert_eq!(SANDBOX_FLAGS, format!("\"${{{SANDBOX_VAR}[@]}}\""));
    }

    #[test]
    fn the_file_and_plugin_named_are_the_ones_used() {
        let dir = state::data_dir().join(format!("agent-state-{}", uuid::Uuid::new_v4().simple()));
        let plugin = dir.join("opencode");
        install_opencode_plugin(&plugin).unwrap();
        assert!(plugin.join("index.js").is_file());
        let package: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(plugin.join("package.json")).unwrap())
                .unwrap();
        assert_eq!(package["main"], "index.js");
        let env = environment(&dir, &plugin).with_additions(None).env;
        let vars = crate::launch::resolve_env(
            std::slice::from_ref(&env),
            &[("HARMONIUM_TASK_AGENT_ID".to_string(), "a1".to_string())],
        );
        let resolved: std::collections::HashMap<_, _> = vars.env().into_iter().collect();
        assert_eq!(Path::new(&resolved[FILE_VAR]), state_path(&dir, "a1"));
        assert_eq!(Path::new(&resolved[OPENCODE_PLUGIN_VAR]), plugin);
        assert!(SEEDED
            .opencode_setup
            .contains(&format!("${{{OPENCODE_PLUGIN_VAR}:-}}")));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn a_sandbox_mounts_the_agents_own_directory_which_holds_its_state() {
        let dir = Path::new("/data dir/agent-state");
        let env = environment(dir, &dir.join("opencode"))
            .with_additions(None)
            .env;
        let vars = crate::launch::resolve_env(
            std::slice::from_ref(&env),
            &[("HARMONIUM_TASK_AGENT_ID".to_string(), "a1".to_string())],
        );
        let flags = vars
            .vars
            .iter()
            .rev()
            .find(|resolved| resolved.var.name == SANDBOX_VAR)
            .unwrap();
        let own = agent_dir(dir, "a1").to_string_lossy().into_owned();
        let Ok(crate::launch::Resolution::Array { elements, .. }) = &flags.result else {
            panic!("{:?}", flags.result);
        };
        assert_eq!(elements, &["-v".to_string(), format!("{own}:{own}")]);
        assert!(state_path(dir, "a1").starts_with(&own));
        assert!(
            !settings_path(dir, "a1").starts_with(&own),
            "the hooks would be writable"
        );
    }

    #[test]
    fn every_hook_writes_its_word_to_the_state_file() {
        let settings = settings(Path::new("/data dir/agent-state/a1.state"));
        let stop = &settings["hooks"]["Stop"][0];
        assert_eq!(
            stop["hooks"][0]["command"],
            "printf done > '/data dir/agent-state/a1.state'"
        );
        assert!(stop.get("matcher").is_none());
        let idle = &settings["hooks"]["Notification"][0];
        assert_eq!(idle["matcher"], "idle_prompt");
        assert_eq!(settings["hooks"].as_object().unwrap().len(), HOOKS.len());
    }

    #[test]
    fn polling_picks_up_what_a_hook_wrote() {
        let dir =
            std::env::temp_dir().join(format!("harmonium-agent-state-{}", std::process::id()));
        std::fs::create_dir_all(agent_dir(&dir, "a1")).unwrap();
        std::fs::create_dir_all(agent_dir(&dir, "a3")).unwrap();
        let mut shared = Shared::default();
        shared.words.insert("a1".into(), None);
        shared.words.insert("a2".into(), None);
        let a1 = |activity| vec![(AgentId::from("a1"), activity)];
        assert_eq!(shared.poll(&dir), [], "no file yet");
        std::fs::write(state_path(&dir, "a1"), "working").unwrap();
        assert_eq!(shared.poll(&dir), a1(Some(Activity::Working)));
        assert_eq!(shared.poll(&dir), [], "nothing new");
        std::fs::write(state_path(&dir, "a1"), "").unwrap();
        assert_eq!(shared.poll(&dir), [], "an empty file keeps the last word");
        assert_eq!(shared.words["a1"], Some(Word::Working));
        std::fs::write(state_path(&dir, "a1"), "waiting").unwrap();
        assert_eq!(shared.poll(&dir), a1(Some(Activity::Waiting)));
        // A word that is no activity still changes what was said.
        std::fs::write(state_path(&dir, "a1"), "idle").unwrap();
        assert_eq!(shared.poll(&dir), a1(None));
        std::fs::write(state_path(&dir, "a3"), "done").unwrap();
        assert_eq!(shared.poll(&dir), [], "a3 is not watched");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
