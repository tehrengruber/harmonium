//! opencode (opencode.ai): its preset, and two plugins that give it what
//! harmonium's environments provide.
//!
//! opencode takes no flags for MCP servers or plugins. It reads a config
//! from `OPENCODE_CONFIG_CONTENT` on top of its config files. To each
//! environment it takes something from, this module adds a setup part that
//! adds to that config, keeping what the user put there:
//!
//! - **`harmonium`**: the server, for its tools. opencode shows no channel
//!   messages, so the server runs tools-only, and the `messages` plugin
//!   takes the agent's messages: it connects to harmonium's socket as the
//!   agent and hands each one to opencode as a synthetic message.
//! - **`agent state`**: the `agent-state` plugin, which writes what
//!   opencode's events say it is doing where harmonium reads it.
//!
//! The plugins are installed with harmonium, and the preset sets where
//! (`$HARMONIUM_OPENCODE_PLUGINS`). The setup parts do nothing without it,
//! so another agent gets no opencode config. They need jq too.

use std::path::{Path, PathBuf};

use crate::log;
use crate::state::{program_available, Agent, AgentCli, Contribution, Env, EnvVar, PresetRecord};

/// The program opencode runs as, and the name of its preset.
const COMMAND: &str = "opencode";

/// What the setup parts build opencode's config with.
const JQ: &str = "jq";

/// The planner's model as opencode names it: the settings' `haiku` is
/// claude's name for it, which opencode refuses ("Invalid model reference").
const PLANNER_MODEL: &str = "anthropic/claude-haiku-4-5";

/// The directory holding the plugins, each in a directory of its name: set
/// by the preset, read by the setup parts.
const PLUGINS_VAR: &str = "HARMONIUM_OPENCODE_PLUGINS";

/// The plugins, each a package directory, as opencode loads no lone file.
/// In `plugins/` here, and installed with harmonium.
const PLUGINS: &[&str] = &["messages", "agent-state"];

/// Where the plugins are: in the packages' `share/` beside `bin/`, in the
/// macOS bundle's resources, or for a build from source, in its checkout.
fn plugins_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe_dir = exe.parent()?;
    [
        exe_dir.join("../share/harmonium/opencode"),
        exe_dir.join("../Resources/opencode"),
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/agents/opencode/plugins"),
    ]
    .into_iter()
    .find(|dir| {
        PLUGINS
            .iter()
            .all(|name| dir.join(name).join("index.js").is_file())
    })
    .and_then(|dir| dir.canonicalize().ok())
}

/// What core needs from this module.
pub const AGENT: Agent = Agent {
    presets,
    contribute,
    default: None,
};

/// The preset, where opencode is installed.
fn presets(environments: &[&'static str]) -> Vec<PresetRecord> {
    if !program_available(COMMAND) {
        return Vec::new();
    }
    let plugins = plugins_dir();
    if plugins.is_none() {
        log::error("opencode: its plugins are not installed with harmonium");
    }
    vec![preset(
        environments,
        program_available(JQ),
        plugins.as_deref(),
    )]
}

/// What opencode takes from `environment`: the variable that is set only
/// for an agent with the environment, the jq filter adding it to the
/// config, and the filter's arguments.
fn config(environment: &str) -> Option<(&'static str, &'static str, String)> {
    let plugin = |name: &str| format!("--arg plugin \"${PLUGINS_VAR}/{name}\"");
    match environment {
        "harmonium" => Some((
            "HARMONIUM_MCP_SERVER",
            r#".mcp.harmonium = {type: "local", command: [$server, "--tools-only"]} | .plugin += [$plugin]"#,
            format!(
                "--arg server \"$HARMONIUM_MCP_SERVER\" \\\n    {}",
                plugin("messages")
            ),
        )),
        "agent state" => Some((
            "HARMONIUM_AGENT_STATE_FILE",
            ".plugin += [$plugin]",
            plugin("agent-state"),
        )),
        _ => None,
    }
}

/// The setup part adding what `environment` provides to opencode's config.
fn contribute(environment: &str) -> Contribution {
    let Some((guard, filter, args)) = config(environment) else {
        return Contribution::default();
    };
    let setup = format!(
        r#"# opencode: what `{environment}` provides, added to the config opencode
# reads from OPENCODE_CONFIG_CONTENT.
if [ -n "${{{PLUGINS_VAR}:-}}" ] && [ -n "${{{guard}:-}}" ] && command -v jq >/dev/null; then
  config=${{OPENCODE_CONFIG_CONTENT:-}}
  [ -n "$config" ] || config='{{}}'
  config=$(jq -c \
    {args} \
    '{filter}' <<<"$config")
  export OPENCODE_CONFIG_CONTENT="$config"
fi
"#
    );
    Contribution {
        setup,
        ..Contribution::default()
    }
}

/// The preset. opencode takes the task as `--prompt` (a positional argument
/// is a directory to open) and runs one-shot with `run`, whose `--model`
/// wants `provider/model`, hence a planner model of its own. All its flags
/// are set, so the settings dialog shows them.
///
/// With jq, it ticks the environments and sets where the plugins are.
/// opencode reads its config once per server, and by default all opencode
/// agents share one server: `--standalone` gives each its own.
fn preset(environments: &[&'static str], jq: bool, plugins: Option<&Path>) -> PresetRecord {
    let (command, env_presets, env) = if jq {
        // A path: used as it is, whatever characters it holds.
        let plugins = plugins.map(|dir| EnvVar::literal(PLUGINS_VAR, dir.to_string_lossy()));
        (
            format!("{COMMAND} --standalone"),
            environments.iter().map(|name| (*name).into()).collect(),
            Env::from_vars(plugins),
        )
    } else {
        (COMMAND.to_string(), Vec::new(), Env::default())
    };
    PresetRecord {
        id: COMMAND.into(),
        name: COMMAND.into(),
        command,
        env_presets,
        env,
        cli: AgentCli {
            prompt_flag: Some("--prompt".into()),
            resume_flag: Some("--continue".into()),
            oneshot_flags: Some("run".into()),
            model_flag: Some("--model".into()),
            planner_model: Some(PLANNER_MODEL.into()),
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
    fn opencode_takes_its_task_resume_and_plan_its_own_way() {
        let opencode = preset(&[], false, None);
        let presets = std::slice::from_ref(&opencode);
        let launch = agent(presets);
        // A positional argument would be a directory to open.
        assert_eq!(launch.with_task(), "opencode --prompt");
        assert_eq!(launch.start, "opencode", "a fresh restart is given no task");
        assert_eq!(launch.resume, "opencode --continue");
        assert_eq!(
            opencode.resolved(presets).planner_command("haiku"),
            format!("opencode run --model {PLANNER_MODEL}")
        );
    }

    /// The plugins are package directories, which is what opencode loads,
    /// and the preset names where they are.
    #[test]
    fn the_preset_names_the_plugins_installed() {
        let dir = plugins_dir().expect("found in the checkout");
        for name in PLUGINS {
            let package: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(dir.join(name).join("package.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(package["main"], "index.js");
            assert_eq!(package["type"], "module");
        }
        let opencode = preset(ENVIRONMENTS, true, Some(&dir));
        let var = &opencode.env.vars()[0];
        assert_eq!(var.name, PLUGINS_VAR);
        assert_eq!(Path::new(&var.value), dir);
        assert!(!var.expand, "a path, taken as it is");
        assert!(opencode.setup.is_empty());
    }

    /// The environments' setups run as a start runs them, one after the
    /// other with what those before exported, and with `vars` as the
    /// agent's: the config they export.
    fn exported(vars: &[(&str, &str)]) -> serde_json::Value {
        let mut vars: Vec<(String, String)> = vars
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        for environment in ENVIRONMENTS {
            let setup = contribute(environment).setup;
            let from = format!("environment `{environment}`");
            for (name, value) in
                crate::launch::run_setup(&from, &setup, &vars, &std::env::temp_dir()).unwrap()
            {
                vars.retain(|(other, _)| *other != name);
                vars.push((name, value));
            }
        }
        let config = vars
            .iter()
            .find(|(name, _)| name == "OPENCODE_CONFIG_CONTENT")
            .map_or("{}", |(_, value)| value.as_str());
        serde_json::from_str(if config.is_empty() { "{}" } else { config }).unwrap()
    }

    /// opencode is given the environments through their setups, which
    /// export them as config: added to what the user exported, and only
    /// what is ticked.
    #[test]
    fn opencode_is_given_the_environments_as_its_config() {
        let opencode = preset(ENVIRONMENTS, true, Some(Path::new("/plugins")));
        assert_eq!(opencode.env_presets, ["harmonium", "agent state"]);
        assert_eq!(opencode.command, "opencode --standalone");

        let ticked = [
            ("HARMONIUM_MCP_SERVER", "/control/harmonium-mcp"),
            ("HARMONIUM_AGENT_STATE_FILE", "/state/a/state"),
            (PLUGINS_VAR, "/plugins"),
        ];
        let server = serde_json::json!({
            "type": "local",
            "command": ["/control/harmonium-mcp", "--tools-only"],
        });
        let user = r#"{"plugin":["mine"],"mcp":{"theirs":{"type":"remote"}},"model":"a/b"}"#;
        let mut with_user = ticked.to_vec();
        with_user.push(("OPENCODE_CONFIG_CONTENT", user));
        assert_eq!(
            exported(&with_user),
            serde_json::json!({
                "plugin": ["mine", "/plugins/messages", "/plugins/agent-state"],
                "mcp": {"theirs": {"type": "remote"}, "harmonium": server},
                "model": "a/b",
            }),
            "the user's config is kept, ours added"
        );
        assert_eq!(
            exported(&ticked),
            serde_json::json!({
                "mcp": {"harmonium": server},
                "plugin": ["/plugins/messages", "/plugins/agent-state"],
            })
        );
        assert_eq!(
            exported(&[ticked[1], ticked[2]]),
            serde_json::json!({"plugin": ["/plugins/agent-state"]}),
            "each environment alone"
        );
        assert_eq!(
            exported(&[(PLUGINS_VAR, "/plugins")]),
            serde_json::json!({}),
            "unticked, or the planner: nothing is added"
        );
        assert_eq!(
            exported(&ticked[..2]),
            serde_json::json!({}),
            "without the preset's plugins, another agent: nothing is added"
        );

        // Without jq, opencode as it is, extending nothing.
        let plain = preset(ENVIRONMENTS, false, None);
        assert_eq!(plain.command, "opencode");
        assert!(plain.env_presets.is_empty());

        let launch = agent(std::slice::from_ref(&opencode));
        assert_eq!(launch.with_task(), "opencode --standalone --prompt");
        assert_eq!(launch.resume, "opencode --standalone --continue");
    }
}
