//! opencode (opencode.ai): its preset, and two plugins that give it what
//! claude gets from harmonium's environments.
//!
//! opencode takes no flags for MCP servers or plugins; it reads a config
//! from `OPENCODE_CONFIG_CONTENT` on top of its config files. Its preset's
//! setup writes into that config what the environments ticked provide:
//!
//! - **harmonium**: the server, for its tools. opencode shows no channel
//!   messages, so the server runs `--tools-only`, and `messages.js` takes
//!   the agent's messages instead: it connects to harmonium's socket as the
//!   agent and hands each one to opencode as a synthetic message.
//! - **agent state**: `agent-state.js`, which writes what opencode's events
//!   say it is doing where harmonium reads it. opencode has no hooks.
//!
//! The plugins are installed under the data directory, which this module's
//! own environment, `opencode`, names for the setup.

use std::path::Path;

use gpui::App;

use crate::extension::{Extension, Host, ProvidedEnvironment};
use crate::log;
use crate::state::{
    self, environment_names, program_available, AgentCli, PresetRecord, SeededAgent,
    SeededEnvironment, PARENT_SETUP_VAR,
};

/// The program opencode runs as, and the name of its preset.
const COMMAND: &str = "opencode";

/// What the preset's setup builds opencode's config with.
const JQ: &str = "jq";

/// The planner's model as opencode names it: the settings' `haiku` is
/// claude's name for it, which opencode refuses ("Invalid model reference").
pub const PLANNER_MODEL: &str = "anthropic/claude-haiku-4-5";

/// This module's environment, which names where the plugins are.
const ENVIRONMENT: &str = "opencode";

/// The directory holding each plugin, by the plugin's name.
const PLUGINS_VAR: &str = "HARMONIUM_OPENCODE_PLUGINS";

/// Each plugin, a package directory of its own: opencode loads no lone file.
const PLUGINS: &[(&str, &str)] = &[
    ("messages", include_str!("messages.js")),
    ("agent-state", include_str!("agent-state.js")),
];

/// What core seeds for opencode.
pub const SEEDED: SeededAgent = SeededAgent {
    preset: |environments| {
        program_available(COMMAND).then(|| preset(environments, program_available(JQ)))
    },
    migrate,
};

/// Install the plugins and offer the environment that names them.
pub fn install(host: &Host, cx: &mut App) {
    let dir = state::data_dir().join("opencode");
    if let Err(error) = install_plugins(&dir) {
        log::error(format!(
            "opencode: the plugins are not installed in {}: {error:#}",
            dir.display()
        ));
    }
    host.register_extension(
        OpencodeExtension {
            environment: environment(&dir),
        },
        cx,
    );
}

/// Write each plugin into `dir/<name>`, read-only: what an agent runs is not
/// for it to change.
fn install_plugins(dir: &Path) -> anyhow::Result<()> {
    for (name, script) in PLUGINS {
        let plugin = dir.join(name);
        std::fs::create_dir_all(&plugin)?;
        let package = serde_json::json!({
            "name": format!("harmonium-{name}"),
            "type": "module",
            "main": "index.js",
        });
        let write = |file: &str, contents: &[u8]| {
            crate::fsutil::write_atomic(&plugin.join(file), contents, Some(0o444))
        };
        write("package.json", package.to_string().as_bytes())?;
        write("index.js", script.as_bytes())?;
    }
    Ok(())
}

fn environment(dir: &Path) -> ProvidedEnvironment {
    ProvidedEnvironment {
        name: ENVIRONMENT.into(),
        // A path: used as it is, whatever characters it holds.
        fixed: state::Env::from_vars([state::EnvVar::literal(
            PLUGINS_VAR,
            dir.to_string_lossy().into_owned(),
        )]),
        default_additions: state::Env::default(),
        // The plugins do nothing without the agent's own variables, which
        // the planner does not get.
        agent_only: Vec::new(),
    }
}

struct OpencodeExtension {
    environment: ProvidedEnvironment,
}

impl Extension for OpencodeExtension {
    fn environments(&self, _cx: &App) -> Vec<ProvidedEnvironment> {
        vec![self.environment.clone()]
    }
}

/// The preset's setup: after the environments' own setups, what they provide
/// goes into opencode's config, added to what the user exported there. Each
/// part only where its environment is ticked, and the plugins only where this
/// module's is.
fn setup() -> String {
    format!(
        r#"# The environments' own setups.
eval "${PARENT_SETUP_VAR}"

# opencode reads OPENCODE_CONFIG_CONTENT on top of its config files: what
# the environments provide goes in with what you exported there.
config=${{OPENCODE_CONFIG_CONTENT:-}}
[ -n "$config" ] || config='{{}}'
plugins=${{{PLUGINS_VAR}:-}}
plugin() {{
  config=$(jq -c --arg plugin "$plugins/$1" '.plugin += [$plugin]' <<<"$config")
}}

# harmonium: its server for the tools, and the plugin for messages, which
# opencode does not show as a channel.
if [ -n "${{HARMONIUM_MCP_SERVER:-}}" ]; then
  config=$(jq -c --arg server "$HARMONIUM_MCP_SERVER" \
    '.mcp.harmonium = {{type: "local", command: [$server, "--tools-only"]}}' <<<"$config")
  [ -z "$plugins" ] || plugin messages
fi

# agent state: the plugin that says what opencode is doing.
[ -z "$plugins" ] || [ -z "${{HARMONIUM_AGENT_STATE_FILE:-}}" ] || plugin agent-state

export OPENCODE_CONFIG_CONTENT="$config"
"#
    )
}

/// opencode, which spells two of the four things differently from claude:
/// its TUI takes the task as `--prompt` (a positional argument is a
/// directory to open), and it runs one-shot with the `run` subcommand,
/// whose `--model` wants `provider/model` — so it has a planner model of
/// its own, see [`PLANNER_MODEL`]. All of them are set rather than
/// inherited from claude's spelling, so the settings dialog shows what
/// opencode takes.
///
/// With `jq`, it extends the environments and its own, and its setup gives
/// opencode what they provide. opencode reads its config once per server,
/// and by default every opencode shares one server in the background,
/// started with whichever agent came first: `--standalone` gives each agent
/// its own.
fn preset(environments: &[SeededEnvironment], jq: bool) -> PresetRecord {
    let (command, env_presets, setup) = if jq {
        let mut names = environment_names(environments);
        names.push(ENVIRONMENT.into());
        (format!("{COMMAND} --standalone"), names, setup())
    } else {
        (COMMAND.to_string(), Vec::new(), String::new())
    };
    PresetRecord {
        name: COMMAND.into(),
        command,
        env_presets,
        setup,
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

fn migrate(presets: &mut [PresetRecord], environments: &[SeededEnvironment]) {
    migrate_planner_model(presets);
    migrate_bare(presets, environments, program_available(JQ));
}

/// Give an opencode preset seeded before presets had a planner model of
/// their own the one it is seeded with now: without it the planner hands
/// opencode claude's `haiku`, and every spawn planned through it fails.
/// Only a preset still exactly as it was seeded is touched.
fn migrate_planner_model(presets: &mut [PresetRecord]) {
    let seeded = preset(&[], false);
    let before = AgentCli {
        planner_model: None,
        ..seeded.cli.clone()
    };
    for preset in presets {
        if preset.command.trim() == seeded.command
            && preset.parent.is_none()
            && preset.cli == before
        {
            log::info(format!(
                "preset `{}`: now plans with {PLANNER_MODEL}",
                preset.name
            ));
            preset.cli.planner_model = seeded.cli.planner_model.clone();
        }
    }
}

/// An opencode preset still as it was first seeded, naming nothing, brought
/// up to the one seeded now: the environments ticked and the setup that
/// hands them to opencode. Only where jq is installed, as when seeding.
fn migrate_bare(presets: &mut [PresetRecord], environments: &[SeededEnvironment], jq: bool) {
    if !jq {
        return;
    }
    let Some(preset) = presets.iter_mut().find(|preset| {
        preset.name == COMMAND
            && preset.parent.is_none()
            && preset.command.trim() == COMMAND
            && preset.env_presets.is_empty()
            && preset.env.vars().is_empty()
            && preset.setup.trim().is_empty()
    }) else {
        return;
    };
    let seeded = self::preset(environments, true);
    log::info(format!(
        "preset `{}`: now hands opencode its environments: `{}`",
        preset.name, seeded.command
    ));
    preset.command = seeded.command;
    preset.env_presets = seeded.env_presets;
    preset.setup = seeded.setup;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{AgentRecord, PresetSetup, Runs, Setup};

    /// Environments as the extensions hand them over, spelled out.
    const ENVIRONMENTS: &[SeededEnvironment] = &[
        SeededEnvironment {
            name: "harmonium",
            claude_flags: "\"${HARMONIUM_MCP_CLAUDE_FLAGS[@]}\"",
            sandbox_flags: "\"${HARMONIUM_CLAUDE_ISOL_FLAGS[@]}\"",
        },
        SeededEnvironment {
            name: "agent state",
            claude_flags: "\"${HARMONIUM_AGENT_STATE_CLAUDE_FLAGS[@]}\"",
            sandbox_flags: "\"${HARMONIUM_AGENT_STATE_CLAUDE_ISOL_FLAGS[@]}\"",
        },
    ];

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
        let opencode = preset(&[], false);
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

    /// The plugins are package directories, which is what opencode loads.
    #[test]
    fn each_plugin_is_installed_where_the_environment_names() {
        let dir = state::data_dir().join(format!("opencode-{}", uuid::Uuid::new_v4().simple()));
        install_plugins(&dir).unwrap();
        for (name, script) in PLUGINS {
            let package: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(dir.join(name).join("package.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(package["main"], "index.js");
            let installed = std::fs::read_to_string(dir.join(name).join("index.js")).unwrap();
            assert_eq!(&installed, script);
        }
        // Installed again over its read-only files, as every start does.
        install_plugins(&dir).unwrap();
        let env = environment(&dir).with_additions(None).env;
        assert_eq!(env.vars()[0].name, PLUGINS_VAR);
        assert_eq!(Path::new(&env.vars()[0].value), dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The setup, run as a start runs it — folded, handed an environment's
    /// setup, with `vars` as the agent's — gives the config it exports.
    fn exported(preset: &PresetRecord, vars: &[(&str, &str)]) -> serde_json::Value {
        let folded = preset.resolved(std::slice::from_ref(preset)).setup;
        let setup = PresetSetup::new("preset `opencode`".into(), &folded).unwrap();
        let environment = Setup {
            environment: "mine".into(),
            script: "export FROM_ENVIRONMENT=ran".into(),
        };
        let script = setup.script(std::slice::from_ref(&environment));
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        let exports: std::collections::HashMap<String, String> =
            crate::launch::run_setup(&setup.from, &script, &vars, &std::env::temp_dir())
                .unwrap()
                .into_iter()
                .collect();
        assert_eq!(exports.len(), 2, "{exports:?}");
        assert_eq!(
            exports["FROM_ENVIRONMENT"], "ran",
            "the environments' setups ran"
        );
        serde_json::from_str(&exports["OPENCODE_CONFIG_CONTENT"]).unwrap()
    }

    /// opencode is given the environments through its preset's setup, which
    /// exports them as config: added to what the user exported, and only
    /// what is ticked.
    #[test]
    fn opencode_is_given_the_environments_as_its_config() {
        let opencode = preset(ENVIRONMENTS, true);
        assert_eq!(
            opencode.env_presets,
            ["harmonium", "agent state", "opencode"]
        );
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
            exported(&opencode, &with_user),
            serde_json::json!({
                "plugin": ["mine", "/plugins/messages", "/plugins/agent-state"],
                "mcp": {"theirs": {"type": "remote"}, "harmonium": server},
                "model": "a/b",
            }),
            "the user's config is kept, ours added"
        );
        let mut alone = ticked.to_vec();
        alone.push(("OPENCODE_CONFIG_CONTENT", ""));
        assert_eq!(
            exported(&opencode, &alone),
            serde_json::json!({
                "mcp": {"harmonium": server},
                "plugin": ["/plugins/messages", "/plugins/agent-state"],
            })
        );
        assert_eq!(
            exported(&opencode, &ticked[..2]),
            serde_json::json!({"mcp": {"harmonium": server}}),
            "without this module's environment, no plugins"
        );
        assert_eq!(
            exported(&opencode, &[("OPENCODE_CONFIG_CONTENT", "")]),
            serde_json::json!({}),
            "unticked, nothing is added"
        );

        // Without jq, opencode as it is, extending nothing.
        let plain = preset(ENVIRONMENTS, false);
        assert_eq!(plain.command, "opencode");
        assert!(plain.env_presets.is_empty());
        assert!(plain.setup.is_empty());

        let launch = agent(std::slice::from_ref(&opencode));
        assert_eq!(launch.with_task(), "opencode --standalone --prompt");
        assert_eq!(launch.resume, "opencode --standalone --continue");
    }

    /// An opencode preset saved before presets had a planner model is given
    /// opencode's, so planning through it stops failing; one the user has
    /// changed is theirs and keeps what it has.
    #[test]
    fn a_saved_opencode_preset_gets_its_planner_model() {
        let saved = |oneshot: &str| PresetRecord {
            name: "opencode".into(),
            command: "opencode".into(),
            cli: AgentCli {
                planner_model: None,
                oneshot_flags: Some(oneshot.into()),
                ..preset(&[], false).cli
            },
            ..PresetRecord::default()
        };
        let mut presets = vec![saved("run"), saved("run --print-logs")];
        migrate_planner_model(&mut presets);
        assert_eq!(presets[0].cli, preset(&[], false).cli);
        assert_eq!(presets[1].cli.planner_model, None);
    }

    /// opencode as it was first seeded, naming nothing, takes up the
    /// environments where jq is installed; one the user changed is theirs.
    #[test]
    fn a_bare_opencode_preset_is_given_the_environments() {
        let bare = |command: &str| PresetRecord {
            name: "opencode".into(),
            command: command.into(),
            ..PresetRecord::default()
        };
        let mut presets = vec![bare("opencode"), bare("opencode --auto")];
        migrate_bare(&mut presets, ENVIRONMENTS, false);
        assert_eq!(presets[0].command, "opencode", "not without jq");
        migrate_bare(&mut presets, ENVIRONMENTS, true);
        let seeded = preset(ENVIRONMENTS, true);
        assert_eq!(presets[0].command, seeded.command);
        assert_eq!(presets[0].env_presets, seeded.env_presets);
        assert_eq!(presets[0].setup, seeded.setup);
        assert_eq!(presets[1].command, "opencode --auto", "customised");
        assert!(presets[1].env_presets.is_empty());
    }
}
