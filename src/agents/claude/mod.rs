//! claude (Claude Code): its presets, the default agent's spelling, and what
//! it takes from harmonium's environments.
//!
//! [`PARTS`] says, per environment, what this module adds to it, using the
//! environment's own variables:
//!
//! - an array of claude's flags, such as `HARMONIUM_MCP_CLAUDE_FLAGS`;
//! - an array of claude-isol's flags: what a sandbox mounts and which
//!   sockets it brings in. An addition, so the user can change it;
//! - a setup part that adds hooks to claude's settings file,
//!   `$HARMONIUM_CLAUDE_SETTINGS`.
//!
//! The presets name the arrays in their commands. Their setup makes the
//! settings file, empty, for every start, then runs the environments'
//! setups, which add their hooks; their command passes it with `--settings`.
//! claude reads only the last `--settings`, so there is one file for all
//! environments. An agent started without the preset's setup gets no file
//! and no hooks.
//!
//! The file is in a temp directory no sandbox mounts. claude-isol reads it
//! outside the sandbox and passes its contents to claude, so the session
//! cannot change its hooks. A wrapper that passes the path on instead would
//! need the file mounted read-only.

mod presets;

use gpui::App;

use crate::extension::{AgentInfo, AutoAnswer, Extension, Host, LaunchAdditions};
use crate::state::{ActivityWord, Agent, Contribution, DefaultAgent, EnvVar};

/// What core needs from this module.
pub const AGENT: Agent = Agent {
    presets: presets::seeded,
    contribute,
    default: Some(DefaultAgent {
        command: COMMAND,
        prompt_flag: "",
        resume_flag: "--continue",
        oneshot_flags: "-p",
        model_flag: "--model",
    }),
};

/// The program claude runs as.
const COMMAND: &str = "claude";

/// The environments claude takes something from, by name.
const MCP: &str = "harmonium";
const AGENT_STATE: &str = "agent state";

/// The settings file the presets' setup makes and the environments' setups
/// add hooks to.
const SETTINGS_VAR: &str = "HARMONIUM_CLAUDE_SETTINGS";

/// A bash array added to an environment.
struct Array {
    name: &'static str,
    words: &'static [&'static str],
}

impl Array {
    fn var(&self) -> EnvVar {
        EnvVar::expanded(self.name, format!("({})", self.words.join(" ")))
    }

    /// How a command names it: `"${NAME[@]}"`, so each word stays one
    /// argument, and an unset array is no argument at all.
    fn named(&self) -> String {
        format!("\"${{{}[@]}}\"", self.name)
    }
}

/// Hooks an environment adds to claude's settings: jq arguments, each a
/// name and the variable holding its value, and the hooks built of them.
struct Hooks {
    args: &'static [(&'static str, &'static str)],
    hooks: fn() -> Vec<Hook>,
}

/// What claude takes from one environment.
struct Part {
    environment: &'static str,
    flags: Option<Array>,
    sandbox_flags: Option<Array>,
    hooks: Option<Hooks>,
}

/// claude's flags are each in `--flag=value` form: its options take any
/// number of values, so with a space the task after them would be read as
/// one more.
const PARTS: &[Part] = &[
    Part {
        environment: MCP,
        flags: Some(Array {
            name: "HARMONIUM_MCP_CLAUDE_FLAGS",
            words: &[
                r#"--mcp-config="$HARMONIUM_MCP_CONFIG""#,
                "--dangerously-load-development-channels=server:harmonium",
                "--allowedTools=mcp__harmonium",
            ],
        }),
        // The agent's share, read-only, where the control directory is. The
        // socket is passed on its own: under `--vm` a share is a virtiofs
        // one, which carries a socket's file but not a connection to it.
        sandbox_flags: Some(Array {
            name: "HARMONIUM_MCP_CLAUDE_ISOL_FLAGS",
            words: &[
                r#"-v "$HARMONIUM_MCP_SHARE:$HARMONIUM_CONTROL_DIR:ro""#,
                r#"--socket "$HARMONIUM_MCP_SOCKET""#,
            ],
        }),
        hooks: Some(Hooks {
            args: &[
                ("server", "HARMONIUM_MCP_SERVER"),
                ("agent", "HARMONIUM_TASK_AGENT_ID"),
                ("socket", "HARMONIUM_MCP_SOCKET"),
                ("token", "HARMONIUM_MCP_TOKEN_FILE"),
            ],
            hooks: file_hooks,
        }),
    },
    Part {
        environment: AGENT_STATE,
        flags: None,
        // The agent's own directory, which holds its file and nothing of
        // any other agent's.
        sandbox_flags: Some(Array {
            name: "HARMONIUM_AGENT_STATE_CLAUDE_ISOL_FLAGS",
            words: &[r#"-v "$HARMONIUM_AGENT_STATE_AGENT_DIR:$HARMONIUM_AGENT_STATE_AGENT_DIR""#],
        }),
        hooks: Some(Hooks {
            args: &[("file", "HARMONIUM_AGENT_STATE_FILE")],
            hooks: activity_hooks,
        }),
    },
];

/// What claude needs added to `environment`. All of it is for an agent's
/// session, so none of it goes to the planner.
fn contribute(environment: &str) -> Contribution {
    let Some(part) = PARTS.iter().find(|part| part.environment == environment) else {
        return Contribution::default();
    };
    let mut added = Contribution::default();
    if let Some(flags) = &part.flags {
        added.fixed.push(flags.var());
    }
    if let Some(sandbox_flags) = &part.sandbox_flags {
        added.additions.push(sandbox_flags.var());
    }
    added.agent_only = added
        .fixed
        .iter()
        .chain(&added.additions)
        .map(|var| var.name.clone())
        .collect();
    if let Some(hooks) = &part.hooks {
        added.setup = hooks_setup(environment, hooks);
    }
    added
}

/// One hook in claude's settings: on `event`, narrowed by `matcher` to the
/// tools or notification types it names, run `handler` with `command`, a
/// jq expression over the [`Hooks::args`].
#[derive(Clone, Debug, PartialEq)]
struct Hook {
    event: &'static str,
    matcher: Option<&'static str>,
    /// The handler without its command: `type`, and whatever else it sets.
    handler: serde_json::Value,
    command: String,
}

/// Each word written to the activity file, and the claude events that
/// write it.
///
/// Left out:
/// - Interrupting (Esc) fires no event, mid-answer or at a permission
///   dialog. `idle_prompt`, sent once the prompt has been unused for a
///   minute, brings such a session back to done.
/// - `permission_prompt` notifications come seconds after the dialog,
///   possibly after it was answered; `PermissionRequest` comes with it, and
///   covers `AskUserQuestion` too.
const ACTIVITY: &[(&str, Option<&str>, ActivityWord)] = &[
    ("SessionStart", None, ActivityWord::Idle),
    ("UserPromptSubmit", None, ActivityWord::Working),
    ("PostToolUse", None, ActivityWord::Working),
    ("PostToolUseFailure", None, ActivityWord::Working),
    ("PermissionDenied", None, ActivityWord::Working),
    ("ElicitationResult", None, ActivityWord::Working),
    ("PermissionRequest", None, ActivityWord::Waiting),
    ("Elicitation", None, ActivityWord::Waiting),
    ("Stop", None, ActivityWord::Done),
    ("StopFailure", None, ActivityWord::Done),
    ("Notification", Some("idle_prompt"), ActivityWord::Done),
];

/// The hooks writing each word to `$file`. The path goes into the settings
/// as it is: the hook's shell may not have the variable, in a sandbox say.
fn activity_hooks() -> Vec<Hook> {
    ACTIVITY
        .iter()
        .map(|(event, matcher, word)| Hook {
            event,
            matcher: *matcher,
            handler: serde_json::json!({"type": "command"}),
            command: format!("\"printf {} > \" + ($file | @sh)", word.as_str()),
        })
        .collect()
}

/// The tools that write files, which ask harmonium first: the user may have
/// edits of the file not saved yet.
const EDIT_TOOLS: &str = "Edit|Write|MultiEdit|NotebookEdit";

/// How long the hook may wait for the user to answer, in seconds: as long
/// as `harmonium-mcp --before-edit` waits.
const EDIT_HOOK_TIMEOUT: u64 = 15 * 60;

/// How long a turn may wait for harmonium's note, in seconds.
const NOTICE_HOOK_TIMEOUT: u64 = 10;

/// The hooks asking harmonium about the files the user has open in it,
/// with edits not saved yet: as a prompt is sent, for a note claude adds to
/// the turn, and before an edit tool writes a file, which the user may then
/// stop. See `harmonium-mcp --unsaved-notice` and `--before-edit`.
/// Everything they need is in their command, as for [`activity_hooks`].
fn file_hooks() -> Vec<Hook> {
    let command = |flag: &str| {
        format!(
            "\"HARMONIUM_MCP_TOKEN_FILE=\" + ($token | @sh) + \" \" + ($server | @sh) \
             + \" {flag} --agent \" + ($agent | @sh) + \" --socket \" + ($socket | @sh)"
        )
    };
    vec![
        Hook {
            event: "UserPromptSubmit",
            matcher: None,
            handler: serde_json::json!({"type": "command", "timeout": NOTICE_HOOK_TIMEOUT}),
            command: command("--unsaved-notice"),
        },
        Hook {
            event: "PreToolUse",
            matcher: Some(EDIT_TOOLS),
            handler: serde_json::json!({"type": "command", "timeout": EDIT_HOOK_TIMEOUT}),
            command: command("--before-edit"),
        },
    ]
}

/// The jq program adding `hooks` to a settings file. Each is appended to
/// its event's list, so the hooks of other environments stay.
fn jq_program(hooks: &[Hook]) -> String {
    let json = |value: &serde_json::Value| value.to_string();
    hooks
        .iter()
        .map(|hook| {
            let head = match hook.matcher {
                Some(matcher) => json(&serde_json::json!({ "matcher": matcher })),
                None => "{}".to_string(),
            };
            format!(
                ".hooks[{event}] += [{head} + {{hooks: [{handler} + {{command: ({command})}}]}}]",
                event = json(&hook.event.into()),
                handler = json(&hook.handler),
                command = hook.command,
            )
        })
        .collect::<Vec<_>>()
        .join("\n  | ")
}

/// The setup part adding `hooks` to the settings file. It does nothing
/// without the file: for the planner, which runs no setup, or an agent
/// started without the preset's setup.
fn hooks_setup(environment: &str, hooks: &Hooks) -> String {
    let program = jq_program(&(hooks.hooks)());
    // The program is one single-quoted word.
    assert!(!program.contains('\''), "{program}");
    let args: String = hooks
        .args
        .iter()
        // Unset, as for an agent started without the environment's own
        // variables, is empty rather than an error under `set -u`.
        .map(|(name, var)| format!(" --arg {name} \"${{{var}:-}}\""))
        .collect();
    format!(
        r#"# claude: the hooks for what `{environment}` provides, added to the
# settings file the claude preset's setup made for this start.
if [ -n "${{{SETTINGS_VAR}:-}}" ]; then
  if command -v jq >/dev/null; then
    jq{args} '
  {program}
' "${SETTINGS_VAR}" >"${SETTINGS_VAR}.new"
    mv -f "${SETTINGS_VAR}.new" "${SETTINGS_VAR}"
  else
    echo "claude gets no hooks from \`{environment}\`: jq is not installed" >&2
  fi
fi
"#
    )
}

/// claude asks whether to load a development channel on every start; this
/// is the option it preselects.
const CHANNEL_PROMPT: &str = "I am using this for local development";

/// Answer the channel prompt for agents with the `harmonium` environment.
///
/// To be removed: the one thing claude takes that no preset or environment
/// can say. It goes once messages reach claude through a hook instead of a
/// development channel, and `--dangerously-load-development-channels`, which
/// brings the prompt, goes with it.
pub fn install(host: &Host, cx: &mut App) {
    host.register_extension(ChannelPrompt, cx);
}

struct ChannelPrompt;

impl Extension for ChannelPrompt {
    fn launch(&self, agent: &AgentInfo, _cx: &App) -> LaunchAdditions {
        LaunchAdditions {
            auto_answers: agent
                .has_environment(MCP)
                .then(|| AutoAnswer {
                    screen_contains: CHANNEL_PROMPT.into(),
                    input: "\r".into(),
                })
                .into_iter()
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::{resolve_env, Resolution};
    use crate::state::Env;

    /// What each environment sets itself, for agent `a1`.
    const PROVIDED: &[(&str, &str)] = &[
        ("HARMONIUM_MCP_CONFIG", "/control/agents/a1.json"),
        ("HARMONIUM_MCP_SHARE", "/control/shares/a1"),
        ("HARMONIUM_CONTROL_DIR", "/control"),
        ("HARMONIUM_MCP_SOCKET", "/control/sock"),
        ("HARMONIUM_AGENT_STATE_FILE", "/state dir/a1/state"),
        ("HARMONIUM_AGENT_STATE_AGENT_DIR", "/state dir/a1"),
    ];

    /// The arrays added to `environment`, resolved for agent `a1`.
    fn arrays(environment: &str) -> Vec<(String, Vec<String>)> {
        let added = contribute(environment);
        let env = Env::from_vars(added.fixed.into_iter().chain(added.additions));
        let base: Vec<(String, String)> = PROVIDED
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        resolve_env(std::slice::from_ref(&env), &base)
            .vars
            .into_iter()
            .filter_map(|resolved| match resolved.result {
                Ok(Resolution::Array { elements, .. }) => Some((resolved.var.name, elements)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn each_environment_gives_claude_its_own_flags() {
        assert_eq!(
            arrays(MCP),
            [
                (
                    "HARMONIUM_MCP_CLAUDE_FLAGS".to_string(),
                    vec![
                        "--mcp-config=/control/agents/a1.json".to_string(),
                        "--dangerously-load-development-channels=server:harmonium".into(),
                        "--allowedTools=mcp__harmonium".into(),
                    ]
                ),
                (
                    "HARMONIUM_MCP_CLAUDE_ISOL_FLAGS".to_string(),
                    vec![
                        "-v".to_string(),
                        "/control/shares/a1:/control:ro".into(),
                        "--socket".into(),
                        "/control/sock".into(),
                    ]
                ),
            ]
        );
        assert_eq!(
            arrays(AGENT_STATE),
            [(
                "HARMONIUM_AGENT_STATE_CLAUDE_ISOL_FLAGS".to_string(),
                vec!["-v".to_string(), "/state dir/a1:/state dir/a1".into()]
            )]
        );
        for part in PARTS {
            let added = contribute(part.environment);
            for var in added.fixed.iter().chain(&added.additions) {
                assert!(added.agent_only.contains(&var.name), "{}", var.name);
            }
        }
        assert!(!contribute(MCP).setup.is_empty(), "the edit hook");
        assert_eq!(contribute("other"), Contribution::default());
    }

    /// The settings file after `agent state`'s setup ran on one holding
    /// `before`, with `vars` as the agent's.
    fn after_setup(before: &str, vars: &[(&str, &str)]) -> serde_json::Value {
        let dir =
            crate::state::data_dir().join(format!("claude-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("settings.json");
        std::fs::write(&settings, before).unwrap();
        let mut vars: Vec<(String, String)> = vars
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        vars.push((SETTINGS_VAR.into(), settings.to_string_lossy().into_owned()));
        let setup = contribute(AGENT_STATE).setup;
        crate::launch::run_setup("environment `agent state`", &setup, &vars, &dir).unwrap();
        let written = serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        written
    }

    #[test]
    fn every_hook_writes_its_word_to_the_state_file() {
        let settings = after_setup(
            "{}",
            &[("HARMONIUM_AGENT_STATE_FILE", "/state dir/a1/state")],
        );
        let stop = &settings["hooks"]["Stop"][0];
        assert_eq!(
            stop["hooks"][0],
            serde_json::json!({
                "type": "command",
                "command": "printf done > '/state dir/a1/state'",
            })
        );
        assert!(stop.get("matcher").is_none());
        assert_eq!(
            settings["hooks"]["Notification"][0]["matcher"],
            "idle_prompt"
        );
        assert_eq!(settings["hooks"].as_object().unwrap().len(), ACTIVITY.len());
    }

    /// As a prompt is sent, and before an edit tool writes, harmonium is
    /// asked, by a command that needs nothing from the hook's own
    /// environment.
    #[test]
    fn an_edit_asks_harmonium_first() {
        let dir =
            crate::state::data_dir().join(format!("claude-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("settings.json");
        std::fs::write(&settings, "{}").unwrap();
        let vars: Vec<(String, String)> = [
            ("HARMONIUM_MCP_SERVER", "/control dir/harmonium-mcp"),
            ("HARMONIUM_TASK_AGENT_ID", "a1"),
            ("HARMONIUM_MCP_SOCKET", "/control dir/sock"),
            ("HARMONIUM_MCP_TOKEN_FILE", "/control dir/agents/a1.token"),
            (SETTINGS_VAR, settings.to_str().unwrap()),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .into();
        let setup = contribute(MCP).setup;
        crate::launch::run_setup("environment `harmonium`", &setup, &vars, &dir).unwrap();
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let notice = &written["hooks"]["UserPromptSubmit"][0]["hooks"][0];
        assert_eq!(
            notice["command"],
            "HARMONIUM_MCP_TOKEN_FILE='/control dir/agents/a1.token' \
             '/control dir/harmonium-mcp' --unsaved-notice --agent 'a1' \
             --socket '/control dir/sock'"
        );
        let hook = &written["hooks"]["PreToolUse"][0];
        assert_eq!(hook["matcher"], EDIT_TOOLS);
        assert_eq!(
            hook["hooks"][0],
            serde_json::json!({
                "type": "command",
                "timeout": EDIT_HOOK_TIMEOUT,
                "command": "HARMONIUM_MCP_TOKEN_FILE='/control dir/agents/a1.token' \
                            '/control dir/harmonium-mcp' --before-edit --agent 'a1' \
                            --socket '/control dir/sock'",
            })
        );
    }

    /// Hooks already in the file stay: each is appended to its event's list.
    #[test]
    fn hooks_are_added_to_what_the_file_holds() {
        let other = r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"other"}]}]}}"#;
        let settings = after_setup(other, &[("HARMONIUM_AGENT_STATE_FILE", "/s")]);
        let stop = settings["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2);
        assert_eq!(stop[0]["hooks"][0]["command"], "other");
        assert_eq!(stop[1]["hooks"][0]["command"], "printf done > '/s'");
    }

    /// Without the settings file, as for the planner, the setup does nothing.
    #[test]
    fn without_a_settings_file_no_hooks() {
        let setup = contribute(AGENT_STATE).setup;
        let exports = crate::launch::run_setup("setup", &setup, &[], &std::env::temp_dir())
            .expect("it runs without the agent's variables");
        assert!(exports.is_empty(), "{exports:?}");
    }
}
