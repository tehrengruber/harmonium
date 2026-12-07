# Harmonium

[![CI](https://github.com/tehrengruber/harmonium/actions/workflows/ci.yml/badge.svg)](https://github.com/tehrengruber/harmonium/actions/workflows/ci.yml)
[![Packages](https://github.com/tehrengruber/harmonium/actions/workflows/packages.yml/badge.svg)](https://github.com/tehrengruber/harmonium/actions/workflows/packages.yml)

A GPUI-based agent orchestrator: a terminal emulator with orchestration UI on
top. Manage projects (git repositories), spawn coding agents (claude-code)
into per-branch git worktrees derived from a plain-language task description,
and interact with each agent through an embedded terminal.

![layout](docs/layout.png)

## How it works

Projects are git repositories. Spawning an agent asks an LLM to turn the task
description into a workspace — an existing branch or PR checked out in a
worktree, a fresh kebab-case branch off the default branch, or the project's
base checkout — and to name the agent (`#<PR number> <summary>` for PR work,
open PRs come from `gh pr list` when available). The preset's command then
runs there in an embedded PTY with the task appended as its last argument.

The **Workspace** row in the spawn dialog decides how much of that is left to
the LLM. *Auto* is the above. *New worktree* always puts the agent on a branch
of its own, keeping the branch name the LLM suggested (or deriving one from
the agent's name when it wanted the base checkout). *Repository root* always
uses the project's own checkout, with no branch or worktree of its own. A
**Base branch** given in the dialog takes that choice away from the LLM too:
the new branch forks from it, and the LLM only names the branch and the
agent. It needs a new worktree, so it is not available with *Repository
root*. **The agent
name is LLM-derived in every mode** — the planner runs regardless, only its
workspace decision is overridden. The dialog opens on *Auto* every time: a
forced workspace applies to the task you are spawning, not to the next one.
The preset, in contrast, is remembered. Picking one fills the dialog's
**Command** and **Env** from it, both editable for this one task — a task that
needs one more mount or one more flag is not a reason to edit the preset
itself — and **Extends** ticks named environments onto the new agent. Picking
a different preset refills Command and Env, since the chips are the choice of
what to start from; clearing Command falls back to the preset's, while
clearing Env means this task wants none of it. A
preset is a named command plus an environment, optionally built on another
preset; the defaults cover plain `claude` plus the sandboxed
[claude-isol](https://github.com/tehrengruber/claude-container-isolation)
variants. If planning fails, the error is shown in the dialog and no agent or
branch is created.

Each agent has its own agent terminal plus any number of shell tabs in the
same workdir. Shell scrollback is written to disk on exit and replayed above
the new prompt on the next start, colors included. Terminals are restored
lazily — nothing spawns until an agent is selected, and its session then
restarts with the preset's command plus `--continue`; a *Resume session*
button restarts it if it exits. Restarting one that is still running asks
first, and that question carries a **Start a new session (no `--continue`)**
box — for a session that comes back wedged, or one whose history is simply
finished with. Nothing is deleted either way; the old session is still on
disk, the new one just doesn't open it.

Worktrees live under `~/.local/share/harmonium/worktrees/<repo>-<hash>/<branch>`
and state in `~/.local/share/harmonium/state.json` — on macOS under
`~/.harmonium/` instead.

**Fetch origin first** is ticked in the spawn dialog by default, so the base
branch is measured against a current remote rather than whenever you last
fetched — without it, a local `main` that is behind cannot even be detected as
behind. If the base branch turns out to have commits `origin` already has,
spawning is **refused** with the count, and nothing is created: a worktree cut
from a stale base is an agent working on code that was replaced, which it
finds out at review time. Update the branch and spawn again. Untick the box to
work offline — a fetch that fails stops the spawn, since measuring against a
stale ref and calling it current would be the thing this is here to prevent.
Harmonium never updates the base branch itself: it may be checked out, and it
may carry commits of your own.

**One task per directory.** Git allows a branch to be checked out in only one
worktree, so a plan naming a branch that another agent already occupies would
drop the new task into that agent's directory; the project's own checkout can
collide the same way when two tasks both want *Repository root*. Spawning is
refused in either case, with the dialog left open and the occupying task
**named**, so you can resume it instead — or, if you meant a second task,
reword this one onto a different branch (when the clash is on a branch) or
pick *New worktree* (when it is on the project's own checkout).

A **filter** above the list narrows it to what matches, as a plain
case-insensitive substring — not a pattern. A project whose *name* matches
brings all of its agents with it; a project that does not match is still shown
when one of its agents does, narrowed to those agents, since an agent with no
project over it cannot be told apart from one in another repository. So
`pattern` against a `some_pattern_bla` project and a `some_project` holding
`some_pattern_agent` shows the first whole and the second with that one agent.
A filter opens whatever it needs to show, and clearing it puts every fold back
as it was; nothing about it is saved.

**Groups** split a project's agents into named runs — work you are only
reviewing, kept apart from work you are doing. *New group* under a project
creates one and opens its name for editing; drag agents onto it (or onto its
header, which drops at the top) to move them in, and click the header to fold
the run away, leaving just the label. **Drag a header** to reorder the runs
themselves; the agents in one come along, since a row belongs to a group by
name and the list is drawn group by group. The `+` on a header spawns straight into
that group. Ungrouped agents stay at the top with no header, so
a project you never group looks exactly as it did before. Deleting a group
(`×`) only dissolves it — its agents return to the ungrouped run.

Removing a **project** (the `×` on its row) is refused while it still has
tasks under it, naming how many — it would otherwise take their terminals and
scrollback with it and leave their worktrees on disk with nothing pointing at
them, skipping the per-task check below. Remove the tasks first; empty groups
don't count.

Removing an agent (the `×` in the sidebar) deletes its worktree too, but only
if that worktree is **clean** — staged, modified or untracked files block the
removal with a message naming the directory, since killing the session and
deleting the checkout has no undo. Ignored files (build output) don't count.
The **branch is kept**, so anything committed there survives and a later task
on the same branch picks up where this one left off. Nothing is deleted for a
base-mode agent (it runs in the project's own checkout), or in the case a
state file from before the rule above still has two agents sharing a worktree.

## Agents working together

Agents can message each other and ask for new agents, through `harmonium-mcp`
run as a Claude Code
[channel](https://code.claude.com/docs/en/channels-reference): it gives the
agent four tools — `list_agents`, `list_projects`, `send_message`,
`spawn_agent` — and puts messages from other agents in front of it, waking it
if it is idle.

The same server gives it `show_file`, which opens a file in a new tab beside
the agent's session, or shows a new version in a tab it opened before. Tabs
are closed with their ×, and not kept across restarts. Only plain images are
shown (PNG, JPEG, GIF, WebP, BMP, told by content, not name; no SVG); anything
else is refused. The file is read by `harmonium-mcp`, inside the agent's
sandbox, so an agent can show only what it could read anyway: harmonium itself
never opens a path an agent gives it.

It is opt-in, and nothing about it is added to a command behind your back. An
agent takes part when it has the **harmonium** environment ticked (offered
next to your own under Extends, and listed with them in Settings →
Environments, exactly as it is applied). That environment only provides
variables, so the preset's command has to use them. The presets a fresh
install starts with do, in their commands where you can see and edit them, and
extend it (and **agent state**, whose arrays they name the same way); a preset
saved before they did is brought up to them the first time harmonium starts,
unless you had changed its command. A command of your own spells it out:

```
claude "${HARMONIUM_MCP_CLAUDE_FLAGS[@]}"
claude-isol … "${HARMONIUM_CLAUDE_ISOL_FLAGS[@]}" -- "${HARMONIUM_MCP_CLAUDE_FLAGS[@]}"
```

Both are **arrays** (see [Values](#values-what-you-write-and-what-the-command-gets)),
so each flag is one argument even where a path in it has a space — name them
exactly as above. A bare `$HARMONIUM_MCP_CLAUDE_FLAGS` is only the first flag.

Its first four variables are harmonium's and read-only; below them you can
add your own. Until you change them, the additions are
`HARMONIUM_CLAUDE_ISOL_FLAGS`, set to
`(-v "$HARMONIUM_CONTROL_DIR:$HARMONIUM_CONTROL_DIR" --socket "$HARMONIUM_MCP_SOCKET")`.
The socket is named on its own because under `claude-isol --vm` the directory
is a virtiofs share, which carries the socket's file but not a connection to
it; `--socket` forwards it into the VM. It needs a `claude-isol` that has
`--socket`. With an older one, take it out, and agents outside a VM still
reach the socket through the mounted directory.

`HARMONIUM_MCP_CLAUDE_FLAGS` holds
`--mcp-config=$HARMONIUM_MCP_CONFIG`,
`--dangerously-load-development-channels=server:harmonium` and
`--allowedTools=mcp__harmonium`. Write them out yourself instead to leave one
out or add your own `--mcp-config=` next to it; keep the `=`, since these
options take any number of values and spaced out would take the task as one
more. `$HARMONIUM_MCP_CONFIG` names the agent's config file, written at each
launch and readable only by you, as it holds the agent's token;
`$HARMONIUM_CONTROL_DIR` is where it and the server live, and
`$HARMONIUM_MCP_SOCKET`, inside it, is the socket the server connects to. An
agent's own Env can override any of them.

The environment was called *collaboration*, and its flags variable
`$HARMONIUM_COLLAB_CLAUDE_FLAGS`; both are renamed wherever they are saved —
ticked on agents and presets, written in commands and environments — the first
time harmonium starts after the rename, which the log says.

- **Nothing happens without you.** The first message from one agent to another
  waits in the sender's **Messages** tab until you allow it; allowing covers
  that direction for a day (Settings → Collaboration). A request for a new
  agent shows the spawn form there, filled in with the asking agent's command
  and environment — change anything, then Spawn or Cancel. A dot on the
  agent's row says something is waiting.
- **A message to a stopped agent starts it**, as selecting it would, and is
  delivered once it is up.
- A message can only go to an agent with the environment; a spawned agent
  starts with the asking agent's command and environments.
- An agent another one asked for shows `↳ <parent>` after its name.
- Channels are a research preview: Claude asks whether to load the development
  channel on every start, and for an agent with the environment harmonium
  answers it. Agents on Bedrock, Vertex
  or a Team/Enterprise plan without channels enabled can't receive messages.
- Built without the `collab` feature (`--no-default-features`), none of this is
  there. The server itself is the `mcp` feature, which `collab` builds on: with
  `mcp` alone an agent with the environment has the server but no tools.

## Keyboard & mouse

Only the parts that aren't obvious from the UI:

- `ctrl-shift-c` / `ctrl-shift-v` copy and paste in a terminal — plain
  `ctrl-c`/`ctrl-v` belong to the program. A copy includes the selected
  parts that are scrolled out of view.
- Dragging past the top or bottom edge auto-scrolls and keeps extending the
  selection, which is how a selection grows beyond one screenful.
- Programs that request mouse tracking (full-screen TUIs like the agent) get
  presses, drags and wheel events and run their own selection and scrolling.
  **Hold shift** to take the mouse back for a terminal-side selection, or to
  keep the wheel on the terminal's scrollback — the xterm/VTE convention. On
  the alternate screen the wheel is otherwise translated to arrow keys, so
  pagers scroll as expected.
- In the task dialog `enter` inserts a newline and `ctrl-enter` spawns.
- `ctrl-shift-t` opens a new shell tab for the selected agent — the `+` in the
  tab bar. It works while a terminal has the keyboard, but not while a dialog
  field does.
- `ctrl-shift-f` searches the visible terminal's scrollback, including the
  part scrolled out of view. `enter` (or *Next*) walks forward, *Previous*
  walks back, `escape` closes. **Match case** overrides the usual smart-case
  behaviour; **Wrap around** (on by default) continues from the other end,
  and with it off the search stops at the last match and says so. The query
  is a literal, not a regex. Each match is *selected*, so it stays visible
  after closing the dialog and `ctrl-shift-c` copies it; searching again
  continues from that selection, so clicking elsewhere resumes from there.
- A warning or error appears in a line under the terminal and stays until
  something replaces it. The `×` at its end puts it away; the message is in
  the **Log** panel either way, so dismissing loses nothing.
- The log panel's text is a field, not a label: drag to select across
  entries and `ctrl-shift-c` copies. A field is one colour throughout, so an
  error reads `12:00:01  error: …` rather than being shown in red.
- `ctrl-q` quits.

## Configuration

Everything else is in the settings dialog and persisted in `state.json`. The
environment variables below still work and **override the persisted setting
for that run**, which is handy for one-off experiments.

| Variable | Setting | Default | Purpose |
| --- | --- | --- | --- |
| `HARMONIUM_PLANNER_CMD` | Planner ▸ Command | `claude -p --model haiku` | Planner command line; the planning prompt is appended as the last argument. Haiku is the default because planning is a tiny classification task — a `claude -p` call boots a full Claude Code session (~15–19K tokens of scaffolding), which costs ~$0.14 on a premium model but ~$0.003 on haiku with a warm prompt cache. |
| `HARMONIUM_PLANNER_MODEL` | Planner ▸ Model | `haiku` | Sets just the planner's `--model`, keeping the default `claude -p` command. A planner command takes precedence: setting both env vars is an error, and in the dialog the model is marked unused while a command is set. |
| – | Planner ▸ Preset | `Default (claude)` | Runs the planner through one of the agent presets, so planning uses the same binary, wrapper and environment as the work — pick the sandboxed preset and planning happens inside the sandbox. Templates are not offered. The preset's command (with anything it extends folded in) gets `-p --model <model>` and the prompt appended, runs in the project directory, and is run by bash like an agent's: there is no task yet, so `HARMONIUM_TASK_GIT_ROOT` and `HARMONIUM_TASK_WORKDIR` are both the project, `HARMONIUM_PROJECT_NAME` is the project as always, and `HARMONIUM_TASK_BRANCH` and `HARMONIUM_TASK_AGENT_ID` are unset. Settings-only; a planner command overrides it. |
| `HARMONIUM_TERMINAL_FONT` | Fonts ▸ Terminal | `DejaVu Sans Mono` | Terminal font family. Applies immediately on save. |
| `HARMONIUM_UI_FONT` | Fonts ▸ UI | `DejaVu Sans` | UI font family. Applies immediately on save. |
| `HARMONIUM_DATA_DIR` | – | `~/.local/share/harmonium`; macOS: `~/.harmonium` | State + worktrees. Env-only: it decides where `state.json` itself lives. |
| `HARMONIUM_AGENT_BIN` | – | – | Replaces the preset command entirely (testing). Env-only. |

### Agent presets

An agent preset is one **Command** and one **Env**, plus two fields about how it
relates to the others — **Extends** and **Template**, both below. Everything
else is appended to the command as further arguments: the task text when spawning, `--continue` when
resuming, and `-p --model <model>` plus the prompt when the preset is used for
planning. There is deliberately no second command line to keep in sync.

A wrapper that needs a separator before the agent's own flags carries it in the
command — which is why the shipped `claude-isol` presets end in `--` (their
shared base does not; see [Preset inheritance](#preset-inheritance)):

```
claude-isol -v $HARMONIUM_TASK_GIT_ROOT:$HARMONIUM_TASK_GIT_ROOT --
```

so spawning runs `claude-isol … -- <task>` and resuming `claude-isol … --
--continue`. The resume flag is fixed at `--continue`; an agent CLI that spells
it differently can't be expressed as a preset today.

### Agents follow their preset

An agent spawned from a preset **follows** it: it holds the preset's name, and
the command and environment are worked out from the preset — its whole
Extends chain included — every time the session starts, resumes or is
restored. Editing a preset reaches every agent following it on its next start.

The spawn form and the agent's edit dialog show such an agent as just that:
the preset and the environments it extends. **Customize** turns it into an
agent with a command and Env of its own, starting from what the preset
resolves to now; from then on no preset edit reaches it. In the edit dialog,
**Use** goes the other way: it drops the agent's own command and Env and makes
it follow the picked preset. Agents spawned before agents followed presets
have a command of their own, and keep running exactly what they stored.

Renaming a preset in Settings takes the agents following it along. Removing
one does not hand them to anything else: they keep its name and **refuse to
start**, saying which preset is missing, until their edit dialog gives them
another — rather than quietly starting with a different command than they
had yesterday.

### Agent preset inheritance

An agent preset can **extend** one other agent preset, picked per preset in
Settings — one, where an environment takes several, because a preset is a
command and there is only one of those to run. It inherits
the parent's environment, and reaches the parent's command as
`$HARMONIUM_PARENT_PRESET_CMD`:

```
claude-code isolated base         claude-isol -v $HARMONIUM_TASK_GIT_ROOT:$HARMONIUM_TASK_GIT_ROOT
  ↳ … container                   $HARMONIUM_PARENT_PRESET_CMD --
  ↳ … bubblewrap                  $HARMONIUM_PARENT_PRESET_CMD --local --
```

so the wrapper and the mount are written once and each sandbox says only what
is its own. The base deliberately stops short of the `--`, which is what lets a
child put flags in front of the separator where `claude-isol` still reads them.

That also makes the base no use on its own — spawning it would hand the task
text to `claude-isol` instead of to claude — so it is marked **Template**.
A template is offered as something to *extend* and nowhere else: it is left out
of the preset picker when spawning and out of the planner's. The flag says
nothing about parents, so a preset can equally extend an ordinary runnable one.

Details worth knowing:

- The parent's command is spliced in **as text, before bash reads the
  command**, so it contributes words rather than one argument with spaces in
  it.
- `$VAR` inside it is expanded afterwards, against the **child's**
  environment. The parent says how to run something; the child can say what it
  runs it on.
- Environment is concatenated, parent first, and evaluated left to right — so
  a child overrides a name its parent set, and can build on one:
  `MODE=$MODE-remote`.
- A chain is flattened at every start of an agent following a preset built on
  it, so editing a parent reaches those agents too; an agent with a command of
  its own got the chain flattened into it once, when it was customized.
- A chain that loops, or names a preset that no longer exists, stops where it
  breaks and says so in the log rather than looping or silently running
  something else.
- Existing installs are untouched: inheritance only shapes the presets seeded
  into a *fresh* `state.json`. Saved flat presets keep working exactly as they
  are.

### Environments

Settings ▸ **Environments** holds named sets of variables, separate from the
agent presets. One can **extend several others** — combining sets is well
defined in a way asking for several *commands* would not be — and an agent can
be given **several of them**, ticked in its edit dialog.

```
cluster   ACCOUNT=proj01  MODE=batch
gpu       extends cluster  GPUS=4
debug     MODE=debug
```

An agent extending `gpu` and `debug` gets `ACCOUNT`, `MODE=batch`, `GPUS`,
then `MODE=debug` — `cluster` comes along once however many paths reach it,
and an environment listed later overrides one listed earlier. Order is the order
**Settings lists them in**, not the order they were ticked, so precedence is
visible in one place. The agent's own Env is applied last and beats all of
them.

Like the preset an agent follows, these are **not copied onto the agent**:
they are re-read on every session start, so fixing a mount here reaches every agent
extending it. That is the point of naming one. A loop or a name nothing
matches is logged and skipped rather than refusing to start the agent.

An **agent preset can extend environments** too, ticked under its
Environments. Picking the preset in the spawn dialog ticks them there, where
this one task can still change them; a preset that extends another adds its own
to its parent's. The planner gets them as well, except those harmonium
provides — the planner is no agent. Settings → Planner ▸ Environments ticks
more for the planner alone, those harmonium provides included; from one of
those it gets everything but the variables an extension marks as one
agent's, which set up that agent's session. A command used where a variable may be missing says
what it stands for then, the way bash does: `${NAME:-}` is nothing where
`NAME` is not set. An array needs no such care: `"${HARMONIUM_MCP_CLAUDE_FLAGS[@]}"`
is no arguments at all where it is not set, as for the planner. Env values
understand the same `${NAME:-default}` and `${NAME-default}`.

### An agent preset's own Env

An agent preset has an **Env** list, edited one variable to a line: a name, and a
value that wraps rather than scrolling sideways. `+` under the last one adds
another, `×` removes one after asking.

```
CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN   1
CLAUDE_CONFIG_DIR                      $HARMONIUM_TASK_WORKDIR/.claude    [x] Expand
```

Each variable has an **Expand** box. Unticked — the default for a new one —
the value is given to the process exactly as typed. Ticked, bash evaluates
it; see [Values](#values-what-you-write-and-what-the-command-gets).

In `state.json` it is the list of assignments it is, in order:
`[{"name": "CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN", "value": "1", "expand": false}]` — a list
rather than an object keyed by name, because a name may appear twice and mean
two assignments, the second reading the first. Whitespace around a value is
dropped. An object keyed by name, which harmonium wrote before, still reads.
There is no text form of an environment: each variable is its own pair of
fields, so a value is exactly what you typed into it, spaces and quotes and
all.

Those variables reach **every** process harmonium starts for an agent spawned
from that preset — the agent session, each resume, and the agent's shell tabs.
Values may reference the task variables below (and harmonium's own
environment), and an entry may reference one assigned earlier in the same
field. Like the command, it is read from the preset at every start of an agent
following it, so editing it reaches those agents; one with a command of its
own has an Env of its own too.

Where a preset extends another, or an agent extends environments, the
environments are **not merged**: they stay as they are, in the order they
apply, and a start resolves them one after another — environment by
environment, variable by variable, each value evaluated by bash with
everything resolved before it. So a later variable of a name already set
simply comes later, and may read the earlier value because bash has it:
`PATH=$PATH:/x` adds to the inherited one — in one environment or across
several, which resolve identically because nothing distinguishes them. The
process is given the lot, so the last value under a name is the one it sees. This is the only place values
are resolved and the only place environments are brought together; nothing
substitutes a value into a reference by hand.

One consequence worth knowing: a value is resolved **where it is written**.
An environment that builds flags out of its own variables — `FLAGS=--file=$FILE`
— carries the `$FILE` of that moment, so overriding `FILE` later changes what
names it later (the command, a setup script) and not what was already
resolved. Where that matters, override the flags themselves, or have the
command name both.

### Values: what you write and what the command gets

An expanded value is the **right-hand side of a bash assignment**: harmonium
runs `NAME=<what you typed>` with bash, the variables before it in scope, and
takes what bash assigned. Quoting, `$NAME`, `${NAME:-default}`, `$(…)` and
arrays are bash's own — harmonium neither escapes nor parses any of it. With
`HOME=/home/u` and `ROOT=/repo`:

| Value typed | Becomes | Why |
| --- | --- | --- |
| `sandbox` | `sandbox` | |
| `$HOME/.claude` | `/home/u/.claude` | |
| `"hello there"` | `hello there` | spaces need quotes |
| `hello there` | **error**: `there: command not found` | an unquoted space ends the assignment; bash runs the rest as a command |
| `"-v $ROOT:$ROOT"` | `-v /repo:/repo` | double quotes: one string, `$` expanded |
| `'$1 and \$2'` | `$1 and \$2` | single quotes: nothing expanded |
| `\$1` | `$1` | a backslash keeps a `$` a `$` |
| `$MODE-remote` | `sandbox-remote` | extends a `MODE` set earlier in the chain |
| `"$(pass show anthropic)"` | the password | quoted, the output is kept exactly |
| `(-v "$ROOT:$ROOT" -e 'CARGO_*')` | array: `-v` · `/repo:/repo` · `-e` · `CARGO_*` | parentheses make an array; quotes group and are removed |
| `(-v '/a b:/w')` | array: `-v` · `/a b:/w` | an element may hold a space |
| `("${FLAGS[@]}" --x)` | `FLAGS`'s elements, then `--x` | extends an array set earlier |
| `()` | empty array | |

A **literal** value (Expand unticked) never goes through bash: `$1`, `\$1`,
`'quotes'` and `$(…)` are characters in it.

**How the command names a value decides how many arguments it is.** The
command is bash's too, and bash never re-reads quotes inside a value — they
were dealt with when the value was assigned:

| The command writes | `GREETING="hello there"` | `FLAGS=(-v '/a b:/w')` |
| --- | --- | --- |
| `"$GREETING"` | `hello there` — one argument | |
| `$GREETING` | `hello` · `there` — split on spaces | |
| `"${FLAGS[@]}"` | | `-v` · `/a b:/w` — one argument per element |
| `${FLAGS[@]}` | | `-v` · `/a` · `b:/w` — elements split again |
| `$FLAGS` | | `-v` — only the first element |

So: quote a text value where it should stay whole, leave it bare where its
words are separate arguments, and use an array, named as `"${NAME[@]}"`,
for a list of arguments any of which may contain a space. Globbing is off
everywhere, so an unquoted `*` stays a `*`.

**Arrays belong to the command.** A process environment holds strings, so an
array reaches the agent's command — harmonium declares it ahead of the
command, in bash's own `declare -a` form — and later values, but not the
agent's own environment, its shell tabs or setup scripts; bash does not
export arrays either. Since it is part of the command line, an array is also
visible to `ps`, where an environment is not: keep secrets in text values.

**A value that fails** — a syntax error, an unset name (`-u`), a `$(…)` that
fails or runs longer than a minute — is logged and left out, and "Show
resolved" shows bash's error in red under it. The command naming it then
stops on the unset name, rather than running with a guess.

Values saved before the Expand box existed were read like the inside of a
double-quoted string. Where wrapping one in `"…"` means the same thing — it
has whitespace in it and no `"`, `\` or `` ` `` — it is wrapped when it is
read; any other is kept as it was, and shows in red if it no longer works.

A preset *command* may also start with `KEY=value` words, as in a shell:

```
CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN=1 claude
```

The difference is reach — a prefix applies only to the process that command
starts, so it never reaches the shell tabs or the planner — and precedence: a
prefix wins over an Env entry of the same name,
which in turn wins over a task variable.

That first variable is worth knowing about: the claude CLI normally runs on the
*alternate screen*, where the transcript belongs to the program, which drives
scrolling and selection through mouse reporting (works out of the box). Set
the variable to have the agent render inline instead, so its output lands in
the terminal's own scrollback and behaves like any other output — at the cost
of claude's own scrollback UI. `CLAUDE_CODE_DISABLE_MOUSE=1` similarly hands
the mouse back to the terminal.

### Task variables

Every process harmonium starts for an agent — the agent session, each resume,
and the agent's shell tabs — is given the task's own environment:

| Variable | Value |
| --- | --- |
| `HARMONIUM_PROJECT_NAME` | The owning project's name as it reads in the sidebar — the repository directory's name unless the project has been renamed. Not `HARMONIUM_TASK_`: it belongs to the project, not to any one task, and is set while planning too. |
| `HARMONIUM_TASK_GIT_ROOT` | The owning project's path, i.e. the **main repository**. |
| `HARMONIUM_TASK_WORKDIR` | Where the agent runs: its worktree, or the project path in base mode. |
| `HARMONIUM_TASK_AGENT_ID` | The agent's id, stable for as long as the agent exists — what to name a per-agent resource after. **Unset** while planning, since there is no agent yet. |
| `HARMONIUM_TASK_BRANCH` | The agent's branch. **Unset** (not empty) when the agent works on whatever the base checkout has out. |

Preset commands may reference them as `$VAR` or `${VAR}`. A command is run
by bash, as `bash -euf -c '<command> "$@"' bash <task>`. This is what a
sandbox preset needs: a
worktree's `.git` is a *file* pointing into the main repository's
`.git/worktrees/`, so a container that mounts only the workdir has no working
git. Mount the main repository at its own path, which is where that file
points:

```
claude-isol -v $HARMONIUM_TASK_GIT_ROOT:$HARMONIUM_TASK_GIT_ROOT
claude-isol -v $HARMONIUM_TASK_GIT_ROOT:$HARMONIUM_TASK_GIT_ROOT -- --continue
```

Both shipped `claude-isol` presets (container and `--local` bubblewrap) do
this out of the box, inheriting the mount from a shared base (see [Preset
inheritance](#preset-inheritance)); `-v` is repeatable and must come before
the `--`, since everything after it goes to claude. They are only created when `claude-isol`
is on `PATH`, and only for a fresh `state.json` — an existing install keeps
its saved presets, so add the mount (or the presets themselves, if you
installed `claude-isol` afterwards) by hand in Settings ▸ Presets.

Details worth knowing:

- A command is bash's, with nothing rewritten on the way: quoting, `$(…)`,
  `${NAME:-default}` and leading `KEY=value` words mean exactly what they
  mean in a shell. File name patterns are off (`-f`), so an unquoted value
  splits into words without a `*` in it reaching the filesystem.
- A value is bash's too, resolved where it is **defined** — see
  [Values](#values-what-you-write-and-what-the-command-gets) for what that
  means for quoting and arrays.
- A variable nobody set is an **error naming it** (`-u`), not nothing: a
  mistyped `$HARMONIUM_TASK_GITROOT` stops the start instead of quietly
  producing `-v :/repo`. Where nothing is fine, say so: `${NAME:-}`.
- Expansion in Env values looks at the task variables first, then the
  preset's own Env entries, then harmonium's environment — so `$HOME` and
  friends work too, and a command can reuse a value defined once in Env.
- **`$(command)` in an Env value is run by bash** and replaced with what it
  printed, trailing newlines dropped, with the variables resolved so far as
  its environment — so a substitution can use an entry above it. It does not
  run in the agent's workdir; say where: `$(git -C "$HARMONIUM_TASK_WORKDIR"
  rev-parse --abbrev-ref HEAD)`. It runs on the thread drawing the window, so
  one that takes longer than a minute is stopped and the value fails. In a
  command, `$(…)` is bash's own, with no time limit.
- **What a command prints is inserted verbatim.** A `$` in its output is a
  character the command produced, not something to expand again — which is
  what makes `$(secret-tool lookup …)` safe for a secret containing `$`. The
  text *around* a substitution is expanded as usual.
- **The raw text is what gets stored.** An Env — a preset's, or an agent's
  own — is kept as written, `$(…)` and all, and re-runs it at every start — so a secret
  fetched this way is never written to `state.json`. It does reach the
  environment of the agent and its shell tabs, where anything running as you
  can read it from `/proc`.
- **"Show resolved" runs the substitutions and shows what they returned.**
  The panel in the agent dialog shows the script bash is started with, the
  arguments the command expands to, and every variable as written with what
  it came to below it — each element of an array on its own line, and bash's
  error in red where it failed. It resolves the launch the same way starting
  it does, so a `$(secret-tool lookup …)` runs when the panel opens — prompting
  if your keyring is locked — and the secret it fetched is then on screen in
  plain text until the panel is closed. Nothing is written to disk, and the
  setup scripts are listed rather than run, but a resolved Env is as
  sensitive as the values in it: do not open it while sharing a screen or
  recording, and remember a screenshot keeps what the panel only displays.
- Expansion happens per spawn against current values, so `state.json` keeps
  the unexpanded command and stays portable.
- A `KEY=value` prefix wins over a preset Env entry, which wins over a task
  variable of the same name, e.g. `HARMONIUM_TASK_GIT_ROOT=/elsewhere
  claude-isol …`. The winner is also what a `$VAR` elsewhere expands to: the
  last assignment of a name is the value, whether it is read by the program or
  by the next Env entry along.

## Building

```bash
cargo build --release
```

Needs Rust 1.100 or newer (gpui uses `std::mem::DropGuard`), and the usual GPUI Linux dependencies (Wayland/X11 headers, fontconfig,
freetype, libxkbcommon, Vulkan loader). GPUI is `gpui-pre` from crates.io,
pinned to exactly the release [gpui-component](https://github.com/longbridge/gpui-component)
(the widget library the dialogs and text fields are built from) depends on, so
both resolve to one gpui; any other version would pull in a second,
incompatible copy. Its platform layer comes as `gpui-pre-platform`, pinned the
same way.
The exact Debian/Ubuntu package list lives in
`.github/actions/linux-build-deps/action.yml`; the Arch list is in
`packaging/arch/PKGBUILD` (and in the headless-testing skill).

`harmonium plan <repo> <task…>` prints the derived plan without starting the UI
(debugging helper).

## Testing

- `cargo test` — planner JSON parsing and the full worktree lifecycle
  (create / reuse-per-branch / existing branch / base mode) against a
  scratch git repository.
- Headless UI testing (screenshots + synthetic input under a headless
  Wayland compositor): see `.claude/skills/headless-gui-testing/SKILL.md`.
  `tools/wlpoint` is the pointer-injection helper used there.

## CI

| Workflow | Trigger | What it does |
| --- | --- | --- |
| `.github/workflows/ci.yml` | push to `main`, every PR | debug build of all targets, `cargo test` (also without the `collab` feature), release build (uploaded as an artifact); a second, advisory job runs clippy and prints the rustfmt diff |
| `.github/workflows/packages.yml` | push to `main`, `v*` tags, packaging-related PRs, manual | builds the Ubuntu `.deb`, the Arch package and the universal macOS app, install-tests the Linux ones, and on a tag attaches all three to the GitHub release |
| `.github/workflows/smoke.yml` | manual, weekly | starts the real binary under headless sway with a software Vulkan renderer and asserts the window painted; uploads the screenshot |

Clippy is advisory (`continue-on-error`) because the tree still carries a few
pre-existing lint warnings — clear them and the job can be made blocking with
`-- -D warnings`. `cargo fmt --check` is intentionally not a gate: the source
is hand-wrapped at ~80 columns, which rustfmt's defaults disagree with.

## Packaging

- **Ubuntu/Debian** — [`cargo-deb`](https://github.com/kornelski/cargo-deb),
  configured under `[package.metadata.deb]` in `Cargo.toml`:

  ```bash
  cargo install cargo-deb
  cargo deb --output dist/
  ```

  Library dependencies are derived from the binary; `libwayland-client0`,
  `libvulkan1` and `git` are declared explicitly because GPUI dlopens the
  first two and the planner shells out to the third.

- **Arch Linux** — `packaging/arch/PKGBUILD`, which builds this checkout
  directly and runs `cargo test` in its `check()`:

  ```bash
  (cd packaging/arch && makepkg -sf)
  ```

  Nothing has to be committed or packed up first: the working tree is what
  gets built. Cargo's output and registry cache stay inside makepkg's
  `$srcdir`, so every run compiles the dependencies afresh — export
  `CARGO_TARGET_DIR` (and `CARGO_HOME`) beforehand to reuse the ones you
  already have.

- **macOS** — `packaging/macos/bundle.sh dist` builds a universal
  `Harmonium.app` and `harmonium-<version>-macos-universal.zip` (needs
  `rustup target add aarch64-apple-darwin x86_64-apple-darwin`).

  To install, unzip it into `/Applications`, run
  `xattr -dr com.apple.quarantine /Applications/Harmonium.app` (it is signed
  ad hoc only), and `brew install bash`, since harmonium needs bash 4.4 or
  newer.

The Linux packages install `/usr/bin/harmonium` plus
`packaging/harmonium.desktop`. Tagging `vX.Y.Z` builds all three and uploads
them to the matching GitHub release.

## Architecture

```
src/
  main.rs          entry point, window setup, `plan` subcommand
  workspace/       root view: agent lifecycle, dialogs opened and answered
    sidebar.rs     projects, groups and agents; filter; drag and drop
    main_pane.rs   tab bar, terminal, status line
    log_panel.rs   the log under the terminal
  dialogs.rs       the modal views
  launch.rs        an agent's start: task variables, the environment
                   resolved by bash, setup scripts, argv
  shell.rs         running bash; shell_syntax.rs reads it without running
  extension.rs     the only way an extension reaches harmonium
  agent_state.rs   what each agent's claude is doing, from its hooks
                   (an extension)
  mcp/             the channel into each agent's claude: socket, tokens,
                   delivery, the tools others register (an extension)
  collab/          agents messaging and spawning agents (built on mcp)
  bin/harmonium-mcp/  the channel server each agent's claude runs; serves
                   whatever tools the app offers
  state.rs         Project/Agent records + JSON persistence
  planner.rs       LLM task planning
  git.rs           branches and worktrees
  theme.rs         colors & fonts (also points gpui-component's theme at
                   our light/dark mode)
  terminal/
    mod.rs         alacritty_terminal PTY wrapper (GPUI entity), key encoding,
                   ANSI color resolution
    element.rs     custom GPUI element painting the grid + cursor
    view.rs        focusable view routing keys/scroll to the PTY
```

Known limitations (v1): the agent description is stored but not editable in
the UI (only the name is).
