//! What each agent is doing — working, waiting for the user, or done — as
//! it reports it.
//!
//! Ticking the environment gives an agent a file to write a word to
//! (`$HARMONIUM_AGENT_STATE_FILE`, see [`ActivityWord`]); harmonium reads the
//! files and shows the word on the agent's row. Files rather than a socket
//! so a writer needs nothing but `sh` and a mount of the agent's own
//! directory, which is all the file's directory holds. How an agent comes
//! to write it is its module's business (`agents/`): claude's hooks,
//! opencode's plugin.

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
use crate::state::{self, ActivityWord, AgentId};

pub const ENVIRONMENT: &str = "agent state";

/// How often the state files are read. A hook writes once per event, so this
/// is how far the row may lag behind the session.
const POLL: Duration = Duration::from_millis(250);

fn activity(word: ActivityWord) -> Option<Activity> {
    match word {
        ActivityWord::Idle => None,
        ActivityWord::Working => Some(Activity::Working),
        ActivityWord::Waiting => Some(Activity::Waiting),
        ActivityWord::Done => Some(Activity::Done),
    }
}

/// Where the files are.
fn dir() -> PathBuf {
    state::data_dir().join("agent-state")
}

pub fn install(host: &Host, window: &mut Window, cx: &mut App) {
    let dir = dir();
    if let Err(error) = std::fs::create_dir_all(&dir) {
        log::error(format!(
            "agent state is off: cannot create {}: {error}",
            dir.display()
        ));
        return;
    }
    let shared = Rc::new(RefCell::new(Shared::default()));
    host.register_extension(
        AgentStateExtension {
            environment: environment(&dir),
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

/// Where an agent writes its word.
const FILE_VAR: &str = "HARMONIUM_AGENT_STATE_FILE";

/// The agent's own directory, holding its file: what a sandbox mounts. The
/// whole one would let a session write every other agent's word.
const AGENT_DIR_VAR: &str = "HARMONIUM_AGENT_STATE_AGENT_DIR";

/// The environment: its own variables, then what the agents add to it.
fn environment(dir: &Path) -> ProvidedEnvironment {
    let var = |name: &str, value: String| state::EnvVar::expanded(name, value);
    let added = state::contributions(ENVIRONMENT);
    // Both name one agent's files; the planner has none.
    let mut agent_only: Vec<String> = vec![AGENT_DIR_VAR.into(), FILE_VAR.into()];
    agent_only.extend(added.agent_only);
    ProvidedEnvironment {
        name: ENVIRONMENT.into(),
        fixed: state::Env::from_vars(
            [
                // A path: used as it is, whatever characters it holds.
                state::EnvVar::literal(
                    "HARMONIUM_AGENT_STATE_DIR",
                    dir.to_string_lossy().into_owned(),
                ),
                var(
                    AGENT_DIR_VAR,
                    "$HARMONIUM_AGENT_STATE_DIR/$HARMONIUM_TASK_AGENT_ID".into(),
                ),
                var(FILE_VAR, format!("${AGENT_DIR_VAR}/state")),
            ]
            .into_iter()
            .chain(added.fixed),
        ),
        default_additions: state::Env::from_vars(added.additions),
        agent_only,
        setup: added.setup,
    }
}

/// The directory a sandbox mounts for `agent`, holding its state file.
fn agent_dir(dir: &Path, agent: &str) -> PathBuf {
    dir.join(agent)
}

fn state_path(dir: &Path, agent: &str) -> PathBuf {
    agent_dir(dir, agent).join("state")
}

#[derive(Default)]
struct Shared {
    /// Agents launched with the environment, and what their file last said.
    words: HashMap<AgentId, Option<ActivityWord>>,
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
                .and_then(|text| ActivityWord::parse(&text))
            else {
                continue;
            };
            if *word != Some(read) {
                *word = Some(read);
                changed.push((agent.clone(), activity(read)));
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
        match std::fs::create_dir_all(agent_dir(&self.dir, &agent.id)) {
            Ok(()) => {
                shared.words.insert(agent.id.clone(), None);
            }
            Err(error) => log::error(format!(
                "agent state: cannot create the directory of {}: {error}",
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
    // Where the state file was before each agent had a directory.
    let _ = std::fs::remove_file(dir.join(format!("{agent}.state")));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_named_is_the_one_read() {
        let dir = Path::new("/data/agent-state");
        let env = environment(dir).with_additions(None).env;
        let vars = crate::launch::resolve_env(
            std::slice::from_ref(&env),
            &[("HARMONIUM_TASK_AGENT_ID".to_string(), "a1".to_string())],
        );
        let resolved: std::collections::HashMap<_, _> = vars.env().into_iter().collect();
        assert_eq!(Path::new(&resolved[FILE_VAR]), state_path(dir, "a1"));
    }

    /// What a sandbox mounts is the agent's own directory, which holds its
    /// file and nothing of any other agent's.
    #[test]
    fn a_sandbox_mounts_the_agents_own_directory_which_holds_its_state() {
        let dir = Path::new("/data dir/agent-state");
        let env = environment(dir).with_additions(None).env;
        let vars = crate::launch::resolve_env(
            std::slice::from_ref(&env),
            &[("HARMONIUM_TASK_AGENT_ID".to_string(), "a1".to_string())],
        );
        let resolved: std::collections::HashMap<_, _> = vars.env().into_iter().collect();
        let own = agent_dir(dir, "a1");
        assert_eq!(Path::new(&resolved[AGENT_DIR_VAR]), own);
        assert!(state_path(dir, "a1").starts_with(&own));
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
        assert_eq!(shared.words["a1"], Some(ActivityWord::Working));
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
