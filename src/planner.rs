//! Turns a free-form task description into a concrete workspace for an agent:
//! which branch to check out in a worktree, whether to create a new branch
//! (and from which base), or whether to work directly on the project's base
//! checkout. The decision is delegated to an LLM (the `claude` CLI in print
//! mode); if that fails we fall back to a new branch derived from the task.

use anyhow::{anyhow, bail, Context as _, Result};
use serde::Deserialize;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::state::{data_dir, WorkspaceMode};

#[derive(Deserialize, Debug, Clone)]
pub struct TaskPlan {
    /// "existing_branch" | "new_branch" | "base".
    ///
    /// Defaulted, because this is a language model's JSON and a missing key
    /// is one of the ways it comes back. [`parse_reply`] fills an empty one
    /// in from the rest of the plan rather than refusing it: the reply is
    /// usable without it, and refusing threw away a whole spawn — including
    /// ones where the caller had already chosen the mode and the parsed
    /// value was about to be overwritten unread.
    #[serde(default)]
    pub mode: String,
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

/// The resolved workspace for an agent.
#[derive(Debug, Clone)]
pub struct Workspace {
    pub workdir: PathBuf,
    pub branch: Option<String>,
    pub agent_name: String,
}

fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .with_context(|| format!("running git {args:?} in {}", repo.display()))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn is_git_repo(path: &Path) -> bool {
    git(path, &["rev-parse", "--git-dir"]).is_ok()
}

fn local_branches(repo: &Path) -> Vec<String> {
    git(repo, &["branch", "--format=%(refname:short)"])
        .map(|s| s.lines().map(|l| l.trim().to_string()).collect())
        .unwrap_or_default()
}

fn remote_branches(repo: &Path) -> Vec<String> {
    git(repo, &["branch", "-r", "--format=%(refname:short)"])
        .map(|s| {
            s.lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.contains("HEAD"))
                .collect()
        })
        .unwrap_or_default()
}

pub fn default_branch(repo: &Path) -> String {
    if let Ok(head) = git(repo, &["symbolic-ref", "refs/remotes/origin/HEAD"]) {
        if let Some(name) = head.trim().strip_prefix("refs/remotes/origin/") {
            return name.to_string();
        }
    }
    let locals = local_branches(repo);
    for candidate in ["main", "master"] {
        if locals.iter().any(|b| b == candidate) {
            return candidate.to_string();
        }
    }
    git(repo, &["rev-parse", "--abbrev-ref", "HEAD"])
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "main".to_string())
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
        .args(["pr", "list", "--json", "number,title,headRefName", "--limit", "50"])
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
/// classification job, so a small model is the sane default: a `claude -p`
/// call carries a fixed session overhead that a full-priced model would spend
/// ~50x more on.
pub const DEFAULT_MODEL: &str = "haiku";

/// Planner configuration from the persisted settings, as edited in the
/// settings dialog. The `HARMONIUM_PLANNER_*` variables still override these
/// for one-off runs.
#[derive(Clone, Debug, Default)]
pub struct PlannerSettings {
    /// Full command line; when set, `preset_command` and `model` are unused.
    pub command: String,
    /// Argv derived from the selected agent preset, already split, already
    /// `$VAR`-expanded, and already carrying the print-mode flags and the
    /// model. Empty when no preset is selected.
    pub preset_argv: Vec<String>,
    /// Environment from that preset, so planning runs with the same settings
    /// as the work — a sandbox preset plans inside the sandbox — and the
    /// task variables, which bash fills in where the command names them.
    pub env: Vec<(String, String)>,
    /// Model for the default `claude -p --model <model>` command.
    pub model: String,
}

/// Ask the LLM to derive a plan from the task description, using the `claude`
/// CLI in non-interactive print mode. The prompt is appended to the resolved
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
        bail!(
            "only one of HARMONIUM_PLANNER_CMD and HARMONIUM_PLANNER_MODEL may be set"
        );
    }
    let non_empty = |value: &str| {
        let value = value.trim().to_string();
        (!value.is_empty()).then_some(value)
    };
    // Env first (one-off overrides), then the settings, then the default. A
    // configured command wins over a configured model, which is what the
    // settings dialog says it does.
    // The selected agent preset arrives already split and expanded; the other
    // sources are command *lines* and are split here.
    let (command, mut parts) = match (cmd_override, model_override) {
        (Some(command), _) => (command.clone(), split_command(&command)),
        (None, Some(model)) => {
            let command = planner_command_for(&model)?;
            (command.clone(), split_command(&command))
        }
        (None, None) => match non_empty(&settings.command) {
            Some(command) => (command.clone(), split_command(&command)),
            None if !settings.preset_argv.is_empty() => {
                (settings.preset_argv.join(" "), settings.preset_argv.clone())
            }
            None => {
                let command = planner_command_for(
                    &non_empty(&settings.model).unwrap_or_else(|| DEFAULT_MODEL.to_string()),
                )?;
                (command.clone(), split_command(&command))
            }
        },
    };
    if parts.is_empty() {
        bail!("empty planner command");
    }
    crate::log::info(format!("planner: running `{command}` for task: {task}"));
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
        let message = if stderr.trim().is_empty() { stdout } else { stderr };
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
            locals = if locals.is_empty() { "(none)".into() } else { locals.join("\n") },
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
        locals = if locals.is_empty() { "(none)".into() } else { locals.join("\n") },
        remotes = if remotes.is_empty() { "(none)".into() } else { remotes.join("\n") },
    )
}

/// The plan in the planner's reply. With a given `base` only the names are
/// taken from it: whatever mode or base the model returned anyway is
/// overwritten, and a missing branch name is derived like a forced worktree's.
fn parse_reply(text: &str, base: Option<&str>, task: &str) -> Result<TaskPlan> {
    let mut plan = parse_plan_json(text)?;
    if let Some(base) = base {
        plan.mode = "new_branch".into();
        plan.base_branch = Some(base.to_string());
        if plan.branch.as_deref().unwrap_or("").trim().is_empty() {
            plan.branch = Some(derived_branch(&plan, task));
        }
    }
    if plan.mode.trim().is_empty() {
        // A named branch is a plan to work on that branch, whether or not it
        // exists yet — `resolve_workspace` checks out an existing one under
        // the same mode. With no branch named there is nothing to check out,
        // which is the repository's own checkout.
        plan.mode = match plan.branch.as_deref().map(str::trim) {
            Some(branch) if !branch.is_empty() => "new_branch",
            _ => "base",
        }
        .into();
    }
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

/// The default planner command for a model name. A multi-word name would
/// inject extra CLI flags, so it is rejected.
fn planner_command_for(model: &str) -> Result<String> {
    if model.chars().any(char::is_whitespace) {
        bail!("planner model must be a single word, got `{model}`");
    }
    Ok(format!("claude -p --model {model}"))
}

/// First ~200 chars of a message, for error reporting.
fn snippet(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return "(no output)".into();
    }
    let mut end = text.len().min(200);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    if end < text.len() {
        format!("{}…", &text[..end])
    } else {
        text.to_string()
    }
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
            if plan.mode == "base" {
                plan.mode = "new_branch".into();
            }
            if plan.branch.as_deref().unwrap_or("").trim().is_empty() {
                plan.branch = Some(derived_branch(plan, task));
            }
        }
        WorkspaceMode::RepoRoot => {
            plan.mode = "base".into();
            plan.branch = None;
            plan.base_branch = None;
        }
    }
}

/// Fallback plan when the LLM is unavailable: new branch off the default branch.
pub fn fallback_plan(repo: &Path, task: &str) -> TaskPlan {
    TaskPlan {
        mode: "new_branch".into(),
        branch: Some(format!("harmonium/{}", slugify(task, 4))),
        base_branch: Some(default_branch(repo)),
        agent_name: Some(slugify(task, 3).replace('-', " ")),
    }
}

/// Split a command line into program + args, honoring quotes and backslash
/// escapes (a small subset of shell word splitting).
/// Where the `$(` opened immediately before `rest` is closed, as a byte
/// offset into `rest` — or `None` when it never is.
///
/// One function, because the rule is needed in two places that must agree:
/// the splitter keeps a substitution inside a single word, and the
/// expansion finds the command to run. Two copies of it is how a value
/// comes to be split one way and expanded another.
///
/// Quoting follows a shell. A single-quoted run ends only at the next
/// quote — a backslash in there is a backslash. Inside double quotes, and
/// outside quotes, a backslash escapes whatever follows. Parentheses are
/// counted, so a nested `$(…)` is part of this one, and a `)` inside quotes
/// is text.
pub(crate) fn substitution_end(rest: &str) -> Option<usize> {
    #[derive(Clone, Copy, PartialEq)]
    enum Quote {
        None,
        Single,
        Double,
    }
    let mut depth = 0usize;
    let mut quote = Quote::None;
    let mut chars = rest.char_indices();
    while let Some((index, c)) = chars.next() {
        match (quote, c) {
            (Quote::Single, '\'') => quote = Quote::None,
            (Quote::Single, _) => {}
            (Quote::Double, '\\') | (Quote::None, '\\') => {
                chars.next();
            }
            (Quote::Double, '"') => quote = Quote::None,
            (Quote::Double, _) => {}
            (Quote::None, '\'') => quote = Quote::Single,
            (Quote::None, '"') => quote = Quote::Double,
            (Quote::None, '(') => depth += 1,
            (Quote::None, ')') if depth == 0 => return Some(index),
            (Quote::None, ')') => depth -= 1,
            (Quote::None, _) => {}
        }
    }
    None
}

pub fn split_command(input: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut chars = input.chars();
    let mut in_single = false;
    let mut in_double = false;
    let mut had_quotes = false;
    while let Some(c) = chars.next() {
        match c {
            '\'' if !in_double => {
                in_single = !in_single;
                had_quotes = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                had_quotes = true;
            }
            '\\' if !in_single => {
                match chars.next() {
                    // A backslash at the end of a line continues it, as in a
                    // shell: both characters disappear and the command carries
                    // on. Only reachable now that a command can be written
                    // over several lines — before this it produced an argument
                    // consisting of a newline.
                    Some('\n') => {}
                    Some(next) => current.push(next),
                    None => {}
                }
            }
            // `$(…)` is one piece of a word, spaces and all, the way a
            // shell keeps a substitution together before deciding what to
            // do with it. Without this a value like `$(git rev-parse HEAD)`
            // is three words and nothing can put it back together.
            '$' if !in_single && chars.as_str().starts_with('(') => {
                chars.next();
                let rest = chars.as_str();
                match substitution_end(rest) {
                    Some(end) => {
                        current.push_str("$(");
                        current.push_str(&rest[..=end]);
                        chars = rest[end + 1..].chars();
                    }
                    // Never closed. Everything after it belongs to the
                    // unterminated substitution, as it does for a shell
                    // hitting EOF while looking for the `)` — so the word
                    // keeps the text whole and the expansion reports it,
                    // rather than the value being truncated at the next
                    // space and a stray word turning into a second error.
                    None => {
                        current.push_str("$(");
                        current.push_str(rest);
                        chars = "".chars();
                    }
                }
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if !current.is_empty() || had_quotes {
                    parts.push(std::mem::take(&mut current));
                }
                had_quotes = false;
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() || had_quotes {
        parts.push(current);
    }
    parts
}

fn sanitize_for_path(branch: &str) -> String {
    branch
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect()
}

/// Directory under which harmonium places worktrees for `repo`.
fn worktrees_dir(repo: &Path) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    repo.hash(&mut hasher);
    let name = repo
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".into());
    data_dir()
        .join("worktrees")
        .join(format!("{name}-{:08x}", hasher.finish() as u32))
}

/// Find an existing worktree that has `branch` checked out. Git enforces one
/// worktree per branch, so if one exists we must reuse it.
fn existing_worktree_for_branch(repo: &Path, branch: &str) -> Option<PathBuf> {
    let out = git(repo, &["worktree", "list", "--porcelain"]).ok()?;
    let mut current_path: Option<PathBuf> = None;
    for line in out.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            current_path = Some(PathBuf::from(p));
        } else if let Some(b) = line.strip_prefix("branch ") {
            let short = b.strip_prefix("refs/heads/").unwrap_or(b);
            if short == branch {
                return current_path.clone();
            }
        }
    }
    None
}

/// Whether `workdir` has uncommitted work: staged, modified or untracked
/// files. Ignored files don't count — build output shouldn't pin a worktree
/// down. This is the same question `git worktree remove` asks before it
/// refuses, asked early so the refusal can be explained.
pub fn is_dirty(workdir: &Path) -> Result<bool> {
    Ok(!git(workdir, &["status", "--porcelain"])?.trim().is_empty())
}

/// Delete the worktree at `workdir`, both its directory and the metadata
/// `repo` keeps for it. The **branch is left alone**: its commits are what the
/// work actually is, and they stay reachable once the checkout is gone.
pub fn remove_worktree(repo: &Path, workdir: &Path) -> Result<()> {
    git(
        repo,
        &["worktree", "remove", &workdir.to_string_lossy()],
    )?;
    Ok(())
}

fn branch_exists_locally(repo: &Path, branch: &str) -> bool {
    git(repo, &["rev-parse", "--verify", &format!("refs/heads/{branch}")]).is_ok()
}

fn remote_ref_for_branch(repo: &Path, branch: &str) -> Option<String> {
    let remotes = remote_branches(repo);
    remotes
        .into_iter()
        .find(|r| r.split_once('/').map(|(_, b)| b == branch).unwrap_or(false))
}

/// Bring `origin` up to date, so what the base branch is measured against
/// is current rather than whenever it was last fetched.
///
/// A repository with no `origin` is nothing to do rather than a failure —
/// a worktree off a purely local branch cannot be behind anything.
pub fn fetch_origin(repo: &Path) -> Result<()> {
    let remotes = git(repo, &["remote"]).unwrap_or_default();
    if !remotes.lines().any(|remote| remote.trim() == "origin") {
        return Ok(());
    }
    git(repo, &["fetch", "--quiet", "origin"])
        .map(|_| ())
        .context("fetching origin")
}

/// How many commits `origin/<branch>` has that `branch` does not.
///
/// `None` when there is nothing to compare against — no such remote branch,
/// or no remote at all. Zero and `None` are deliberately different: one
/// means up to date, the other means unknowable, and only the first is
/// something to report as fine.
pub fn commits_behind_origin(repo: &Path, branch: &str) -> Option<usize> {
    let remote = format!("refs/remotes/origin/{branch}");
    git(repo, &["rev-parse", "--verify", "--quiet", &remote]).ok()?;
    let range = format!("{branch}..origin/{branch}");
    git(repo, &["rev-list", "--count", &range])
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// What a new branch off `base` starts from: the local branch, or else the
/// remote one of that name (`origin/x`, or `x` found on a remote), which a
/// fetch has just brought up to date.
pub fn base_start_point(repo: &Path, base: &str) -> Result<String> {
    if branch_exists_locally(repo, base) {
        return Ok(base.to_string());
    }
    let remotes = remote_branches(repo);
    if remotes.iter().any(|remote| remote == base) {
        return Ok(base.to_string());
    }
    remote_ref_for_branch(repo, base)
        .ok_or_else(|| anyhow!("base branch `{base}` not found locally or on any remote"))
}

/// Resolve a plan into an actual directory, creating a worktree if necessary.
pub fn resolve_workspace(repo: &Path, plan: &TaskPlan, task: &str) -> Result<Workspace> {
    let agent_name = plan
        .agent_name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| slugify(task, 3).replace('-', " "));

    match plan.mode.as_str() {
        "base" => Ok(Workspace {
            workdir: repo.to_path_buf(),
            branch: None,
            agent_name,
        }),
        "existing_branch" | "new_branch" => {
            let branch = plan
                .branch
                .clone()
                .filter(|b| !b.trim().is_empty())
                .ok_or_else(|| anyhow!("plan mode {} requires a branch", plan.mode))?;

            // One worktree per branch: reuse if it already exists.
            if let Some(path) = existing_worktree_for_branch(repo, &branch) {
                return Ok(Workspace {
                    workdir: path,
                    branch: Some(branch),
                    agent_name,
                });
            }

            let dir = worktrees_dir(repo).join(sanitize_for_path(&branch));
            std::fs::create_dir_all(dir.parent().unwrap())?;
            let dir_str = dir.to_string_lossy().into_owned();

            if plan.mode == "existing_branch" {
                if branch_exists_locally(repo, &branch) {
                    git(repo, &["worktree", "add", &dir_str, &branch])?;
                } else if let Some(remote_ref) = remote_ref_for_branch(repo, &branch) {
                    // Create a local tracking branch in the new worktree.
                    git(
                        repo,
                        &["worktree", "add", "-b", &branch, &dir_str, &remote_ref],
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
                    git(repo, &["worktree", "add", &dir_str, &branch])?;
                } else {
                    let start = base_start_point(repo, &base)?;
                    // Refused rather than silently started behind: a worktree
                    // cut from a stale base is an agent working on code that
                    // was replaced, and it finds out at review time. Updating
                    // the base is not done here — it may be checked out, and
                    // it may carry commits of its own.
                    if let Some(behind) = commits_behind_origin(repo, &base) {
                        if behind > 0 {
                            bail!(
                                "`{base}` is {behind} commit{} behind `origin/{base}`. \
                                 Update it first — a worktree cut from it now would \
                                 start without those commits.",
                                if behind == 1 { "" } else { "s" }
                            );
                        }
                    }
                    git(repo, &["worktree", "add", "-b", &branch, &dir_str, &start])?;
                }
            }
            Ok(Workspace {
                workdir: dir,
                branch: Some(branch),
                agent_name,
            })
        }
        other => bail!("unknown plan mode `{other}`"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command is edited in a field that grows to several lines, so it
    /// arrives here with newlines in it — both as plain separators and as
    /// shell-style continuations.
    #[test]
    fn a_command_written_over_several_lines_splits_the_same() {
        let one_line = split_command("claude-isol -v /r:/r -- --continue");

        // Newlines are whitespace, like any other separator.
        assert_eq!(split_command("claude-isol -v /r:/r\n  -- --continue"), one_line);

        // And a trailing backslash continues the line rather than becoming an
        // argument of its own.
        assert_eq!(
            split_command("claude-isol -v /r:/r \\\n  -- --continue"),
            one_line
        );

        // A backslash still escapes anything else, including a space.
        assert_eq!(
            split_command("cmd a\\ b"),
            vec!["cmd".to_string(), "a b".to_string()]
        );
    }

    /// The one rule two places depend on: the splitter keeps a substitution
    /// inside a word, and the expansion finds the command inside it. They
    /// were separate scanners that already disagreed about backslashes,
    /// which is a value that splits one way and expands another.
    #[test]
    fn a_substitution_ends_where_a_shell_would_end_it() {
        // `rest` is what follows the opening `$(`; the offset is the `)`.
        fn end(rest: &str) -> Option<&str> {
            substitution_end(rest).map(|at| &rest[..at])
        }

        assert_eq!(end("echo hi)"), Some("echo hi"));
        assert_eq!(end("echo hi) trailing"), Some("echo hi"));
        // Nested substitutions and bare subshells are counted, not ended at.
        assert_eq!(end("echo $(echo in))"), Some("echo $(echo in)"));
        assert_eq!(end("(cd /tmp && pwd))"), Some("(cd /tmp && pwd)"));
        // A paren inside quotes is text.
        assert_eq!(end("echo 'a)b')"), Some("echo 'a)b'"));
        assert_eq!(end("echo \"a)b\")"), Some("echo \"a)b\""));
        // A quote inside the other kind of quote does not open a run.
        assert_eq!(end("echo \"it's )\")"), Some("echo \"it's )\""));
        // Backslash escapes the next character outside quotes and inside
        // double quotes — this is where the two old copies differed.
        assert_eq!(end("echo \\))"), Some("echo \\)"));
        assert_eq!(end("echo \"\\\"\" )"), Some("echo \"\\\"\" "));
        // ...but not inside single quotes, where a backslash is a backslash.
        assert_eq!(end("echo '\\')"), Some("echo '\\'"));
        // Never closed.
        assert_eq!(end("echo unterminated"), None);
        assert_eq!(end("echo 'unclosed quote)"), None);
        assert_eq!(end("echo $(nested unclosed)"), None);
        // Empty is closed immediately.
        assert_eq!(end(")"), Some(""));
    }

    /// And the splitter applies it: a substitution is one word however much
    /// whitespace is inside it.
    #[test]
    fn a_substitution_stays_in_one_word() {
        assert_eq!(
            split_command("V=$(git rev-parse --abbrev-ref HEAD) W=2"),
            vec!["V=$(git rev-parse --abbrev-ref HEAD)".to_string(), "W=2".to_string()]
        );
        assert_eq!(
            split_command("a $(echo 'x y') b"),
            vec!["a".to_string(), "$(echo 'x y')".to_string(), "b".to_string()]
        );
        // Unterminated: the rest of the input belongs to it, rather than the
        // word being cut at the next space.
        assert_eq!(
            split_command("V=$(echo oops and more"),
            vec!["V=$(echo oops and more".to_string()]
        );
        // Inside single quotes `$(` is text, and the quotes still group.
        assert_eq!(
            split_command("'$(not a substitution)'"),
            vec!["$(not a substitution)".to_string()]
        );
    }

    #[test]
    fn parses_plain_json() {
        let plan = parse_plan_json(
            r#"{"mode":"new_branch","branch":"fix-login","base_branch":"main","agent_name":"fix login"}"#,
        )
        .unwrap();
        assert_eq!(plan.mode, "new_branch");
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
        for offered in ["existing_branch", "new_branch", r#""base_branch""#, r#""mode""#] {
            assert!(!prompt.contains(offered), "{offered} offered in:\n{prompt}");
        }
    }

    #[test]
    fn a_reply_without_a_base_is_taken_as_it_is() {
        let reply = r#"{"mode":"existing_branch","branch":"feature/login","base_branch":null,"agent_name":"login"}"#;
        let plan = parse_reply(reply, None, "continue the login work").unwrap();
        assert_eq!(plan.mode, "existing_branch");
        assert_eq!(plan.branch.as_deref(), Some("feature/login"));
        assert_eq!(plan.base_branch, None);
    }

    /// Whatever mode or base the model returns anyway, the given base wins.
    #[test]
    fn a_reply_with_a_base_keeps_only_the_names() {
        let reply = r#"{"mode":"existing_branch","branch":"fix-login","base_branch":"main","agent_name":"fix login"}"#;
        let plan = parse_reply(reply, Some("release-2"), "fix the login crash").unwrap();
        assert_eq!(plan.mode, "new_branch");
        assert_eq!(plan.base_branch.as_deref(), Some("release-2"));
        assert_eq!(plan.branch.as_deref(), Some("fix-login"));
        assert_eq!(plan.agent_name.as_deref(), Some("fix login"));

        let reply = r#"{"mode":"base","agent_name":"fix login"}"#;
        let plan = parse_reply(reply, Some("release-2"), "fix the login crash").unwrap();
        assert_eq!(plan.mode, "new_branch");
        assert_eq!(plan.base_branch.as_deref(), Some("release-2"));
        assert_eq!(plan.branch.as_deref(), Some("harmonium/fix-login"));
    }

    #[test]
    fn parses_fenced_json_with_prose() {
        let plan = parse_plan_json(
            "Sure! Here is the plan:\n```json\n{\"mode\": \"base\", \"branch\": null, \"agent_name\": \"quick fix\"}\n```\n",
        )
        .unwrap();
        assert_eq!(plan.mode, "base");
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
        assert_eq!(chosen.mode, "new_branch");
        assert_eq!(chosen.base_branch.as_deref(), Some("main"));
        assert_eq!(chosen.branch.as_deref(), Some("agents-only-environment-flag"));

        // Without one, the named branch is what says the mode.
        let inferred = parse_reply(reply, None, "agents only flag").unwrap();
        assert_eq!(inferred.mode, "new_branch");
        assert_eq!(inferred.branch.as_deref(), Some("agents-only-environment-flag"));

        // And a reply naming no branch at all is the checkout itself, not a
        // mode `resolve_workspace` would refuse as unknown.
        let bare = parse_reply(r#"{"agent_name": "look around"}"#, None, "look around").unwrap();
        assert_eq!(bare.mode, "base");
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
            let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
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
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let out = Command::new("git")
            .args(["clone", "--quiet"])
            .arg(&origin)
            .arg(&repo)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

        // The clone checked out `main` only: `master` is a remote ref here.
        assert!(!branch_exists_locally(&repo, "master"));
        assert_eq!(
            remote_ref_for_branch(&repo, "master").as_deref(),
            Some("origin/master")
        );

        let plan = TaskPlan {
            mode: "new_branch".into(),
            branch: Some("harmonium/off-master".into()),
            base_branch: Some("master".into()),
            agent_name: Some("off master".into()),
        };
        resolve_workspace(&repo, &plan, "off master")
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
            mode: "new_branch".into(),
            branch: Some("harmonium/nowhere".into()),
            base_branch: Some("no-such-branch".into()),
            agent_name: Some("nowhere".into()),
        };
        let error = resolve_workspace(&repo, &nowhere, "nowhere")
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
            let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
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
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        for target in [&repo, &base.join("other")] {
            let out = Command::new("git")
                .args(["clone", "--quiet"])
                .arg(&origin)
                .arg(target)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        }

        // No remote branch to compare with is unknowable, not fine.
        assert_eq!(commits_behind_origin(&seed, "main"), None);
        // A fresh clone is level with its origin.
        assert_eq!(commits_behind_origin(&repo, "main"), Some(0));

        // Somebody else pushes.
        let other = base.join("other");
        git_in(&other, &["config", "user.email", "t@t"]);
        git_in(&other, &["config", "user.name", "t"]);
        std::fs::write(other.join("b"), "b").unwrap();
        git_in(&other, &["add", "."]);
        git_in(&other, &["commit", "-m", "second"]);
        git_in(&other, &["push", "--quiet", "origin", "main"]);

        // Unknown until the fetch — which is why it runs before the planner.
        assert_eq!(commits_behind_origin(&repo, "main"), Some(0));
        fetch_origin(&repo).expect("fetching the clone's own origin");
        assert_eq!(commits_behind_origin(&repo, "main"), Some(1));

        let plan = TaskPlan {
            mode: "new_branch".into(),
            branch: Some("harmonium/stale-base".into()),
            base_branch: Some("main".into()),
            agent_name: Some("stale base".into()),
        };
        // `HARMONIUM_DATA_DIR` is deliberately left alone: `worktree_lifecycle`
        // sets it, these tests share a process, and two of them writing one
        // global would be a race. Under `cfg(test)` `data_dir()` already
        // refuses to resolve to a real session, which is all this needs.
        let error = resolve_workspace(&repo, &plan, "stale base")
            .expect_err("a base behind origin must not be branched from")
            .to_string();
        assert!(
            error.contains("1 commit behind `origin/main`"),
            "the message has to say what is behind and by how much: {error}"
        );
        // And nothing was created on the way out.
        assert!(!branch_exists_locally(&repo, "harmonium/stale-base"));

        // Up to date, and the same plan goes through.
        git_in(&repo, &["merge", "--ff-only", "--quiet", "origin/main"]);
        assert_eq!(commits_behind_origin(&repo, "main"), Some(0));
        resolve_workspace(&repo, &plan, "stale base").expect("a level base is fine");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn worktree_lifecycle() {
        let base = std::env::temp_dir().join(format!("harmonium-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        // Put the worktrees this test makes next to everything else it makes,
        // so removing `base` at the end takes them with it. Isolation from a
        // running harmonium doesn't depend on this line — `data_dir()` refuses
        // to resolve to a real session under `cfg(test)` — but the cleanup
        // does. Tests in this module run in one process; only this one touches
        // the env var.
        std::env::set_var("HARMONIUM_DATA_DIR", base.join("data"));

        let run = |args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(&repo).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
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
            mode: "new_branch".into(),
            branch: Some("harmonium/test-task".into()),
            base_branch: Some("main".into()),
            agent_name: Some("test task".into()),
        };
        let ws = resolve_workspace(&repo, &plan, "test task").unwrap();
        assert!(ws.workdir.join("a.txt").exists());
        assert_eq!(ws.branch.as_deref(), Some("harmonium/test-task"));

        // Same branch again: must reuse the same worktree (one per branch).
        let ws2 = resolve_workspace(&repo, &plan, "test task").unwrap();
        assert_eq!(ws.workdir, ws2.workdir);

        // Existing branch.
        let plan = TaskPlan {
            mode: "existing_branch".into(),
            branch: Some("feature/existing".into()),
            base_branch: None,
            agent_name: None,
        };
        let ws3 = resolve_workspace(&repo, &plan, "continue feature").unwrap();
        assert!(ws3.workdir.join("a.txt").exists());
        assert_ne!(ws3.workdir, ws.workdir);

        // A given base: the new branch forks from it, not from main.
        let git_out = |dir: &Path, args: &[&str]| git(dir, args).unwrap().trim().to_string();
        std::fs::write(ws3.workdir.join("feature.txt"), "feature").unwrap();
        git_out(&ws3.workdir, &["add", "."]);
        git_out(&ws3.workdir, &["commit", "-m", "feature work"]);
        let reply = r#"{"mode":"existing_branch","branch":"on-feature","base_branch":"main","agent_name":"on feature"}"#;
        let plan = parse_reply(reply, Some("feature/existing"), "build on the feature").unwrap();
        let ws5 = resolve_workspace(&repo, &plan, "build on the feature").unwrap();
        assert_eq!(ws5.branch.as_deref(), Some("on-feature"));
        assert_eq!(
            git_out(&ws5.workdir, &["rev-parse", "HEAD"]),
            git_out(&repo, &["rev-parse", "feature/existing"])
        );

        // An unknown base is refused by name, and creates nothing.
        let error = base_start_point(&repo, "no-such-base").unwrap_err().to_string();
        assert!(error.contains("`no-such-base`"), "{error}");
        let plan = parse_reply(reply.replace("on-feature", "orphan").as_str(), Some("no-such-base"), "x")
            .unwrap();
        assert!(resolve_workspace(&repo, &plan, "x").is_err());
        assert!(!branch_exists_locally(&repo, "orphan"));

        // Base mode: work directly in the repo.
        let plan = TaskPlan {
            mode: "base".into(),
            branch: None,
            base_branch: None,
            agent_name: Some("quick".into()),
        };
        let ws4 = resolve_workspace(&repo, &plan, "quick").unwrap();
        assert_eq!(ws4.workdir, repo);
        assert!(ws4.branch.is_none());

        // A fresh worktree is clean; any uncommitted work makes it dirty.
        assert!(!is_dirty(&ws.workdir).unwrap());
        std::fs::write(ws.workdir.join("b.txt"), "wip").unwrap();
        assert!(is_dirty(&ws.workdir).unwrap(), "untracked file counts");
        // Removal refuses while it is dirty, so no work can be lost.
        assert!(remove_worktree(&repo, &ws.workdir).is_err());
        std::fs::remove_file(ws.workdir.join("b.txt")).unwrap();
        assert!(!is_dirty(&ws.workdir).unwrap());

        // Clean: the checkout goes, the branch stays.
        remove_worktree(&repo, &ws.workdir).unwrap();
        assert!(!ws.workdir.exists());
        assert!(branch_exists_locally(&repo, "harmonium/test-task"));
        assert!(existing_worktree_for_branch(&repo, "harmonium/test-task").is_none());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn split_command_words() {
        assert_eq!(split_command("claude"), vec!["claude"]);
        assert_eq!(
            split_command("claude-isol --local -- --continue"),
            vec!["claude-isol", "--local", "--", "--continue"]
        );
        assert_eq!(
            split_command(r#"claude-isol -v "/my data:/data" --local"#),
            vec!["claude-isol", "-v", "/my data:/data", "--local"]
        );
        assert_eq!(split_command("  "), Vec::<String>::new());
    }

    fn plan(mode: &str, branch: Option<&str>) -> TaskPlan {
        TaskPlan {
            mode: mode.into(),
            branch: branch.map(str::to_string),
            base_branch: Some("main".into()),
            agent_name: Some("fix login crash".into()),
        }
    }

    #[test]
    fn workspace_mode_auto_changes_nothing() {
        let mut p = plan("base", None);
        apply_workspace_mode(&mut p, WorkspaceMode::Auto, "work on the checkout");
        assert_eq!(p.mode, "base");
        assert_eq!(p.branch, None);
    }

    #[test]
    fn workspace_mode_forces_a_worktree() {
        // The planner wanted the base checkout and named no branch, so one is
        // derived from the name it *did* give.
        let mut p = plan("base", None);
        apply_workspace_mode(&mut p, WorkspaceMode::NewWorktree, "just look around");
        assert_eq!(p.mode, "new_branch");
        assert_eq!(p.branch.as_deref(), Some("harmonium/fix-login-crash"));

        // A branch the planner chose is kept, existing ones included.
        let mut p = plan("existing_branch", Some("feature/login"));
        apply_workspace_mode(&mut p, WorkspaceMode::NewWorktree, "continue the login work");
        assert_eq!(p.mode, "existing_branch");
        assert_eq!(p.branch.as_deref(), Some("feature/login"));

        // No agent name to derive from: fall back to the task text.
        let mut p = TaskPlan {
            mode: "base".into(),
            branch: Some("  ".into()),
            base_branch: None,
            agent_name: None,
        };
        apply_workspace_mode(&mut p, WorkspaceMode::NewWorktree, "Add a Retry Button");
        assert_eq!(p.branch.as_deref(), Some("harmonium/add-a-retry-button"));
    }

    #[test]
    fn workspace_mode_forces_the_repo_root() {
        let mut p = plan("new_branch", Some("harmonium/whatever"));
        apply_workspace_mode(&mut p, WorkspaceMode::RepoRoot, "fix the login crash");
        assert_eq!(p.mode, "base");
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
