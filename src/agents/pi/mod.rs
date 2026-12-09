//! pi (pi.dev, the coding agent of pi-mono): its preset, and two extensions
//! that give it what harmonium's environments provide.
//!
//! pi loads extensions named with `-e`, and the preset names both in its
//! command. Each does something only when its environment is ticked, told
//! by the variables the environment sets, so this module adds nothing to
//! the environments themselves:
//!
//! - **`harmonium.js`**, for `harmonium`: registers the MCP server for its
//!   tools, tools-only as pi shows no channel messages, and takes the
//!   agent's messages from harmonium's socket, handing each to the session.
//! - **`agent-state.js`**, for `agent state`: writes what pi's events say it
//!   is doing where harmonium reads it.
//!
//! The extensions are installed with harmonium, and the preset sets where
//! (`$HARMONIUM_PI_EXTENSIONS`).

use std::path::{Path, PathBuf};

use crate::log;
use crate::state::{program_available, Agent, AgentCli, Contribution, Env, EnvVar, PresetRecord};

/// The program pi runs as, and the name of its preset.
const COMMAND: &str = "pi";

/// The directory holding the extensions: set by the preset, named in its
/// command.
const EXTENSIONS_VAR: &str = "HARMONIUM_PI_EXTENSIONS";

/// The extensions, in `extensions/` here, and installed with harmonium.
const EXTENSIONS: &[&str] = &["harmonium.js", "agent-state.js"];

/// Where the extensions are: in the packages' `share/` beside `bin/`, in
/// the macOS bundle's resources, or for a build from source, in its
/// checkout.
fn extensions_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe_dir = exe.parent()?;
    [
        exe_dir.join("../share/harmonium/pi"),
        exe_dir.join("../Resources/pi"),
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/agents/pi/extensions"),
    ]
    .into_iter()
    .find(|dir| EXTENSIONS.iter().all(|name| dir.join(name).is_file()))
    .and_then(|dir| dir.canonicalize().ok())
}

/// What core needs from this module.
pub const AGENT: Agent = Agent {
    presets,
    contribute,
    default: None,
};

/// The preset, where pi is installed.
fn presets(environments: &[&'static str]) -> Vec<PresetRecord> {
    if !program_available(COMMAND) {
        return Vec::new();
    }
    let extensions = extensions_dir();
    if extensions.is_none() {
        log::error("pi: its extensions are not installed with harmonium");
    }
    vec![preset(environments, extensions.as_deref())]
}

/// The extensions read the environments' own variables.
fn contribute(_environment: &str) -> Contribution {
    Contribution::default()
}

/// The preset. pi takes the task as its first message, after `--` so a
/// task starting with `-` is not read as a flag. `--print` runs it
/// one-shot, and `--no-session` keeps the planner's runs from being the
/// session a later `--continue` in the repository resumes. The planner's
/// model is the settings' own: pi matches `haiku` to the newest such model
/// of a provider it has credentials for. All its flags are set, so the
/// settings dialog shows them.
///
/// With its extensions, it loads them and ticks the environments.
fn preset(environments: &[&'static str], extensions: Option<&Path>) -> PresetRecord {
    let (command, env_presets, env) = match extensions {
        Some(dir) => {
            let flags: Vec<String> = EXTENSIONS
                .iter()
                .map(|name| format!("-e \"${EXTENSIONS_VAR}/{name}\""))
                .collect();
            (
                format!("{COMMAND} {}", flags.join(" ")),
                environments.iter().map(|name| (*name).into()).collect(),
                // A path: used as it is, whatever characters it holds.
                Env::from_vars([EnvVar::literal(EXTENSIONS_VAR, dir.to_string_lossy())]),
            )
        }
        None => (COMMAND.to_string(), Vec::new(), Env::default()),
    };
    PresetRecord {
        id: COMMAND.into(),
        name: COMMAND.into(),
        command,
        env_presets,
        env,
        cli: AgentCli {
            prompt_flag: Some("--".into()),
            resume_flag: Some("--continue".into()),
            oneshot_flags: Some("--print --no-session".into()),
            model_flag: Some("--model".into()),
            planner_model: None,
        },
        ..PresetRecord::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{AgentRecord, Runs};

    const ENVIRONMENTS: &[&str] = &["harmonium", "agent state"];

    fn agent(presets: &[PresetRecord]) -> crate::state::Launch {
        let mut agent: AgentRecord = serde_json::from_value(serde_json::json!({
            "id": "a", "name": "a", "description": "", "workdir": "/work",
        }))
        .unwrap();
        agent.set_runs(Runs::Preset(COMMAND.into()));
        agent.launch(presets).unwrap()
    }

    #[test]
    fn pi_takes_its_task_resume_and_plan_its_own_way() {
        let pi = preset(ENVIRONMENTS, None);
        assert!(
            pi.env_presets.is_empty(),
            "nothing to give it the environments"
        );
        let presets = std::slice::from_ref(&pi);
        let launch = agent(presets);
        assert_eq!(launch.with_task(), "pi --");
        assert_eq!(launch.start, "pi", "a fresh restart is given no task");
        assert_eq!(launch.resume, "pi --continue");
        assert_eq!(
            pi.resolved(presets).planner_command("haiku"),
            "pi --print --no-session --model haiku"
        );
    }

    /// The preset loads the extensions installed, from where it says they
    /// are, and ticks the environments they give pi.
    #[test]
    fn the_preset_loads_the_extensions_installed() {
        let dir = extensions_dir().expect("found in the checkout");
        let pi = preset(ENVIRONMENTS, Some(&dir));
        assert_eq!(pi.env_presets, ["harmonium", "agent state"]);
        let var = &pi.env.vars()[0];
        assert_eq!(var.name, EXTENSIONS_VAR);
        assert_eq!(Path::new(&var.value), dir);
        assert!(!var.expand, "a path, taken as it is");
        assert!(pi.setup.is_empty());

        let launch = agent(std::slice::from_ref(&pi));
        let command = r#"pi -e "$HARMONIUM_PI_EXTENSIONS/harmonium.js" -e "$HARMONIUM_PI_EXTENSIONS/agent-state.js""#;
        assert_eq!(launch.start, command);
        assert_eq!(launch.with_task(), format!("{command} --"));
        assert_eq!(launch.resume, format!("{command} --continue"));

        for environment in ENVIRONMENTS {
            assert_eq!(contribute(environment), Contribution::default());
        }
    }
}
