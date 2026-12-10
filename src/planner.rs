//! Turns a free-form task description into a concrete workspace for an agent:
//! which branch to check out in a worktree, whether to create a new branch
//! (and from which base), or whether to work directly on the project's base
//! checkout. The decision is delegated to an LLM (an agent CLI run one-shot,
//! the default agent's unless a preset or command says otherwise); if that
//! fails we fall back to a new branch derived from the task.

use anyhow::{anyhow, bail, Context as _, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::git::{
    base_start_point, branch_exists_locally, commits_behind_remote, default_branch,
    existing_worktree_for_branch, fast_forward_branch, git, local_branches, lock_reason,
    lock_worktree, remote_branches, remote_ref_for_branch, sanitize_for_path, worktrees_dir,
};
use crate::shell;
use crate::state::WorkspaceMode;

/// Where a plan puts the agent.
#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlanMode {
    /// A worktree on a branch that exists, locally or on a remote.
    ExistingBranch,
    /// A worktree on a branch made for the task.
    NewBranch,
    /// The repository's own checkout.
    Base,
}

/// A plan's mode as the planner wrote it: missing and empty alike are
/// `None`, an unknown one is an error.
fn plan_mode<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<PlanMode>, D::Error> {
    use serde::de::IntoDeserializer as _;
    let Some(text) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    match text.trim() {
        "" => Ok(None),
        text => PlanMode::deserialize(text.into_deserializer()).map(Some),
    }
}

#[derive(Deserialize, Debug, Clone)]
pub struct TaskPlan {
    /// Defaulted, because this is a language model's JSON and a missing key
    /// is one of the ways it comes back. [`parse_reply`] fills an empty one
    /// in from the rest of the plan rather than refusing it: the reply is
    /// usable without it, and refusing threw away a whole spawn — including
    /// ones where the caller had already chosen the mode and the parsed
    /// value was about to be overwritten unread.
    #[serde(default, deserialize_with = "plan_mode")]
    pub mode: Option<PlanMode>,
    /// Branch to check out (existing_branch) or to create (new_branch).
    #[serde(default)]
    pub branch: Option<String>,
    /// Base branch for new_branch mode. Defaults to the repo's default branch.
    #[serde(default)]
    pub base_branch: Option<String>,
    /// Short (2-4 word) display name for the agent.
    #[serde(default)]
    pub agent_name: Option<String>,
}

impl TaskPlan {
    /// The mode, or what an unnamed one means. A named branch is a plan to
    /// work on that branch, whether or not it exists yet —
    /// `resolve_workspace` checks out an existing one under the same mode.
    /// With no branch named there is nothing to check out, which is the
    /// repository's own checkout.
    pub fn mode(&self) -> PlanMode {
        self.mode
            .unwrap_or(match self.branch.as_deref().map(str::trim) {
                Some(branch) if !branch.is_empty() => PlanMode::NewBranch,
                _ => PlanMode::Base,
            })
    }
}

/// The resolved workspace for an agent.
#[derive(Debug, Clone)]
pub struct Workspace {
    pub workdir: PathBuf,
    pub branch: Option<String>,
    pub agent_name: String,
}

fn slugify(text: &str, max_words: usize) -> String {
    let slug: Vec<String> = text
        .split_whitespace()
        .take(max_words)
        .map(|w| {
            w.chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect::<String>()
                .to_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect();
    if slug.is_empty() {
        "task".to_string()
    } else {
        slug.join("-")
    }
}

/// Open PRs as JSON via the `gh` CLI, best effort (None if gh is missing,
/// there is no GitHub remote, or the call fails).
fn open_prs(repo: &Path) -> Option<String> {
    let out = Command::new("gh")
        .args([
            "pr",
            "list",
            "--json",
            "number,title,headRefName",
            "--limit",
            "50",
        ])
        .current_dir(repo)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty() && s != "[]").then_some(s)
}

/// Model used by the default planner command. Planning is a tiny
/// classification job, so a small model is the sane default: a one-shot
/// call carries a fixed session overhead that a full-priced model would spend
/// ~50x more on.
pub const DEFAULT_MODEL: &str = "haiku";

/// Planner configuration from the persisted settings, as edited in the
/// settings dialog. The `HARMONIUM_PLANNER_*` variables still override these
/// for one-off runs.
#[derive(Clone, Debug, Default)]
pub struct PlannerSettings {
    /// Full command line; when set, `preset_argv` and `model` are unused.
    pub command: String,
    /// The selected agent preset's command as bash runs it (see
    /// `launch::planner_argv`): its arrays declared ahead of it, the
    /// print-mode flags and the model on it. Empty when no preset is
    /// selected.
    pub preset_argv: Vec<String>,
    /// The task variables, which bash fills in wherever a command names
    /// them, and with a preset its environment's text values — so planning
    /// runs with the same settings as the work, and a sandbox preset plans
    /// inside the sandbox.
    pub env: Vec<(String, String)>,
    /// Model for the default agent's one-shot command.
    pub model: String,
}

/// Ask the LLM to derive a plan from the task description, using an agent
/// CLI in non-interactive one-shot mode. The prompt is appended to the resolved
/// command as its final argument.
///
/// The command is resolved in this order, highest first:
///
/// 1. `HARMONIUM_PLANNER_CMD` — the whole command line.
/// 2. `HARMONIUM_PLANNER_MODEL` — just the `--model` argument. Setting both
///    variables is an error.
/// 3. `settings.command`, the planner command from the settings dialog.
/// 4. `settings.model`, falling back to [`DEFAULT_MODEL`].
pub fn plan_task(
    repo: &Path,
    task: &str,
    base: Option<&str>,
    settings: &PlannerSettings,
) -> Result<TaskPlan> {
    let prompt = planner_prompt(repo, task, base);

    // An exported-but-empty override counts as unset: otherwise an empty
    // _MODEL turns into a bare `--model` that swallows the prompt, and an
    // empty _CMD would trip the mutual-exclusion check against a real _MODEL.
    let override_var = |name: &str| -> Option<String> {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let cmd_override = override_var("HARMONIUM_PLANNER_CMD");
    let model_override = override_var("HARMONIUM_PLANNER_MODEL");
    if cmd_override.is_some() && model_override.is_some() {
        bail!("only one of HARMONIUM_PLANNER_CMD and HARMONIUM_PLANNER_MODEL may be set");
    }
    let non_empty = |value: &str| {
        let value = value.trim().to_string();
        (!value.is_empty()).then_some(value)
    };
    // Env first (one-off overrides), then the settings, then the default. A
    // configured command wins over a configured model, which is what the
    // settings dialog says it does. Every one of them is a command line, run
    // by bash the way an agent's is — the selected preset's arrives already
    // as that argv, with its environment's arrays ahead of it.
    let (command, mut parts) = match (cmd_override, model_override) {
        (Some(command), _) => (command.clone(), shell::bash_command("", &command)),
        (None, Some(model)) => {
            let command = planner_command_for(&model)?;
            (command.clone(), shell::bash_command("", &command))
        }
        (None, None) => match non_empty(&settings.command) {
            Some(command) => (command.clone(), shell::bash_command("", &command)),
            None if !settings.preset_argv.is_empty() => {
                (settings.preset_argv.join(" "), settings.preset_argv.clone())
            }
            None => {
                let command = planner_command_for(
                    &non_empty(&settings.model).unwrap_or_else(|| DEFAULT_MODEL.to_string()),
                )?;
                (command.clone(), shell::bash_command("", &command))
            }
        },
    };
    if command.trim().is_empty() {
        bail!("empty planner command");
    }
    let program = parts.remove(0);
    let out = Command::new(&program)
        .args(&parts)
        .arg(&prompt)
        // In the repository, so a sandboxed preset wraps the project rather
        // than whatever directory harmonium happens to have been started in.
        .current_dir(repo)
        .envs(settings.env.iter().cloned())
        .env_remove("ANTHROPIC_LOG")
        .output()
        .with_context(|| format!("running planner `{command}`"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let message = if stderr.trim().is_empty() {
            stdout
        } else {
            stderr
        };
        bail!("planner failed: {}", snippet(message.trim()));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    crate::log::info(format!("planner replied: {}", snippet(text.trim())));
    let plan = parse_reply(&text, base, task)?;
    crate::log::info(format!("planner plan: {plan:?}"));
    Ok(plan)
}

/// What the planner is asked. With a `base` the workspace is already
/// decided — a new branch forked from it — so the model is told the base
/// and asked only to name the branch and the agent: offering it the other
/// modes would invite it to second-guess a choice that is not its to make.
fn planner_prompt(repo: &Path, task: &str, base: Option<&str>) -> String {
    const NAME_RULE: &str = r##"- "agent_name": a 2-4 word human-readable summary of the task. EXCEPTION: if the task is \
about an existing pull request, it MUST have the form "#<PR number> <2-4 word summary>" \
(e.g. "#42 login crash fix"); take the number from the PR list above or from the task text."##;
    let locals = local_branches(repo);
    let prs = open_prs(repo).unwrap_or_else(|| "(none or unavailable)".into());
    if let Some(base) = base {
        return format!(
            r##"You are a planning assistant for an agent orchestrator. A coding agent will be \
spawned to work on a task inside a git repository, in a worktree on a new branch forked from \
`{base}`. The base branch is fixed; your job is only to name things.

Existing local branches (the new name must not be one of them):
{locals}
Open pull requests (JSON: number, title, headRefName):
{prs}

Task description:
{task}

Reply with ONLY a JSON object (no prose, no code fences) of this shape:
{{
  "branch": string,
  "agent_name": string
}}

Rules:
- "branch": a new kebab-case branch name derived from the task.
{NAME_RULE}"##,
            locals = if locals.is_empty() {
                "(none)".into()
            } else {
                locals.join("\n")
            },
        );
    }
    let remotes = remote_branches(repo);
    let default = default_branch(repo);
    format!(
        r##"You are a planning assistant for an agent orchestrator. A coding agent will be \
spawned to work on a task inside a git repository. Decide how its workspace should be set up.

Repository default branch: {default}
Local branches:
{locals}
Remote branches:
{remotes}
Open pull requests (JSON: number, title, headRefName):
{prs}

Task description:
{task}

Reply with ONLY a JSON object (no prose, no code fences) of this shape:
{{
  "mode": "existing_branch" | "new_branch" | "base",
  "branch": string | null,
  "base_branch": string | null,
  "agent_name": string
}}

Rules:
- "existing_branch": ONLY if the task refers to work on an existing branch or PR AND that \
branch literally appears in the lists above (match remote branches without the remote \
prefix; for a PR, use its headRefName). Set "branch" to it exactly as listed. Never \
invent a branch name for this mode; if no listed branch matches, use "new_branch".
- "new_branch": normal case for a fresh task. Set "branch" to a new kebab-case branch name \
derived from the task, and "base_branch" to the branch to fork from ({default} unless the \
task says otherwise).
- "base": only if the task explicitly asks to work directly on the current checkout \
without a worktree.
{NAME_RULE}"##,
        locals = if locals.is_empty() {
            "(none)".into()
        } else {
            locals.join("\n")
        },
        remotes = if remotes.is_empty() {
            "(none)".into()
        } else {
            remotes.join("\n")
        },
    )
}

/// The plan in the planner's reply. With a given `base` only the names are
/// taken from it: whatever mode or base the model returned anyway is
/// overwritten, and a missing branch name is derived like a forced worktree's.
fn parse_reply(text: &str, base: Option<&str>, task: &str) -> Result<TaskPlan> {
    let mut plan = parse_plan_json(text)?;
    if let Some(base) = base {
        plan.mode = Some(PlanMode::NewBranch);
        plan.base_branch = Some(base.to_string());
        if plan.branch.as_deref().unwrap_or("").trim().is_empty() {
            plan.branch = Some(derived_branch(&plan, task));
        }
    }
    plan.mode = Some(plan.mode());
    Ok(plan)
}

/// A branch name for a worktree the planner named none for, from the agent
/// name it gave or else the task.
fn derived_branch(plan: &TaskPlan, task: &str) -> String {
    let source = plan
        .agent_name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(task);
    format!("harmonium/{}", slugify(source, 4))
}

/// The default planner command for a model name: the default agent run
/// one-shot. A multi-word name would inject extra CLI flags, so it is
/// rejected.
fn planner_command_for(model: &str) -> Result<String> {
    if model.chars().any(char::is_whitespace) {
        bail!("planner model must be a single word, got `{model}`");
    }
    let agent = crate::state::default_agent();
    if agent.command.is_empty() {
        bail!("no agent to plan with: pick a preset or a command in the planner's settings");
    }
    Ok(crate::state::AgentCli::default().oneshot(agent.command, model))
}

/// What a planner said, for a log line or an error.
fn snippet(text: &str) -> String {
    crate::text::excerpt(text, 200)
}

fn parse_plan_json(text: &str) -> Result<TaskPlan> {
    // Be forgiving about surrounding prose or code fences: extract the first
    // top-level JSON object. Include the planner's actual reply in errors so
    // messages like "session limit reached" surface to the user.
    let start = text
        .find('{')
        .ok_or_else(|| anyhow!("planner did not reply with JSON: {}", snippet(text)))?;
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escape = false;
    for (i, c) in text[start..].char_indices() {
        if escape {
            escape = false;
            continue;
        }
        match c {
            '\\' if in_str => escape = true,
            '"' => in_str = !in_str,
            '{' if !in_str => depth += 1,
            '}' if !in_str => {
                depth -= 1;
                if depth == 0 {
                    let candidate = &text[start..start + i + c.len_utf8()];
                    return serde_json::from_str(candidate)
                        .with_context(|| format!("parsing planner JSON: {candidate}"));
                }
            }
            _ => {}
        }
    }
    bail!("unterminated JSON in planner output: {}", snippet(text))
}

/// Override the workspace the planner chose with the one the user asked for.
/// Only the *placement* is forced — the agent name stays whatever the planner
/// derived from the task, which is why the planner runs in every mode.
///
/// Forcing a worktree keeps the planner's branch when it named one (including
/// an existing branch the task refers to, which `resolve_workspace` then
/// checks out in a worktree of its own), and derives one otherwise: the LLM
/// leaves `branch` empty whenever it meant to work on the base checkout.
pub fn apply_workspace_mode(plan: &mut TaskPlan, mode: WorkspaceMode, task: &str) {
    match mode {
        WorkspaceMode::Auto => {}
        WorkspaceMode::NewWorktree => {
            if plan.mode == Some(PlanMode::Base) {
                plan.mode = Some(PlanMode::NewBranch);
            }
            if plan.branch.as_deref().unwrap_or("").trim().is_empty() {
                plan.branch = Some(derived_branch(plan, task));
            }
        }
        WorkspaceMode::RepoRoot => {
            plan.mode = Some(PlanMode::Base);
            plan.branch = None;
            plan.base_branch = None;
        }
    }
}

/// Fallback plan when the LLM is unavailable: new branch off the default branch.
pub fn fallback_plan(repo: &Path, task: &str) -> TaskPlan {
    TaskPlan {
        mode: Some(PlanMode::NewBranch),
        branch: Some(format!("harmonium/{}", slugify(task, 4))),
        base_branch: Some(default_branch(repo)),
        agent_name: Some(slugify(task, 3).replace('-', " ")),
    }
}

/// How a new branch's base is held against the same branch on a remote.
#[derive(Debug, Clone, Copy, Default)]
pub struct BaseCheck<'a> {
    /// The remote measured against; `None`, for a repository without
    /// remotes, checks nothing.
    pub remote: Option<&'a str>,
    /// Fast-forward a base that is behind before cutting from it.
    pub fast_forward: bool,
    /// Cut from a base that is behind anyway: the user saw [`BaseBehind`]
    /// and chose to go on.
    pub allow_behind: bool,
}

#[cfg(test)]
impl<'a> BaseCheck<'a> {
    /// Refuse a base behind `remote`, changing nothing.
    pub fn against(remote: &'a str) -> Self {
        Self {
            remote: Some(remote),
            ..Self::default()
        }
    }
}

/// A new branch's base is behind the same branch on the remote — an error
/// the user may choose to ignore, unlike the others.
#[derive(Debug)]
pub struct BaseBehind {
    pub base: String,
    pub remote: String,
    pub behind: usize,
    /// Why fast-forwarding it, when asked for, failed.
    pub fast_forward_failed: Option<String>,
}

impl std::fmt::Display for BaseBehind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            base,
            remote,
            behind,
            ..
        } = self;
        let s = if *behind == 1 { "" } else { "s" };
        write!(f, "`{base}` is {behind} commit{s} behind `{remote}/{base}`")?;
        if let Some(why) = &self.fast_forward_failed {
            write!(f, " and could not be fast-forwarded: {why}.")?;
        } else {
            write!(f, ".")?;
        }
        write!(
            f,
            " Update it first — a worktree cut from it now would start without \
             those commits."
        )
    }
}

impl std::error::Error for BaseBehind {}

/// Resolve a plan into an actual directory, creating a worktree if necessary.
/// A new branch whose base is behind the remote `check` names is refused
/// with [`BaseBehind`], unless `check` says to fast-forward it or to go on.
pub fn resolve_workspace(
    repo: &Path,
    plan: &TaskPlan,
    task: &str,
    check: BaseCheck,
) -> Result<Workspace> {
    let agent_name = plan
        .agent_name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| slugify(task, 3).replace('-', " "));

    let mode = plan.mode();
    match mode {
        PlanMode::Base => Ok(Workspace {
            workdir: repo.to_path_buf(),
            branch: None,
            agent_name,
        }),
        PlanMode::ExistingBranch | PlanMode::NewBranch => {
            let branch = plan
                .branch
                .clone()
                .filter(|b| !b.trim().is_empty())
                .ok_or_else(|| anyhow!("plan mode {mode:?} requires a branch"))?;

            let reason = lock_reason(&agent_name);
            // One worktree per branch: reuse if it already exists. Locked
            // like a new one, as harmonium deletes it with the agent alike.
            if let Some(path) = existing_worktree_for_branch(repo, &branch) {
                let main = crate::platform::real_path(repo.to_path_buf());
                if crate::platform::real_path(path.clone()) != main {
                    lock_worktree(repo, &path, &reason)?;
                }
                return Ok(Workspace {
                    workdir: path,
                    branch: Some(branch),
                    agent_name,
                });
            }

            let parent = worktrees_dir(repo);
            std::fs::create_dir_all(&parent)?;
            // As git will report it, so the next look for this branch's
            // worktree finds it under the same name.
            let dir = crate::platform::real_path(parent).join(sanitize_for_path(&branch));
            let dir_str = dir.to_string_lossy().into_owned();

            if mode == PlanMode::ExistingBranch {
                if branch_exists_locally(repo, &branch) {
                    git(
                        repo,
                        &[
                            "worktree", "add", "--lock", "--reason", &reason, &dir_str, &branch,
                        ],
                    )?;
                } else if let Some(remote_ref) = remote_ref_for_branch(repo, &branch) {
                    // Create a local tracking branch in the new worktree.
                    git(
                        repo,
                        &[
                            "worktree",
                            "add",
                            "--lock",
                            "--reason",
                            &reason,
                            "-b",
                            &branch,
                            &dir_str,
                            &remote_ref,
                        ],
                    )?;
                } else {
                    bail!("branch `{branch}` not found locally or on any remote");
                }
            } else {
                let base = plan
                    .base_branch
                    .clone()
                    .filter(|b| !b.trim().is_empty())
                    .unwrap_or_else(|| default_branch(repo));
                if branch_exists_locally(repo, &branch) {
                    // Planner said "new" but it already exists; just use it.
                    git(
                        repo,
                        &[
                            "worktree", "add", "--lock", "--reason", &reason, &dir_str, &branch,
                        ],
                    )?;
                } else {
                    let start = base_start_point(repo, &base)?;
                    // Refused rather than silently started behind: a worktree
                    // cut from a stale base is an agent working on code that
                    // was replaced, and it finds out at review time. Updated
                    // only when asked — it may be checked out, and it may
                    // carry commits of its own.
                    let behind = check.remote.and_then(|remote| {
                        Some((remote, commits_behind_remote(repo, remote, &base)?))
                    });
                    if let Some((remote, behind)) = behind.filter(|(_, behind)| *behind > 0) {
                        let fast_forward_failed = check
                            .fast_forward
                            .then(|| fast_forward_branch(repo, remote, &base).err())
                            .flatten()
                            .map(|error| format!("{error:#}"));
                        let level = check.fast_forward && fast_forward_failed.is_none();
                        if !level && !check.allow_behind {
                            return Err(BaseBehind {
                                base: base.clone(),
                                remote: remote.to_string(),
                                behind,
                                fast_forward_failed,
                            }
                            .into());
                        }
                    }
                    git(
                        repo,
                        &[
                            "worktree", "add", "--lock", "--reason", &reason, "-b", &branch,
                            &dir_str, &start,
                        ],
                    )?;
                }
            }
            Ok(Workspace {
                workdir: dir,
                branch: Some(branch),
                agent_name,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{fetch_remote, is_dirty, remove_worktree, worktree_lock};

    #[test]
    fn parses_plain_json() {
        let plan = parse_plan_json(
            r#"{"mode":"new_branch","branch":"fix-login","base_branch":"main","agent_name":"fix login"}"#,
        )
        .unwrap();
        assert_eq!(plan.mode, Some(PlanMode::NewBranch));
        assert_eq!(plan.branch.as_deref(), Some("fix-login"));
    }

    /// A directory that is no repository: the prompt's branch lists come out
    /// empty, which is all these tests need from it.
    fn no_repo() -> PathBuf {
        std::env::temp_dir()
    }

    #[test]
    fn without_a_base_the_planner_chooses_the_workspace() {
        let prompt = planner_prompt(&no_repo(), "fix the login crash", None);
        assert!(prompt.contains("fix the login crash"));
        assert!(prompt.contains(r#""mode": "existing_branch" | "new_branch" | "base""#));
        assert!(prompt.contains(r#""base_branch""#));
    }

    /// A given base is the workspace decided: the model is told it and asked
    /// for names only, with no mode or base it could pick instead.
    #[test]
    fn with_a_base_the_planner_only_names() {
        let prompt = planner_prompt(&no_repo(), "fix the login crash", Some("release-2"));
        assert!(prompt.contains("fix the login crash"));
        assert!(prompt.contains("`release-2`"));
        assert!(prompt.contains(r#""branch": string"#));
        assert!(prompt.contains(r#""agent_name": string"#));
        for offered in [
            "existing_branch",
            "new_branch",
            r#""base_branch""#,
            r#""mode""#,
        ] {
            assert!(!prompt.contains(offered), "{offered} offered in:\n{prompt}");
        }
    }

    #[test]
    fn a_reply_without_a_base_is_taken_as_it_is() {
        let reply = r#"{"mode":"existing_branch","branch":"feature/login","base_branch":null,"agent_name":"login"}"#;
        let plan = parse_reply(reply, None, "continue the login work").unwrap();
        assert_eq!(plan.mode, Some(PlanMode::ExistingBranch));
        assert_eq!(plan.branch.as_deref(), Some("feature/login"));
        assert_eq!(plan.base_branch, None);
    }

    /// Whatever mode or base the model returns anyway, the given base wins.
    #[test]
    fn a_reply_with_a_base_keeps_only_the_names() {
        let reply = r#"{"mode":"existing_branch","branch":"fix-login","base_branch":"main","agent_name":"fix login"}"#;
        let plan = parse_reply(reply, Some("release-2"), "fix the login crash").unwrap();
        assert_eq!(plan.mode, Some(PlanMode::NewBranch));
        assert_eq!(plan.base_branch.as_deref(), Some("release-2"));
        assert_eq!(plan.branch.as_deref(), Some("fix-login"));
        assert_eq!(plan.agent_name.as_deref(), Some("fix login"));

        let reply = r#"{"mode":"base","agent_name":"fix login"}"#;
        let plan = parse_reply(reply, Some("release-2"), "fix the login crash").unwrap();
        assert_eq!(plan.mode, Some(PlanMode::NewBranch));
        assert_eq!(plan.base_branch.as_deref(), Some("release-2"));
        assert_eq!(plan.branch.as_deref(), Some("harmonium/fix-login"));
    }

    #[test]
    fn parses_fenced_json_with_prose() {
        let plan = parse_plan_json(
            "Sure! Here is the plan:\n```json\n{\"mode\": \"base\", \"branch\": null, \"agent_name\": \"quick fix\"}\n```\n",
        )
        .unwrap();
        assert_eq!(plan.mode, Some(PlanMode::Base));
        assert!(plan.branch.is_none());
    }

    /// A worktree cut from a base that `origin` has moved past would start
    /// without those commits, and the agent finds out at review time. It is
    /// refused instead — and "no remote to compare with" is not the same
    /// answer as "up to date".
    /// `invalid reference: master`, which is what git says when the base is
    /// handed over as a bare name it cannot resolve. Two ways in: the planner
    /// names a branch that is not there, or `default_branch` reads
    /// `origin/HEAD` and returns a name no *local* branch has — the usual
    /// shape being a clone whose origin still says `master`.
    /// The planner is a language model, so a key it was asked for can simply
    /// be absent. `mode` was the one required field, and a reply without it
    /// failed the whole spawn — even when a base branch had been given and
    /// the parsed mode was overwritten on the next line unread. This is the
    /// reply that did it, verbatim.
    #[test]
    fn a_reply_without_a_mode_is_still_a_plan() {
        let reply = r#"{"branch": "agents-only-environment-flag", "agent_name": "agents-only environment flag"}"#;

        // With a base branch, the caller has already chosen: a new branch
        // off that base, whatever the planner did or did not say.
        let chosen = parse_reply(reply, Some("main"), "agents only flag").unwrap();
        assert_eq!(chosen.mode, Some(PlanMode::NewBranch));
        assert_eq!(chosen.base_branch.as_deref(), Some("main"));
        assert_eq!(
            chosen.branch.as_deref(),
            Some("agents-only-environment-flag")
        );

        // Without one, the named branch is what says the mode.
        let inferred = parse_reply(reply, None, "agents only flag").unwrap();
        assert_eq!(inferred.mode, Some(PlanMode::NewBranch));
        assert_eq!(
            inferred.branch.as_deref(),
            Some("agents-only-environment-flag")
        );

        // And a reply naming no branch at all is the checkout itself, not a
        // mode `resolve_workspace` would refuse as unknown.
        let bare = parse_reply(r#"{"agent_name": "look around"}"#, None, "look around").unwrap();
        assert_eq!(bare.mode, Some(PlanMode::Base));
    }

    #[test]
    fn a_base_branch_is_resolved_before_git_sees_it() {
        let base_dir = std::env::temp_dir().join(format!(
            "harmonium-base-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|since| since.as_nanos())
                .unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&base_dir);
        let (origin, repo) = (base_dir.join("origin.git"), base_dir.join("repo"));
        std::fs::create_dir_all(&base_dir).unwrap();

        let git_in = |dir: &Path, args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let seed = base_dir.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git_in(&seed, &["init", "-b", "main"]);
        git_in(&seed, &["config", "user.email", "t@t"]);
        git_in(&seed, &["config", "user.name", "t"]);
        std::fs::write(seed.join("a"), "a").unwrap();
        git_in(&seed, &["add", "."]);
        git_in(&seed, &["commit", "-m", "first"]);
        // A `master` that only ever exists on the remote.
        git_in(&seed, &["branch", "master"]);
        let out = Command::new("git")
            .args(["clone", "--bare", "--quiet"])
            .arg(&seed)
            .arg(&origin)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let out = Command::new("git")
            .args(["clone", "--quiet"])
            .arg(&origin)
            .arg(&repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        // The clone checked out `main` only: `master` is a remote ref here.
        assert!(!branch_exists_locally(&repo, "master"));
        assert_eq!(
            remote_ref_for_branch(&repo, "master").as_deref(),
            Some("origin/master")
        );

        let plan = TaskPlan {
            mode: Some(PlanMode::NewBranch),
            branch: Some("harmonium/off-master".into()),
            base_branch: Some("master".into()),
            agent_name: Some("off master".into()),
        };
        resolve_workspace(&repo, &plan, "off master", BaseCheck::against("origin"))
            .expect("a base that only the remote has is still a base");
        assert!(branch_exists_locally(&repo, "harmonium/off-master"));
        let at = |rev: &str| {
            String::from_utf8(
                Command::new("git")
                    .arg("-C")
                    .arg(&repo)
                    .args(["rev-parse", rev])
                    .output()
                    .unwrap()
                    .stdout,
            )
            .unwrap()
        };
        assert_eq!(
            at("harmonium/off-master"),
            at("origin/master"),
            "the worktree has to start where the remote base is"
        );

        // A base that is nowhere says so, instead of leaving git to report a
        // branch name the user never typed.
        let nowhere = TaskPlan {
            mode: Some(PlanMode::NewBranch),
            branch: Some("harmonium/nowhere".into()),
            base_branch: Some("no-such-branch".into()),
            agent_name: Some("nowhere".into()),
        };
        let error = resolve_workspace(&repo, &nowhere, "nowhere", BaseCheck::against("origin"))
            .expect_err("a base that does not exist cannot be forked from")
            .to_string();
        assert!(
            error.contains("`no-such-branch`") && error.contains("not found"),
            "the message has to name the base it could not find: {error}"
        );
        assert!(!branch_exists_locally(&repo, "harmonium/nowhere"));

        let _ = std::fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn a_base_branch_behind_origin_refuses_the_worktree() {
        // Unique per run as well as per process: the directory is created
        // and torn down inside the test, so a name that could repeat is a
        // name two runs can meet in.
        let base = std::env::temp_dir().join(format!(
            "harmonium-behind-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|since| since.as_nanos())
                .unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let (origin, repo) = (base.join("origin.git"), base.join("repo"));
        std::fs::create_dir_all(&base).unwrap();

        let git_in = |dir: &Path, args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let seed = base.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git_in(&seed, &["init", "-b", "main"]);
        git_in(&seed, &["config", "user.email", "t@t"]);
        git_in(&seed, &["config", "user.name", "t"]);
        std::fs::write(seed.join("a"), "a").unwrap();
        git_in(&seed, &["add", "."]);
        git_in(&seed, &["commit", "-m", "first"]);
        let out = Command::new("git")
            .args(["clone", "--bare", "--quiet"])
            .arg(&seed)
            .arg(&origin)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        for target in [&repo, &base.join("other")] {
            let out = Command::new("git")
                .args(["clone", "--quiet"])
                .arg(&origin)
                .arg(target)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        // No remote branch to compare with is unknowable, not fine.
        assert_eq!(commits_behind_remote(&seed, "origin", "main"), None);
        // A fresh clone is level with its origin.
        assert_eq!(commits_behind_remote(&repo, "origin", "main"), Some(0));

        // Somebody else pushes.
        let other = base.join("other");
        git_in(&other, &["config", "user.email", "t@t"]);
        git_in(&other, &["config", "user.name", "t"]);
        std::fs::write(other.join("b"), "b").unwrap();
        git_in(&other, &["add", "."]);
        git_in(&other, &["commit", "-m", "second"]);
        git_in(&other, &["push", "--quiet", "origin", "main"]);

        // Unknown until the fetch — which is why it runs before the planner.
        assert_eq!(commits_behind_remote(&repo, "origin", "main"), Some(0));
        fetch_remote(&repo, "origin").expect("fetching the clone's own origin");
        assert_eq!(commits_behind_remote(&repo, "origin", "main"), Some(1));

        let plan = TaskPlan {
            mode: Some(PlanMode::NewBranch),
            branch: Some("harmonium/stale-base".into()),
            base_branch: Some("main".into()),
            agent_name: Some("stale base".into()),
        };
        // `HARMONIUM_DATA_DIR` is deliberately left alone: these tests share
        // a process, and writing one global would be a race. Under `cfg(test)` `data_dir()` already
        // refuses to resolve to a real session, which is all this needs.
        let error = resolve_workspace(&repo, &plan, "stale base", BaseCheck::against("origin"))
            .expect_err("a base behind origin must not be branched from");
        assert!(
            error.downcast_ref::<BaseBehind>().is_some(),
            "it has to be told apart, to be offered to ignore: {error:#}"
        );
        let error = error.to_string();
        assert!(
            error.contains("1 commit behind `origin/main`"),
            "the message has to say what is behind and by how much: {error}"
        );
        // And nothing was created on the way out.
        assert!(!branch_exists_locally(&repo, "harmonium/stale-base"));

        // Named as the remote branch, it is cut from that, with nothing to
        // check and the local branch left alone.
        let remote_base = TaskPlan {
            branch: Some("harmonium/remote-base".into()),
            base_branch: Some("origin/main".into()),
            ..plan.clone()
        };
        let workspace = resolve_workspace(
            &repo,
            &remote_base,
            "remote base",
            BaseCheck::against("origin"),
        )
        .expect("a remote base is current by definition");
        assert!(workspace.workdir.join("b").exists(), "cut from origin/main");
        assert_eq!(commits_behind_remote(&repo, "origin", "main"), Some(1));

        // Fast-forwarded when asked, here where `main` is checked out nowhere.
        git_in(&repo, &["checkout", "--quiet", "--detach"]);
        let fast_forward = BaseCheck {
            fast_forward: true,
            ..BaseCheck::against("origin")
        };
        resolve_workspace(&repo, &plan, "stale base", fast_forward)
            .expect("a base fast-forwarded first is fine");
        assert_eq!(commits_behind_remote(&repo, "origin", "main"), Some(0));
        git_in(&repo, &["checkout", "--quiet", "main"]);

        // Measured against the remote picked, not always `origin`: a fork
        // level with its own origin can still be behind `upstream`.
        std::fs::write(other.join("c"), "c").unwrap();
        git_in(&other, &["add", "."]);
        git_in(&other, &["commit", "-m", "third"]);
        git_in(
            &repo,
            &["remote", "add", "upstream", &other.to_string_lossy()],
        );
        fetch_remote(&repo, "upstream").expect("fetching the second remote");
        assert_eq!(commits_behind_remote(&repo, "upstream", "main"), Some(1));
        let plan = TaskPlan {
            branch: Some("harmonium/behind-upstream".into()),
            ..plan
        };
        let error = resolve_workspace(
            &repo,
            &plan,
            "behind upstream",
            BaseCheck::against("upstream"),
        )
        .expect_err("a base behind the picked remote must not be branched from")
        .to_string();
        assert!(error.contains("1 commit behind `upstream/main`"), "{error}");

        // Ignored, it is cut from as it is, and left as it is.
        let ignored = TaskPlan {
            branch: Some("harmonium/ignored".into()),
            ..plan.clone()
        };
        let allow = BaseCheck {
            allow_behind: true,
            ..BaseCheck::against("upstream")
        };
        resolve_workspace(&repo, &ignored, "ignored", allow).expect("the user said to go on");
        assert_eq!(commits_behind_remote(&repo, "upstream", "main"), Some(1));

        // Fast-forwarded where it is checked out, its worktree with it.
        let fast_forward = BaseCheck {
            fast_forward: true,
            ..BaseCheck::against("upstream")
        };
        resolve_workspace(&repo, &plan, "behind upstream", fast_forward)
            .expect("the checked-out base is fast-forwarded");
        assert_eq!(commits_behind_remote(&repo, "upstream", "main"), Some(0));
        assert!(repo.join("c").exists(), "the checkout has to move along");

        // One that has diverged cannot be, and that is said.
        git_in(&repo, &["config", "user.email", "t@t"]);
        git_in(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("d"), "d").unwrap();
        git_in(&repo, &["add", "."]);
        git_in(&repo, &["commit", "--quiet", "-m", "local"]);
        std::fs::write(other.join("e"), "e").unwrap();
        git_in(&other, &["add", "."]);
        git_in(&other, &["commit", "-m", "remote"]);
        fetch_remote(&repo, "upstream").expect("fetching the second remote");
        let diverged = TaskPlan {
            branch: Some("harmonium/diverged".into()),
            ..plan
        };
        let error = resolve_workspace(&repo, &diverged, "diverged", fast_forward)
            .expect_err("a diverged base cannot be fast-forwarded");
        let behind = error
            .downcast_ref::<BaseBehind>()
            .expect("still a base behind, to be ignored");
        assert!(behind.fast_forward_failed.is_some(), "{error:#}");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn worktree_lifecycle() {
        let base = std::env::temp_dir().join(format!("harmonium-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        // `HARMONIUM_DATA_DIR` is left alone: the tests share a process, and
        // pointing it at `base`, removed below, removed the worktrees of
        // tests running alongside. This test's own worktrees directory is
        // named after `repo`, so it is removed alone at the end.

        let run = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "hello").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "init"]);
        run(&["branch", "feature/existing"]);

        // New branch off main.
        let plan = TaskPlan {
            mode: Some(PlanMode::NewBranch),
            branch: Some("harmonium/test-task".into()),
            base_branch: Some("main".into()),
            agent_name: Some("test task".into()),
        };
        let ws =
            resolve_workspace(&repo, &plan, "test task", BaseCheck::against("origin")).unwrap();
        assert!(ws.workdir.join("a.txt").exists());
        assert_eq!(ws.branch.as_deref(), Some("harmonium/test-task"));
        // Locked, so no other agent's `git worktree prune` can take it.
        assert_eq!(
            worktree_lock(&repo, &ws.workdir).as_deref(),
            Some("harmonium agent test task")
        );

        // Same branch again: must reuse the same worktree (one per branch).
        let ws2 =
            resolve_workspace(&repo, &plan, "test task", BaseCheck::against("origin")).unwrap();
        assert_eq!(ws.workdir, ws2.workdir);

        // Existing branch.
        let plan = TaskPlan {
            mode: Some(PlanMode::ExistingBranch),
            branch: Some("feature/existing".into()),
            base_branch: None,
            agent_name: None,
        };
        let ws3 = resolve_workspace(
            &repo,
            &plan,
            "continue feature",
            BaseCheck::against("origin"),
        )
        .unwrap();
        assert!(ws3.workdir.join("a.txt").exists());
        assert_ne!(ws3.workdir, ws.workdir);
        assert!(worktree_lock(&repo, &ws3.workdir).is_some());

        // A given base: the new branch forks from it, not from main.
        let git_out = |dir: &Path, args: &[&str]| git(dir, args).unwrap().trim().to_string();
        std::fs::write(ws3.workdir.join("feature.txt"), "feature").unwrap();
        git_out(&ws3.workdir, &["add", "."]);
        git_out(&ws3.workdir, &["commit", "-m", "feature work"]);
        let reply = r#"{"mode":"existing_branch","branch":"on-feature","base_branch":"main","agent_name":"on feature"}"#;
        let plan = parse_reply(reply, Some("feature/existing"), "build on the feature").unwrap();
        let ws5 = resolve_workspace(
            &repo,
            &plan,
            "build on the feature",
            BaseCheck::against("origin"),
        )
        .unwrap();
        assert_eq!(ws5.branch.as_deref(), Some("on-feature"));
        assert!(worktree_lock(&repo, &ws5.workdir).is_some());
        assert_eq!(
            git_out(&ws5.workdir, &["rev-parse", "HEAD"]),
            git_out(&repo, &["rev-parse", "feature/existing"])
        );

        // An unknown base is refused by name, and creates nothing.
        let error = base_start_point(&repo, "no-such-base")
            .unwrap_err()
            .to_string();
        assert!(error.contains("`no-such-base`"), "{error}");
        let plan = parse_reply(
            reply.replace("on-feature", "orphan").as_str(),
            Some("no-such-base"),
            "x",
        )
        .unwrap();
        assert!(resolve_workspace(&repo, &plan, "x", BaseCheck::against("origin")).is_err());
        assert!(!branch_exists_locally(&repo, "orphan"));

        // Base mode: work directly in the repo.
        let plan = TaskPlan {
            mode: Some(PlanMode::Base),
            branch: None,
            base_branch: None,
            agent_name: Some("quick".into()),
        };
        let ws4 = resolve_workspace(&repo, &plan, "quick", BaseCheck::against("origin")).unwrap();
        assert_eq!(ws4.workdir, repo);
        assert!(ws4.branch.is_none());

        // What another agent's sandbox sees: the shared `.git`, but not this
        // worktree. Its prune, explicit or from `gc --auto`, leaves it be.
        let hidden = base.join("hidden");
        std::fs::rename(&ws.workdir, &hidden).unwrap();
        run(&["worktree", "prune"]);
        std::fs::rename(&hidden, &ws.workdir).unwrap();
        assert_eq!(
            existing_worktree_for_branch(&repo, "harmonium/test-task"),
            Some(ws.workdir.clone())
        );
        assert!(!is_dirty(&ws.workdir).unwrap(), "the worktree still works");

        // A worktree from before harmonium locked them is removed alike.
        run(&["worktree", "unlock", &ws3.workdir.to_string_lossy()]);
        remove_worktree(&repo, &ws3.workdir).unwrap();
        assert!(!ws3.workdir.exists());

        // A fresh worktree is clean; any uncommitted work makes it dirty.
        assert!(!is_dirty(&ws.workdir).unwrap());
        std::fs::write(ws.workdir.join("b.txt"), "wip").unwrap();
        assert!(is_dirty(&ws.workdir).unwrap(), "untracked file counts");
        // Removal refuses while it is dirty, so no work can be lost.
        assert!(remove_worktree(&repo, &ws.workdir).is_err());
        assert!(
            worktree_lock(&repo, &ws.workdir).is_some(),
            "a refused removal leaves it locked"
        );
        std::fs::remove_file(ws.workdir.join("b.txt")).unwrap();
        assert!(!is_dirty(&ws.workdir).unwrap());

        // Clean: the checkout goes, the branch stays.
        remove_worktree(&repo, &ws.workdir).unwrap();
        assert!(!ws.workdir.exists());
        assert!(branch_exists_locally(&repo, "harmonium/test-task"));
        assert!(existing_worktree_for_branch(&repo, "harmonium/test-task").is_none());

        let _ = std::fs::remove_dir_all(worktrees_dir(&repo));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A configured planner command is a command line like an agent's:
    /// read by bash, with the task variables in its environment and the
    /// prompt appended as its last argument.
    #[test]
    fn a_planner_command_is_run_by_bash() {
        if std::env::var_os("HARMONIUM_PLANNER_CMD").is_some()
            || std::env::var_os("HARMONIUM_PLANNER_MODEL").is_some()
        {
            return;
        }
        let repo = std::env::temp_dir();
        let settings = PlannerSettings {
            command: r#"printf '{"mode":"base","agent_name":"%s %s"}' "$NAME" ; : "#.into(),
            env: vec![("NAME".into(), "from bash".into())],
            ..PlannerSettings::default()
        };
        let plan = plan_task(&repo, "the task", None, &settings).unwrap();
        assert_eq!(plan.agent_name.as_deref(), Some("from bash "));
        // The prompt arrives as one argument, however it is quoted.
        let settings = PlannerSettings {
            command: r#"printf '{"mode":"base","agent_name":"%s"}' "$#""#.into(),
            ..PlannerSettings::default()
        };
        let plan = plan_task(&repo, "it's a \"task\"", None, &settings).unwrap();
        assert_eq!(plan.agent_name.as_deref(), Some("1"));
    }

    fn plan(mode: PlanMode, branch: Option<&str>) -> TaskPlan {
        TaskPlan {
            mode: Some(mode),
            branch: branch.map(str::to_string),
            base_branch: Some("main".into()),
            agent_name: Some("fix login crash".into()),
        }
    }

    #[test]
    fn workspace_mode_auto_changes_nothing() {
        let mut p = plan(PlanMode::Base, None);
        apply_workspace_mode(&mut p, WorkspaceMode::Auto, "work on the checkout");
        assert_eq!(p.mode, Some(PlanMode::Base));
        assert_eq!(p.branch, None);
    }

    #[test]
    fn workspace_mode_forces_a_worktree() {
        // The planner wanted the base checkout and named no branch, so one is
        // derived from the name it *did* give.
        let mut p = plan(PlanMode::Base, None);
        apply_workspace_mode(&mut p, WorkspaceMode::NewWorktree, "just look around");
        assert_eq!(p.mode, Some(PlanMode::NewBranch));
        assert_eq!(p.branch.as_deref(), Some("harmonium/fix-login-crash"));

        // A branch the planner chose is kept, existing ones included.
        let mut p = plan(PlanMode::ExistingBranch, Some("feature/login"));
        apply_workspace_mode(
            &mut p,
            WorkspaceMode::NewWorktree,
            "continue the login work",
        );
        assert_eq!(p.mode, Some(PlanMode::ExistingBranch));
        assert_eq!(p.branch.as_deref(), Some("feature/login"));

        // No agent name to derive from: fall back to the task text.
        let mut p = TaskPlan {
            mode: Some(PlanMode::Base),
            branch: Some("  ".into()),
            base_branch: None,
            agent_name: None,
        };
        apply_workspace_mode(&mut p, WorkspaceMode::NewWorktree, "Add a Retry Button");
        assert_eq!(p.branch.as_deref(), Some("harmonium/add-a-retry-button"));
    }

    #[test]
    fn workspace_mode_forces_the_repo_root() {
        let mut p = plan(PlanMode::NewBranch, Some("harmonium/whatever"));
        apply_workspace_mode(&mut p, WorkspaceMode::RepoRoot, "fix the login crash");
        assert_eq!(p.mode, Some(PlanMode::Base));
        assert_eq!(p.branch, None);
        assert_eq!(p.base_branch, None);
        // The name is the planner's in every mode.
        assert_eq!(p.agent_name.as_deref(), Some("fix login crash"));
    }

    #[test]
    fn slugify_basic() {
        assert_eq!(slugify("Fix the Login-Bug now!", 3), "fix-the-loginbug");
        assert_eq!(slugify("", 3), "task");
    }
}
