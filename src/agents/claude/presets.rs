//! claude's presets: plain claude, and where `claude-isol` is installed, a
//! base sandbox and the two built on it.

use crate::state::{program_available, words, AgentCli, Env, PresetRecord, PARENT_COMMAND_VAR};

use super::{Part, COMMAND, PARTS, SETTINGS_VAR};

/// Mounts the project's git root into a sandboxed agent at its own path. An
/// agent's workdir is usually a worktree whose `.git` is a *file* pointing
/// into `<git root>/.git/worktrees/…`, so a sandbox that sees only the
/// workdir has no working git, nor the build caches next to it. `-v` is
/// understood by both of claude-isol's modes and must come before the `--`:
/// everything after it goes to claude.
const MOUNT_GIT_ROOT: &str = "-v $HARMONIUM_TASK_GIT_ROOT:$HARMONIUM_TASK_GIT_ROOT";

/// The sandbox wrapper.
const ISOLATION_WRAPPER: &str = "claude-isol";

/// The plain preset.
const PLAIN_PRESET: &str = "claude-code";

/// The shipped preset the two sandboxes are built on.
const ISOLATION_BASE_PRESET: &str = "claude-code isolated base";

/// The two sandboxes built on [`ISOLATION_BASE_PRESET`], and the flag that
/// tells them apart.
const SEEDED_SANDBOXES: &[(&str, &str)] = &[
    ("claude-code isolated bubblewrap", "--local"),
    ("claude-code isolated container", ""),
];

/// The presets, ticking `environments`. The sandboxed ones only where
/// `claude-isol` is installed.
pub(super) fn seeded(environments: &[&'static str]) -> Vec<PresetRecord> {
    seeded_presets(program_available(ISOLATION_WRAPPER), environments)
}

/// What the presets take from `environments`: the arrays their commands
/// name, and the setup making the settings file if any of them brings
/// hooks.
struct Named {
    flags: String,
    sandbox_flags: String,
    setup: String,
}

fn named(environments: &[&'static str]) -> Named {
    let parts: Vec<&Part> = PARTS
        .iter()
        .filter(|part| environments.contains(&part.environment))
        .collect();
    let mut flags: Vec<String> = parts
        .iter()
        .filter_map(|part| part.flags.as_ref().map(|flags| flags.named()))
        .collect();
    let sandbox_flags: Vec<String> = parts
        .iter()
        .filter_map(|part| part.sandbox_flags.as_ref().map(|flags| flags.named()))
        .collect();
    let hooked = parts.iter().any(|part| part.hooks.is_some());
    if hooked {
        // Not in an array: arrays are resolved before the setup makes the
        // file. The planner runs no setup, and gets no flag.
        flags.push(format!(
            "${{{SETTINGS_VAR}:+--settings=\"${SETTINGS_VAR}\"}}"
        ));
    }
    Named {
        flags: flags.join(" "),
        sandbox_flags: sandbox_flags.join(" "),
        setup: if hooked {
            settings_setup()
        } else {
            String::new()
        },
    }
}

/// The setup making claude's settings file, empty and new for every start
/// and outside every directory a sandbox mounts, then running the
/// environments' setups, which add their hooks to it.
fn settings_setup() -> String {
    format!(
        r#"# claude's settings, made for this start: the environments' setups
# below add their hooks to it.
export {SETTINGS_VAR}="$(mktemp -d)/settings.json"
echo '{{}}' >"${SETTINGS_VAR}"
eval "$HARMONIUM_PARENT_SETUP"
"#
    )
}

/// The presets, with whether the sandbox wrapper is installed passed in,
/// so the sandboxed ones can be tested on a machine without it.
///
/// The sandboxed presets mount the git root (see [`MOUNT_GIT_ROOT`]) and end
/// in `--`: what harmonium appends (the task, `--continue`, the planner's
/// flags) is for claude, not for claude-isol, which rejects options it does
/// not know.
fn seeded_presets(isolation_available: bool, environments: &[&'static str]) -> Vec<PresetRecord> {
    let named = named(environments);
    // Ids of their own, the names: they only tell these apart until
    // `state::default_presets` gives them ids nothing else has.
    let preset = |name: &str, command: String| PresetRecord {
        id: name.into(),
        name: name.into(),
        command,
        resume_command: None,
        env: Env::default(),
        parent: None,
        template: false,
        never_default: false,
        env_presets: environments.iter().map(|name| (*name).into()).collect(),
        cli: AgentCli::default(),
        setup: named.setup.clone(),
    };
    let mut presets = vec![preset(PLAIN_PRESET, words(COMMAND, &named.flags))];
    if isolation_available {
        // The wrapper, the mounts, the environments and the setup, which
        // both sandboxes share. It stops before the `--`, so each child can
        // add its own flags for claude-isol: a template, not to be spawned.
        presets.push(PresetRecord {
            template: true,
            ..preset(
                ISOLATION_BASE_PRESET,
                words(&isolation_base_command(), &named.sandbox_flags),
            )
        });
        // Each sandbox: its flag, the separator and claude's flags. An empty
        // setup is the base's.
        for (name, flag) in SEEDED_SANDBOXES {
            presets.push(PresetRecord {
                parent: Some(ISOLATION_BASE_PRESET.into()),
                env_presets: Vec::new(),
                setup: String::new(),
                ..preset(name, words(&sandbox_child_command(flag), &named.flags))
            });
        }
    }
    presets
}

/// The base sandbox's command without the arrays.
fn isolation_base_command() -> String {
    format!("{ISOLATION_WRAPPER} {MOUNT_GIT_ROOT}")
}

/// A sandbox's command without the arrays: the base's, `flag` and the
/// separator.
fn sandbox_child_command(flag: &str) -> String {
    words(&format!("${PARENT_COMMAND_VAR}"), flag) + " --"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{default_agent, Runs};

    const ENVIRONMENTS: &[&str] = &["harmonium", "agent state"];

    /// What the commands name.
    const FLAGS: &str = r#""${HARMONIUM_MCP_CLAUDE_FLAGS[@]}" ${HARMONIUM_CLAUDE_SETTINGS:+--settings="$HARMONIUM_CLAUDE_SETTINGS"}"#;
    const SANDBOX_FLAGS: &str = r#""${HARMONIUM_MCP_CLAUDE_ISOL_FLAGS[@]}" "${HARMONIUM_AGENT_STATE_CLAUDE_ISOL_FLAGS[@]}""#;

    fn resume_flag() -> &'static str {
        default_agent().resume_flag
    }

    fn agent_running(name: &str) -> crate::state::AgentRecord {
        let mut agent: crate::state::AgentRecord = serde_json::from_value(serde_json::json!({
            "id": "a", "name": "a", "description": "", "workdir": "/work",
        }))
        .unwrap();
        agent.set_runs(Runs::Preset(name.into()));
        agent
    }

    /// A base preset is a fragment: `claude-isol` and a mount, with no `--`,
    /// so spawning it would hand the task text to the wrapper instead of to
    /// claude. It is marked a template for exactly that reason, while the
    /// presets built on it are not.
    #[test]
    fn the_shipped_isolation_base_is_a_template_and_its_children_are_not() {
        let presets = seeded_presets(true, ENVIRONMENTS);
        let base = presets
            .iter()
            .find(|p| p.name == ISOLATION_BASE_PRESET)
            .expect("the base is seeded when the wrapper is installed");
        assert!(base.template, "the base is only there to be extended");
        assert!(
            !base.command.contains(" --"),
            "a template holding the separator would not need to be one"
        );
        for child in presets.iter().filter(|p| {
            p.parent
                .as_ref()
                .is_some_and(|parent| *parent == ISOLATION_BASE_PRESET)
        }) {
            assert!(!child.template, "`{}` is meant to be spawned", child.name);
        }
        assert!(!presets[0].template, "the plain preset is always spawnable");
    }

    #[test]
    fn isolated_presets_only_created_when_installed() {
        // Counted on the *resolved* commands: only the base still spells the
        // wrapper out, and the two built on it reach it through their parent.
        let running_the_wrapper = |presets: &[PresetRecord]| {
            presets
                .iter()
                .filter(|preset| {
                    preset
                        .resolved(presets)
                        .command
                        .starts_with(ISOLATION_WRAPPER)
                })
                .count()
        };
        assert_eq!(running_the_wrapper(&seeded_presets(true, ENVIRONMENTS)), 3);
        assert_eq!(running_the_wrapper(&seeded_presets(false, ENVIRONMENTS)), 0);
        // The plain preset is there either way.
        for presets in [
            seeded_presets(true, ENVIRONMENTS),
            seeded_presets(false, ENVIRONMENTS),
        ] {
            assert!(
                presets
                    .iter()
                    .any(|preset| preset.name == PLAIN_PRESET
                        && preset.command.starts_with("claude "))
            );
        }
        // And the real list is one of the two, whichever this machine is.
        let shipped = seeded(&[]).len();
        let counts: Vec<usize> = [true, false]
            .iter()
            .map(|isolation| seeded_presets(*isolation, &[]).len())
            .collect();
        assert!(counts.contains(&shipped), "{shipped} not in {counts:?}");
    }

    /// The seeded presets name what the environments provide, each where
    /// its program reads it: claude's flags among claude's arguments,
    /// claude-isol's in front of its `--` and claude's behind it.
    #[test]
    fn seeded_presets_name_the_environments_they_extend() {
        let presets = seeded_presets(true, ENVIRONMENTS);
        for preset in presets.iter().filter(|preset| !preset.template) {
            let resolved = preset.resolved(&presets);
            assert_eq!(
                resolved.env_presets,
                ["harmonium", "agent state"],
                "{}",
                preset.name
            );
            let command = &resolved.command;
            let claude = match command.split_once(" -- ") {
                Some((wrapper, claude)) => {
                    assert!(wrapper.starts_with(ISOLATION_WRAPPER), "{command}");
                    assert!(wrapper.contains(SANDBOX_FLAGS), "{command}");
                    assert!(!wrapper.contains(FLAGS), "{command}");
                    claude
                }
                None => command.strip_prefix("claude ").expect(command),
            };
            assert_eq!(claude, FLAGS, "{command}");
        }
        assert_eq!(presets.iter().filter(|preset| !preset.template).count(), 3);
    }

    /// Built without the environments, the presets name nothing.
    #[test]
    fn seeded_presets_without_environments_name_none() {
        let presets = seeded_presets(true, &[]);
        let commands: Vec<String> = presets
            .iter()
            .map(|preset| preset.resolved(&presets).command)
            .collect();
        assert_eq!(
            commands,
            [
                "claude".to_string(),
                format!("claude-isol {MOUNT_GIT_ROOT}"),
                format!("claude-isol {MOUNT_GIT_ROOT} --local --"),
                format!("claude-isol {MOUNT_GIT_ROOT} --"),
            ]
        );
        assert!(presets.iter().all(|preset| preset.env_presets.is_empty()));
    }

    /// Restarting resumes with the very command the agent started with, so
    /// `--continue` lands after the flags rather than in place of them.
    #[test]
    fn resuming_a_seeded_preset_keeps_its_flags() {
        let presets = seeded_presets(true, ENVIRONMENTS);
        for preset in presets.iter().filter(|preset| !preset.template) {
            let launch = agent_running(&preset.name).launch(&presets).unwrap();
            assert_eq!(launch.resume, format!("{} {}", launch.start, resume_flag()));
            assert!(launch.resume.contains(FLAGS), "{}", launch.resume);
        }
    }

    /// With the environments unticked — or for the planner, which gets none
    /// of harmonium's — the arrays are not set at all. Commands run under
    /// `bash -u`, and an unset array named as `"${NAME[@]}"` must still be
    /// no arguments rather than an error.
    #[test]
    fn seeded_commands_run_with_the_environments_unticked() {
        let presets = seeded_presets(true, ENVIRONMENTS);
        let resume = resume_flag();
        for preset in presets.iter().filter(|preset| !preset.template) {
            let command = preset.resolved(&presets).command;
            // The program prints what it is given in its place.
            let (_, args) = command.split_once(' ').unwrap();
            let argv = crate::shell::bash_command("", &format!("printf '%s\\n' {args}"));
            let output = std::process::Command::new(&argv[0])
                .args(&argv[1..])
                .arg(resume)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HARMONIUM_TASK_GIT_ROOT", "/repo")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "`{command}`: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let printed = String::from_utf8(output.stdout).unwrap();
            let printed: Vec<&str> = printed.lines().collect();
            let expected: &[&str] = match preset.name.as_str() {
                PLAIN_PRESET => &[resume],
                "claude-code isolated bubblewrap" => {
                    &["-v", "/repo:/repo", "--local", "--", resume]
                }
                _ => &["-v", "/repo:/repo", "--", resume],
            };
            assert_eq!(printed, expected, "`{command}`");
        }
    }

    /// A start as harmonium runs it: the preset's setup makes the settings
    /// file and runs the environments' setups, which fill it, and the
    /// command hands it to claude.
    #[test]
    fn a_start_hands_claude_the_hooks_its_setup_made() {
        let presets = seeded_presets(false, ENVIRONMENTS);
        let resolved = presets[0].resolved(&presets);
        let setup = crate::state::PresetSetup::new("preset".into(), &resolved.setup).unwrap();
        let environments: Vec<crate::state::Setup> = ENVIRONMENTS
            .iter()
            .map(|environment| crate::state::Setup {
                environment: environment.to_string(),
                script: super::super::contribute(environment).setup,
            })
            .filter(|setup| !setup.script.is_empty())
            .collect();
        let vars = vec![(
            "HARMONIUM_AGENT_STATE_FILE".to_string(),
            "/state/a1/state".to_string(),
        )];
        let dir = std::env::temp_dir();
        let exports =
            crate::launch::run_setup(&setup.from, &setup.script(&environments), &vars, &dir)
                .unwrap();
        let (_, settings) = exports
            .iter()
            .find(|(name, _)| name == SETTINGS_VAR)
            .expect("the setup names the file");
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(settings).unwrap()).unwrap();
        assert_eq!(
            written["hooks"]["Stop"][0]["hooks"][0]["command"],
            "printf done > '/state/a1/state'"
        );
        let words = crate::launch::command_words("", &resolved.command, &exports, &dir).unwrap();
        assert_eq!(
            words,
            ["claude".to_string(), format!("--settings={settings}")]
        );
        let _ = std::fs::remove_dir_all(std::path::Path::new(settings).parent().unwrap());
    }
}
