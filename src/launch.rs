//! How an agent's configuration becomes a process: the variables
//! harmonium provides, the environment chain resolved by bash, the setup
//! scripts, and the argv a terminal is spawned with.
//!
//! Nothing here holds state. `Workspace` decides *which* agent starts and
//! with what chain; this module decides what that means as a process, so
//! the launch, the planner and the "Show resolved" panel cannot drift apart.

use std::path::{Path, PathBuf};

use crate::log;
use crate::shell::{self, STRICT};
use crate::state;

/// A resolved command line for a terminal: the program to exec, its
/// arguments, and the variables added to its environment.
pub struct Spawn {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl Spawn {
    /// `argv` as a spawn, or `None` for an empty one.
    pub fn new(mut argv: Vec<String>, env: Vec<(String, String)>) -> Option<Self> {
        if argv.is_empty() {
            return None;
        }
        let program = argv.remove(0);
        Some(Self {
            program,
            args: argv,
            env,
        })
    }

    fn argv(&self) -> Vec<String> {
        std::iter::once(self.program.clone())
            .chain(self.args.iter().cloned())
            .collect()
    }
}

/// What one start of an agent needs from harmonium's state: read on the UI
/// thread, so that resolving it — which runs bash, and whatever `$(…)` the
/// values hold — and running the setup scripts can happen off it.
#[derive(Clone, Debug)]
pub struct LaunchPlan {
    /// The `HARMONIUM_TASK_*` variables, given rather than resolved.
    pub task: Vec<(String, String)>,
    /// The environments the agent is given, in the order they apply.
    pub chain: state::EnvChain,
    pub setups: Vec<state::Setup>,
    /// The preset's setup, which runs in place of `setups` and is handed
    /// them; `None` runs them one by one.
    pub preset_setup: Option<state::PresetSetup>,
    pub workdir: PathBuf,
    /// The command line to run, after the test/debug override; `None` to
    /// resolve the environment alone, as a shell tab wants it.
    pub command: Option<String>,
    /// Appended after the command, as `"$@"`: the task on a first start.
    pub extra_args: Vec<String>,
}

/// A [`LaunchPlan`] resolved.
#[derive(Clone, Debug)]
pub struct Prepared {
    pub resolved: ResolvedEnv,
    /// What a process is given: the task variables, then the text values.
    pub env: Vec<(String, String)>,
    /// What the agent is spawned with; empty when there is no command.
    pub argv: Vec<String>,
}

impl LaunchPlan {
    /// Resolve the chain and build the argv. Runs every `$(…)` in the
    /// values; see [`ResolvedLaunch`] for what that means for the result.
    pub fn resolve(&self) -> Prepared {
        let resolved = resolve_env(&self.chain, &self.task);
        let mut env = self.task.clone();
        env.extend(resolved.env());
        let argv = match self
            .command
            .as_deref()
            .filter(|command| !command.trim().is_empty())
        {
            Some(command) => {
                let mut argv = shell::bash_command(&resolved.prelude(), command);
                argv.extend(self.extra_args.iter().cloned());
                argv
            }
            None => Vec::new(),
        };
        Prepared {
            resolved,
            env,
            argv,
        }
    }

    /// Run the setup scripts with `env`, and add what they export to it:
    /// the preset's, handed the environments', or else the environments'
    /// one by one, each seeing what those before it exported. The first that
    /// fails stops the rest, and says why: the scripts exist to make what
    /// the variables point at real, so launching into a half-made setup only
    /// moves the error somewhere less obvious.
    pub fn run_setups(&self, env: &mut Vec<(String, String)>) -> Result<(), String> {
        let run = |from: &str, script: &str, env: &mut Vec<(String, String)>| {
            for (name, value) in run_setup(from, script, env, &self.workdir)? {
                env.retain(|(other, _)| *other != name);
                env.push((name, value));
            }
            Ok::<(), String>(())
        };
        if let Some(preset) = &self.preset_setup {
            return run(&preset.from, &preset.script(&self.setups), env);
        }
        for setup in &self.setups {
            run(
                &format!("environment `{}`", setup.environment),
                &setup.script,
                env,
            )?;
        }
        Ok(())
    }

    /// Everything a start would do, without starting: for the resolved
    /// panel. The setup scripts are listed, never run; `problem` is why
    /// there is no command, when there is not.
    pub fn describe(self, problem: Option<String>) -> ResolvedLaunch {
        let prepared = self.resolve();
        let words = self
            .command
            .as_deref()
            .filter(|_| !prepared.argv.is_empty())
            .map(|command| {
                command_words(
                    &prepared.resolved.prelude(),
                    command,
                    &prepared.env,
                    &self.workdir,
                )
            });
        ResolvedLaunch {
            argv: prepared.argv,
            words,
            task: self.task,
            vars: prepared.resolved.vars,
            setups: self.setups,
            preset_setup: self.preset_setup,
            problem,
        }
    }
}

/// What an agent would actually start, shown read-only.
///
/// # This holds resolved secrets
///
/// `env` is the environment as the process gets it, which means every
/// `$(…)` has already been **run** to build it: a value defined as
/// `$(secret-tool lookup …)` is a password in this struct, in plain text,
/// and the panel puts it on screen. That is the point — an environment you
/// cannot inspect is one you debug by guessing — but it makes this type
/// different from everything around it, which deals in the unexpanded text
/// precisely so secrets stay out of `state.json`.
///
/// So: never log it, never write it to disk, never put it in a status line
/// or an error, and do not hand it to an extension. It is built when the
/// panel opens and dropped when it closes.
///
/// The dialogs show what was typed: a command full of `$VARIABLE`s and an
/// environment whose values are themselves written in terms of others. This
/// shows the other end — the argv as it will be handed to bash, the words
/// the command expands to, every variable with what it resolved to or the
/// error it failed with, and the setup scripts that run first. Built by
/// [`LaunchPlan::describe`], from the plan the workspace reads off its
/// state.
pub struct ResolvedLaunch {
    /// The program and its arguments, exactly as they will be spawned.
    pub argv: Vec<String>,
    /// The words the command expands to, or why it could not be expanded;
    /// `None` when there is no command.
    pub words: Option<Result<Vec<String>, String>>,
    /// The task variables, which are given rather than resolved.
    pub task: Vec<(String, String)>,
    /// Every variable of the environment in the order it is resolved, so a
    /// later override of an earlier value is visible as both.
    pub vars: Vec<ResolvedVar>,
    /// The setup scripts that run before it, by environment, in order.
    pub setups: Vec<state::Setup>,
    /// What runs in their place, handed them; see [`LaunchPlan::preset_setup`].
    pub preset_setup: Option<state::PresetSetup>,
    /// Why there is nothing to show, when there is not.
    pub problem: Option<String>,
}

/// The chain resolved: environment by environment, variable by variable,
/// each evaluated value run by bash as the assignment `NAME=<value>` with
/// everything resolved before it in scope, each literal one taken exactly as
/// written (see [`state::EnvVar::expand`]).
///
/// One rule for every evaluated value: it is the right-hand side of a bash
/// assignment. Quoting, `$NAME`, `${NAME:-default}`, `$(command)` and
/// arrays — `(-v "/a b:/w")` — are bash's own, which is why none of them are
/// implemented here, and why a value may extend what it overrides by naming
/// it. This is the only place values are resolved and the only place
/// environments are joined; nothing anywhere substitutes a value into a
/// reference by hand.
///
/// A value that cannot be evaluated is logged, kept with its error so the
/// resolved panel can show it, and otherwise left out rather than guessed
/// at.
pub fn resolve_env(chain: &[state::Env], base: &[(String, String)]) -> ResolvedEnv {
    let mut resolved = ResolvedEnv::default();
    for env in chain {
        for var in env.vars() {
            if var.literal_array() {
                log::error(format!(
                    "environment: `{}` is literal but written as an array; it is one \
                     argument of text until Expand is ticked",
                    var.name
                ));
            }
            let result = if var.expand {
                resolve_value(&var.name, &var.value, base, &resolved)
            } else {
                Ok(Resolution::Text(var.value.clone()))
            };
            if let Err(error) = &result {
                log::error(format!(
                    "environment: `{}` could not be resolved: {error}",
                    var.name
                ));
            }
            resolved.vars.push(ResolvedVar {
                var: var.clone(),
                result,
            });
        }
    }
    resolved
}

/// The words `command` expands to, as bash would hand them to the program:
/// the arrays and the environment in place, each word expanded, nothing run.
///
/// Bash reads the command as the inside of an array assignment, which
/// allows words and nothing else — a `|`, `;`, `&&` or redirection there is
/// a syntax error rather than a second command started. So the only thing
/// this runs is a `$(…)` the command itself contains, as the panel warns.
/// A command that is more than one simple command is reported as such.
pub fn command_words(
    prelude: &str,
    command: &str,
    env: &[(String, String)],
    workdir: &Path,
) -> Result<Vec<String>, String> {
    let script = format!(
        "{prelude}harmonium_words=(\n{command}\n)\n\
         for word in \"${{harmonium_words[@]}}\"; do printf '%s\\0' \"$word\"; done"
    );
    let out = shell::run_bash(STRICT, &script, env, Some(workdir))?;
    Ok(nul_separated(&out))
}

/// `text` split at its NULs, without the empty piece after the last one.
fn nul_separated(text: &str) -> Vec<String> {
    let mut words: Vec<String> = text.split('\0').map(str::to_string).collect();
    if text.is_empty() || text.ends_with('\0') {
        words.pop();
    }
    words
}
/// What an evaluated value became.
#[derive(Clone, Debug, PartialEq)]
pub enum Resolution {
    Text(String),
    /// Its elements, and bash's own `declare -p` of it, which is how it is
    /// written ahead of whatever comes later — bash quoted it, so nothing
    /// here has to.
    Array {
        elements: Vec<String>,
        declaration: String,
    },
}

/// One variable of a chain, as written and as resolved.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedVar {
    pub var: state::EnvVar,
    /// Bash's error message when it could not be evaluated.
    pub result: Result<Resolution, String>,
}

/// A chain resolved, every variable in the order it was evaluated — an
/// overridden value and its error included, for the resolved panel.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedEnv {
    pub vars: Vec<ResolvedVar>,
}

impl ResolvedEnv {
    /// What each name holds once everything before `upto` is evaluated:
    /// the last value that resolved under it.
    fn bindings(&self, upto: usize) -> Vec<(&str, &Resolution)> {
        let mut bindings: Vec<(&str, &Resolution)> = Vec::new();
        for resolved in &self.vars[..upto] {
            let Ok(result) = &resolved.result else {
                continue;
            };
            bindings.retain(|(name, _)| *name != resolved.var.name);
            bindings.push((&resolved.var.name, result));
        }
        bindings
    }

    /// The text values for a process environment, in order: a name ends up
    /// with its last. A name whose last value is an array is left out — a
    /// process environment holds strings, and bash does not export arrays
    /// either.
    pub fn env(&self) -> Vec<(String, String)> {
        Self::text_env(&self.bindings(self.vars.len()))
    }

    fn text_env(bindings: &[(&str, &Resolution)]) -> Vec<(String, String)> {
        bindings
            .iter()
            .filter_map(|(name, result)| match result {
                Resolution::Text(value) => Some((name.to_string(), value.clone())),
                Resolution::Array { .. } => None,
            })
            .collect()
    }

    /// The arrays, as bash script to put ahead of a command: one `declare`
    /// per name whose last value is an array, each a line bash wrote.
    pub fn prelude(&self) -> String {
        Self::declarations(&self.bindings(self.vars.len()))
    }

    fn declarations(bindings: &[(&str, &Resolution)]) -> String {
        bindings
            .iter()
            .filter_map(|(_, result)| match result {
                Resolution::Array { declaration, .. } => Some(format!("{declaration}\n")),
                Resolution::Text(_) => None,
            })
            .collect()
    }
}

/// Evaluate `value` as the assignment `name=<value>`, with `base` and what
/// `before` resolved in scope: text values in the environment, arrays
/// declared ahead of it.
///
/// The value goes in as written — it is bash source, so there is nothing
/// to escape — on a line of its own, so a `#` comment ends with the line.
/// What the assignment itself prints goes to stderr, out of the way of the
/// answer, and is the error message if it fails. The answer is bash's own
/// account of the variable, NUL-separated: `text` and the value, or
/// `array`, its `declare -p`, and each element.
fn resolve_value(
    name: &str,
    value: &str,
    base: &[(String, String)],
    before: &ResolvedEnv,
) -> Result<Resolution, String> {
    let is_name = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !is_name {
        return Err(format!("`{name}` is not a name bash can assign"));
    }
    if let Some(c) = crate::shell_syntax::assignment_break(value) {
        let what = match c {
            '\n' => "line break".to_string(),
            c if c.is_whitespace() => "space".to_string(),
            c => format!("`{c}`"),
        };
        return Err(format!(
            "the value has an unquoted {what}, after which bash would run the rest as a \
             command — quote it (\"…\"), or write an array as (…)"
        ));
    }
    let bindings = before.bindings(before.vars.len());
    let mut scope = base.to_vec();
    scope.extend(ResolvedEnv::text_env(&bindings));
    // `declare -p` rather than `${NAME@a}`, which `-u` calls unbound for
    // an empty array; and the elements one `printf` each, since a single
    // `printf` with none still prints its format once.
    let script = format!(
        "{prelude}{{\n{name}={value}\n}} >&2\n\
         declaration=$(declare -p {name})\n\
         if [[ $declaration == 'declare -'[aA]* ]]; then\n\
           printf 'array\\0%s\\0' \"$declaration\"\n\
           for element in \"${{{name}[@]}}\"; do printf '%s\\0' \"$element\"; done\n\
         else\n\
           printf 'text\\0%s' \"${name}\"\n\
         fi",
        prelude = ResolvedEnv::declarations(&bindings),
    );
    let out = shell::run_bash(STRICT, &script, &scope, None)?;
    match out.split_once('\0') {
        Some(("text", value)) => Ok(Resolution::Text(value.to_string())),
        Some(("array", rest)) => {
            let (declaration, elements) = rest.split_once('\0').unwrap_or((rest, ""));
            Ok(Resolution::Array {
                elements: nul_separated(elements),
                declaration: declaration.to_string(),
            })
        }
        _ => Err("the value ended the shell before it was assigned".to_string()),
    }
}
/// Whether a saved scrollback file is worth replaying into a new shell.
///
/// The file is written whole or not at all, but that only binds the writer:
/// a power cut can still hand back a file the filesystem never finished
/// storing, which on ext4 and friends means a run of NUL bytes. Replaying
/// that dumps binary at the shell, and its half-finished escape sequences
/// swallow the first thing the prompt prints. A NUL is a reliable tell,
/// because a capture never contains one — `capture_history` writes the empty
/// cell out as a space. Rubble is deleted rather than kept: the tab comes
/// back empty, which beats coming back broken every start from now on.
fn replayable_history(path: &Path) -> bool {
    let Ok(contents) = std::fs::read(path) else {
        return false;
    };
    if contents.is_empty() {
        return false;
    }
    if contents.contains(&0) {
        log::error(format!(
            "discarded unreadable scrollback {} — the tab starts empty",
            path.display()
        ));
        let _ = std::fs::remove_file(path);
        return false;
    }
    true
}

/// A rule across the terminal marking where one session ended and the one
/// replacing it begins, written into the hand-off after the scrollback.
/// Without it the replayed output runs straight into the new session's and
/// reads as one continuous run — which is exactly what it is not.
///
/// Drawn at the width of the terminal being replaced. The new one inherits
/// that width, being the same tab in the same window, and a rule is the one
/// thing that looks wrong at any other.
///
/// UTC, like the log panel and for the same reason: local time needs a
/// timezone database. It says so, rather than leaving the reader to guess
/// which clock a bare `14:03:22` is on.
pub fn restart_rule(columns: usize) -> String {
    let label = format!(" restarted {} UTC ", log::timestamp());
    let width = columns.max(1);
    let labelled = label.chars().count() + 4 <= width;
    let rule = if labelled {
        let fill = width - label.chars().count();
        // Split left and right rather than centred by padding: a rule with
        // its label pushed off-centre by a rounding is a rule that looks
        // like a mistake.
        format!(
            "{}{label}{}",
            "─".repeat(fill / 2),
            "─".repeat(fill - fill / 2)
        )
    } else {
        // Too narrow to say anything. The break is still worth drawing.
        "─".repeat(width)
    };
    // Dim, and a blank line above: it is a seam in the output, not a heading.
    format!("\n\x1b[2m{rule}\x1b[0m\n")
}

/// Print the scrollback saved for `id` into the new PTY before `spawn`'s
/// program takes it over, so a restarted agent comes back with what was on
/// its screen rather than an empty one. Left alone when there is nothing
/// saved, which is every start but a restart.
///
/// What survives on screen is mostly whatever ran *around* the agent — a
/// wrapper's setup output, a mount that failed, the command line itself.
/// The agent may well clear the screen or take the alternate one the moment
/// it starts, and then the replay is only visible until it does. That is
/// not a reason to skip it: the wrapper's output is the part that is gone
/// for good otherwise, since the session itself comes back with
/// `--continue`.
///
/// The file is a hand-off between one session and the next, not a record
/// kept on disk, so it is removed as it is read — unlike a shell tab's,
/// which is its scrollback across app restarts too.
///
/// `exec`, so the agent is still the PTY's own child rather than something
/// under a shell: its pid is what the tab's working directory is read from,
/// and a `sh` left in the middle would report its own.
pub fn replaying_scrollback(id: &str, spawn: Spawn) -> Spawn {
    let path = state::terminal_history_path(id);
    if !replayable_history(&path) {
        return spawn;
    }
    let env = spawn.env.clone();
    let argv = shell::replay_then(&path, &spawn.argv(), true);
    Spawn::new(argv, env).expect("a replay is never empty")
}

/// A shell tab's process: `$SHELL`, or `/bin/sh` without one, with the
/// tab's saved scrollback printed ahead of it when there is any. The shell
/// is a path, not a command line, so it is never word-split.
pub fn shell_tab(id: &str, env: Vec<(String, String)>) -> Spawn {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
    let history = state::terminal_history_path(id);
    let argv = if replayable_history(&history) {
        // Kept: a shell tab's file is its scrollback across restarts too.
        shell::replay_then(&history, &[shell], false)
    } else {
        vec![shell]
    };
    Spawn::new(argv, env).expect("a shell is never empty")
}

/// Environment harmonium provides for one agent's processes: the agent
/// session, its resumes, and its shell tabs. Preset commands can reference
/// these with `$VAR` (see [`shell::bash_command`]), which is how an isolation preset
/// learns what to mount: a worktree's `.git` is a *file* pointing into the
/// main repository's `.git/worktrees/`, so a container that sees only the
/// workdir has no working git.
pub fn task_env(
    agent: Option<&str>,
    project_name: &str,
    project_path: &Path,
    workdir: &Path,
    branch: Option<&str>,
) -> Vec<(String, String)> {
    let mut env = vec![
        // Not `HARMONIUM_TASK_`, unlike everything under it: the project is
        // what the tasks belong to, and outlives any of them.
        (
            "HARMONIUM_PROJECT_NAME".to_string(),
            project_name.to_string(),
        ),
        (
            "HARMONIUM_TASK_GIT_ROOT".to_string(),
            project_path.to_string_lossy().into_owned(),
        ),
        (
            "HARMONIUM_TASK_WORKDIR".to_string(),
            workdir.to_string_lossy().into_owned(),
        ),
    ];
    // Absent while planning, for the same reason the branch is: there is no
    // agent yet, and an empty value would read as one with a blank id.
    // Stable for the life of the agent — it is what the session is saved
    // under — so it is the thing to name a per-agent resource after.
    if let Some(agent) = agent {
        env.push(("HARMONIUM_TASK_AGENT_ID".to_string(), agent.to_string()));
    }
    // Deliberately absent rather than empty when the agent works on whatever
    // the base checkout has out: `${HARMONIUM_TASK_BRANCH}` then stays
    // literal, which is visible, instead of silently vanishing.
    if let Some(branch) = branch {
        env.push(("HARMONIUM_TASK_BRANCH".to_string(), branch.to_string()));
    }
    env
}
/// The task variables that exist before there is a task: the project is
/// known, a worktree is not. `WORKDIR` is the repository itself, which is
/// where the planner runs, so a preset that mounts either still resolves.
pub fn planner_task_env(project_name: &str, repo: &Path) -> Vec<(String, String)> {
    task_env(None, project_name, repo, repo, None)
}

/// A planner preset's command, run the way an agent's is: see
/// [`shell::bash_command`]. The prompt goes after it.
pub fn planner_argv(prelude: &str, preset: &state::Resolved, model: &str) -> Vec<String> {
    shell::bash_command(prelude, &preset.planner_command(model))
}

/// Run the setup script of `from` (``environment `x` ``, ``preset `y` ``)
/// with bash, in `workdir`, with the agent's resolved environment, and
/// return what it exported: each variable it set or changed, with `export`,
/// as the agent is to be given it. One it unset is not taken away; bash's
/// own bookkeeping (`PWD`, `SHLVL`, …) and exported functions are left out.
/// `Err` carries what to put in the status
/// line; the script's own stderr is in it, since that is what says why.
///
/// `-e` and nothing stricter: a setup is a script someone wrote, so it
/// stops at its first failing command — a later success must not hide an
/// earlier `mkdir` that failed — but it may name variables that are unset
/// and glob as any script does.
///
/// The exports are read on bash's way out, so a script that `exit`s early
/// still has them taken — unless it sets an `EXIT` trap of its own, which
/// replaces the one reading them.
pub fn run_setup(
    from: &str,
    script: &str,
    vars: &[(String, String)],
    workdir: &Path,
) -> Result<Vec<(String, String)>, String> {
    log::info(format!("{from}: running its setup"));
    let script = format!("trap 'printf \"\\0%s\\0\" {EXPORTS_MARKER}; env -0' EXIT\n{script}");
    let out = shell::run_bash("-e", &script, vars, Some(workdir))
        .map_err(|error| format!("{from}: its setup {error}"))?;
    let marker = format!("\0{EXPORTS_MARKER}\0");
    let Some((_, after)) = out.rsplit_once(&marker) else {
        return Ok(Vec::new());
    };
    // What bash started with: harmonium's own environment, then `vars`.
    let inherited = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)));
    let before: std::collections::HashMap<String, String> =
        inherited.chain(vars.iter().cloned()).collect();
    Ok(nul_separated(after)
        .into_iter()
        .filter_map(|line| {
            let (name, value) = line.split_once('=')?;
            let ours = BASH_OWN.contains(&name) || name.contains('%');
            let changed = before.get(name).map(String::as_str) != Some(value);
            (!ours && changed).then(|| (name.to_string(), value.to_string()))
        })
        .collect())
}

/// What separates a setup's own output from the environment it leaves.
const EXPORTS_MARKER: &str = "harmonium-setup-exports";

/// Variables bash keeps up to date itself, which a setup changes without
/// meaning to export anything.
const BASH_OWN: &[&str] = &["_", "PWD", "OLDPWD", "SHLVL"];

#[cfg(test)]
mod tests {
    use super::*;

    /// What setups `export` reaches the agent: each new or changed variable,
    /// the next script seeing the last one's, whatever the value holds and
    /// however the script ends — but nothing it merely set, nothing bash
    /// changes on its own, and nothing from a script that failed.
    #[test]
    fn what_setups_export_reaches_the_agent() {
        let setup = |environment: &str, script: &str| state::Setup {
            environment: environment.into(),
            script: script.into(),
        };
        let plan = |setups| LaunchPlan {
            task: Vec::new(),
            chain: Vec::new(),
            setups,
            preset_setup: None,
            workdir: std::env::temp_dir(),
            command: None,
            extra_args: Vec::new(),
        };
        let mut env = vec![
            ("KEPT".to_string(), "same".to_string()),
            ("CHANGED".to_string(), "before".to_string()),
        ];
        plan(vec![
            setup(
                "first",
                "echo output is not an export\n\
                 export KEPT=same CHANGED=after\n\
                 export LINES_=$'one\\ntwo' \"SPACED=a b\"\n\
                 LOCAL=not-exported\n\
                 cd /",
            ),
            setup(
                "second",
                "export SEEN=\"$CHANGED\"; exit 0; export LATE=never",
            ),
        ])
        .run_setups(&mut env)
        .unwrap();
        let mut got: Vec<(&str, &str)> = env
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        got.sort();
        assert_eq!(
            got,
            [
                ("CHANGED", "after"),
                ("KEPT", "same"),
                ("LINES_", "one\ntwo"),
                ("SEEN", "after"),
                ("SPACED", "a b"),
            ]
        );

        let mut env = Vec::new();
        let error = plan(vec![setup("broken", "export NEVER=1; false")])
            .run_setups(&mut env)
            .unwrap_err();
        assert!(error.contains("broken"), "{error}");
        assert!(env.is_empty(), "a failed setup exports nothing");

        // A preset's setup, run in place of the environments', exports what
        // it and the environments' setups it runs export.
        let mut env = Vec::new();
        let mut preset = plan(vec![setup("first", "export FROM_ENV=1")]);
        let script = format!(
            "{}\nexport FROM_PRESET=\"$FROM_ENV$FROM_ENV\"",
            state::DEFAULT_PRESET_SETUP
        );
        preset.preset_setup = state::PresetSetup::new("preset `p`".into(), &script);
        preset.run_setups(&mut env).unwrap();
        env.sort();
        assert_eq!(
            env,
            [
                ("FROM_ENV".to_string(), "1".to_string()),
                ("FROM_PRESET".to_string(), "11".to_string()),
            ]
        );
    }

    /// `foo touch x` would set FOO for a `touch` it runs: refused, and
    /// nothing is run. Quoted, it is the value it reads as.
    #[test]
    fn a_value_that_would_run_a_command_is_refused() {
        let dir = std::env::temp_dir().join(format!("harmonium-break-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("ran");
        let value = format!("foo touch {}", marker.display());
        let resolved = resolve_env(
            &[state::Env::from_vars([
                state::EnvVar::expanded("FOO", value),
                state::EnvVar::expanded("QUOTED", "\"foo bar\""),
            ])],
            &[],
        );
        let error = resolved.vars[0].result.clone().unwrap_err();
        assert!(error.contains("unquoted space"), "{error}");
        assert!(!marker.exists(), "the rest of the value was run");
        assert_eq!(
            resolved.env(),
            [("QUOTED".to_string(), "foo bar".to_string())]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A scrollback file the filesystem never finished storing must not be
    /// replayed: it goes to the shell verbatim, so a NUL-padded tail would
    /// dump binary into every future session of that tab. Losing the
    /// scrollback once beats a tab that opens broken from now on.
    #[test]
    fn a_scrollback_file_lost_to_a_power_cut_is_discarded() {
        let dir = std::env::temp_dir().join(format!("harmonium-scrollback-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let missing = dir.join("never-written.txt");
        assert!(!replayable_history(&missing));

        let empty = dir.join("empty.txt");
        std::fs::write(&empty, "").unwrap();
        assert!(!replayable_history(&empty));

        // What a clean save leaves: styled text, no NUL anywhere, because
        // `capture_history` writes the empty cell out as a space.
        let good = dir.join("good.txt");
        std::fs::write(&good, "\x1b[1mcargo build\x1b[0m\nFinished\n").unwrap();
        assert!(replayable_history(&good));
        assert!(good.exists(), "a good file is left alone");

        // What the power cut leaves: the tail the disk never got, as zeroes.
        let torn = dir.join("torn.txt");
        std::fs::write(&torn, b"cargo build\n\0\0\0\0").unwrap();
        assert!(!replayable_history(&torn));
        assert!(
            !torn.exists(),
            "rubble is cleared, not replayed next time too"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
