# Harmonium

[![CI](https://github.com/tehrengruber/harmonium/actions/workflows/ci.yml/badge.svg)](https://github.com/tehrengruber/harmonium/actions/workflows/ci.yml)
[![Packages](https://github.com/tehrengruber/harmonium/actions/workflows/packages.yml/badge.svg)](https://github.com/tehrengruber/harmonium/actions/workflows/packages.yml)

A terminal emulator for running coding agents side by side. Add git
repositories as projects, describe a task, and harmonium starts an agent
(Claude Code, opencode, pi, or any CLI) in a worktree of its own, in an
embedded terminal. Runs on Linux and macOS.

<!-- demo-video -->
https://github.com/user-attachments/assets/8665b3b6-a321-4add-9b84-bd041c2e77e3
<!-- /demo-video -->

*A task from start to approval, with a scripted stand-in agent;
[storyboard and how to re-record](docs/demo/README.md).*

## Spawning agents

An LLM (the *planner*, haiku by default) turns the task into a workspace and
a name: an existing branch or PR in a worktree, a new branch off the default
branch, or the project's own checkout. The spawn dialog can force the choice
(**Workspace**: Auto / New worktree / Repository root) and a **Base branch**.
`+` on a project, or `ctrl-shift-n`, opens the task form as a draft in the
sidebar.

- **Fetch first** (on by default) fetches a remote — `origin` unless you
  pick another — and refuses to branch from a base that is behind it;
  **Ignore** on that error branches from it anyway. **Fast-forward base
  branch** (off by default) fast-forwards it instead, its checkout too.
  A remote base like `origin/main` is used as fetched, unchecked.
- **One task per directory**: a branch or checkout another agent already
  uses is refused, naming that agent.
- The view switches to the new agent only if its task form is still on
  screen when planning finishes.
- Removing an agent deletes its worktree only if it is clean; the branch is
  kept. A project can only be removed once it has no agents.
- Agents' worktrees are locked (`git worktree lock`), so a `git worktree
  prune` or `git gc` in a sandbox that can't see them leaves them alone.

Each agent has its terminal plus any number of shell tabs (draggable, and
split side by side from a tab's right-click menu) in its workdir. Sessions
restart lazily when selected, resuming the previous one.

Worktrees and `state.json` live in `~/.local/share/harmonium` (macOS:
`~/.harmonium`).

## Sidebar

- **Filter** narrows projects and agents by substring. `ctrl-shift-p` jumps
  there; `tab`/`shift-tab` move through matches, `enter` opens, `escape` clears.
- **Groups** split a project's agents; drag agents and group headers.
- A dot marks an agent with something waiting: a message, a new image.
- Optionally (Settings → General), a project moves to the top when one of its
  agents finishes a turn.

## Agents working together

With the **harmonium** environment ticked, an agent's Claude Code gets
`harmonium-mcp` as a [channel](https://code.claude.com/docs/en/channels-reference)
and these tools:

| Tools | |
| --- | --- |
| `list_agents`, `list_projects`, `send_message`, `spawn_agent` | message other agents and ask for new ones; a message an agent may not send yet, and every spawn, waits for you to allow it in the **Messages** tab |
| `close_after_merge` | an agent closes itself once git shows its branch merged into another agent's checkout (and no PR is open) |
| `show_file` | opens an image (PNG, JPEG, GIF, WebP, BMP), a PDF or Markdown in a tab beside the agent; Markdown is selectable, for drafts the user is to answer, and editable beside a live preview (Edit, Save or cmd/ctrl-S, Reload; a ● before the name marks unsaved edits, and closing asks to save them); a PDF, Markdown or text tab searches with `ctrl-f` |
| `get_review`, `review_*`, `reply_to_thread`, `resolve_thread` | read your review of its changes and answer in its threads |

**Messaging** in the task form and the agent dialog lets an agent message
chosen projects, groups or agents without asking (`→`), be messaged by them
(`←`), or both (`⇄`), for one message each way or for a time (a
project's: Settings → Collaboration, unless changed); each way lasts on its
own. Each link is kept once: both agents' forms show it, and either can
change it. **Allow** on a message sets the same, both ways for one message
unless picked otherwise; it keeps the way back where that allows more.

claude gets messages and review comments over a development channel.
opencode and pi show no channel: opencode's `messages` plugin and pi's
`harmonium.js` extension hand each one to the session and confirm it, and
`harmonium-mcp` runs `--tools-only` there. pi shows a message as one line,
`ctrl+o` all of it.

A file open in a tab (`show_file`, or **Open** in the review) follows the
disk: the agent's `harmonium-mcp` watches it, and a change shows at once, or,
with unsaved edits, as a choice between yours and the file's. Files you
have unsaved edits of are named to claude and pi at the start of every turn
(`harmonium-mcp --unsaved-notice`), so they ask you to save before working on
them. Before claude's Edit/Write/MultiEdit/NotebookEdit or pi's edit/write
change such a file, a hook (`harmonium-mcp --before-edit`) asks you in its
tab: **Save mine first**, **Let it edit** or **Stop it**. opencode has no such
hooks, and a shell command writing the file asks nothing either: the watch
catches both. With harmonium unreachable, the edit goes ahead.

Every tab with text can be searched: `ctrl-f` in it, or **Find** in its
header, or `ctrl-shift-f` from anywhere, which searches what is on screen — a
terminal's scrollback, a review's diff, a file's words. Markdown's preview and
a PDF's pages highlight every match and step through them (`enter`,
`shift-enter`); a code editor searches its own buffer. An editing Markdown tab
has one bar for its two panes, aimed at the pane your keyboard is in: `ctrl-f`
moves it, and the bar's **in the text** button picks the other.

Messages and review threads render Markdown, including LaTeX math (`$…$`,
`$$…$$`), typeset in a separate, resource-limited `harmonium-math` process.

Safety: `show_file` contents are read inside the agent's sandbox and sent as
bytes, checked by content, which must match the file name; harmonium never
opens a path an agent names. PDFs are rendered in a separate, resource-limited
`harmonium-pdf` process per tab, which also reads out and searches their text:
no string from a PDF reaches the app, only the box of each match. Opening a
file from the review, saving an
edited one and watching it go through the agent's `harmonium-mcp` too; a
save only replaces the content the edit started from, so a file changed
meanwhile is not overwritten without asking.

Nothing is added to a command behind your back: the presets name what they
use in their commands, and your own presets do the same. Each agent adds
what it needs to the `harmonium` and `agent state` environments: claude its
flags as arrays and a setup that adds its hooks, opencode a setup that adds
to its config (both setups need `jq`). Ticking an environment turns that
feature on. claude's presets make a new settings file for the hooks at each
start; opencode's preset points at its plugins, installed with harmonium
under `share/harmonium/opencode`. pi's preset loads its extensions with
`-e` from `share/harmonium/pi`; each acts only when its environment is
ticked.

```
claude "${HARMONIUM_MCP_CLAUDE_FLAGS[@]}" ${HARMONIUM_CLAUDE_SETTINGS:+--settings="$HARMONIUM_CLAUDE_SETTINGS"}
claude-isol … "${HARMONIUM_MCP_CLAUDE_ISOL_FLAGS[@]}" "${HARMONIUM_AGENT_STATE_CLAUDE_ISOL_FLAGS[@]}" -- …
```

Under claude-isol each agent gets only its own files: a read-only share of
the control directory holding its config, `harmonium-mcp` and the socket
(brought in with `--socket`, so it works under `--vm` too), and a writable
directory for its state file. To add claude-isol flags of your own, extend
an array in that environment's additions with **Expand** ticked:
`("${HARMONIUM_MCP_CLAUDE_ISOL_FLAGS[@]}" --tmpfs-on-disk)`. Unticked, that is
one argument of text, not two.

claude-isol's notification daemon can stay quiet while harmonium, which
already shows every session, has focus: harmonium's window is
`harmonium` (Wayland app_id, and both X11 WM_CLASS strings), so pass
`--quiet-when '^harmonium$'`.

## Review

The **Review** tab of an agent shows its diff against its base (split or
unified, files collapsible); the arrows on a fold show more lines around a
change, **Expand** in a file's title all of it. **From** picks what it is
compared from: the PR base (only with a pull request; here or on origin,
whichever the branch is more up to date with), the default branch, the
upstream, `HEAD`, a past review, or any branch or typed ref. Without a pull
request, the default branch is the base. A branch's merge icon compares
from the latest commit it shares with the agent's branch instead of its
tip; it is on by default for the PR base and the default branch. Select
lines to comment, optionally with a suggested change; `ctrl-enter` adds a
comment to the review, `ctrl-shift-enter` sends it now. Drag to mark code
and `cmd-c` (Linux and Windows `ctrl-c`) copies it, from anywhere in the
tab; dragging a line number marks whole lines. `↺` beside a change, or
**Revert** in a file's title, puts the base's code back in the agent's
worktree after asking, and offers **Undo**; the agent is told either way.
A rename is not offered, nor a path one side kept no copy of. `ctrl-f` (or
**Find**) searches the whole diff, **Find** in a file's title just that
file. **Open** in a file's title opens the agent's file in a tab to edit:
code highlighted, Markdown beside a live preview (`ctrl-f` finds in it);
images and PDFs in their viewers, a PDF searchable with `ctrl-f` too, anything
else not text is refused with
why. Send the review as *approve*, *request changes* or *comment*.
Threads, past reviews and outdated comments are listed under Conversation,
whose field (`ctrl-f`) finds text in its messages, unfolding a thread to
show a match. Its file sidebar, filtered apart from the diff's, narrows the
threads to a file; a file title's *N unresolved threads* opens it filtered
to that file. A thread's location, unless outdated, goes back to its lines
in the diff; after a reply in the diff, Conversation next opens with that
thread's end at the bottom. A thread's *N new* shows the agent's new
messages from the oldest, with what came before above, and marks them seen.
Threads and messages can be deleted; they stay in a folded **Deleted**
section, hidden from the agent, until restored.

## Presets and environments

A **preset** is a command plus an Env. Harmonium appends the task, the resume
flag, or one-shot flags plus a model when planning; how the CLI spells these
is set per preset (Prompt / Resume / One-shot / Model Arg, Planner Model), so
non-Claude CLIs work. Shipped presets: `claude-code`, the sandboxed
[claude-isol](https://github.com/tehrengruber/claude-container-isolation)
variants, `opencode` and `pi` (each when installed). Settings → **Add default
presets** adds the ones missing from your list.

- A preset can **extend** one other; the parent's command is
  `$HARMONIUM_PARENT_PRESET_CMD`, its Env comes first. A **Template** only
  serves as a parent.
- **Environments** are named variable sets; they can extend several others,
  and agents and presets can tick several. Later ones win; the agent's own
  Env wins over all. Drag to reorder.
- Agents **follow** their preset: edits reach them on next start.
  **Customize** detaches an agent; picking a preset, once confirmed,
  attaches it again.
- Settings → **Spawn with** picks the preset the dialog opens on (default:
  the one last used in that project). One marked **Never preselect** —
  say, one that may be unsafe — is never opened on; it runs only when
  picked.

### Values

Commands run as `bash -euf -c '<command> "$@"' bash <task>`. An Env value
with **Expand** ticked is the right-hand side of a bash assignment (`$VAR`,
`"$(cmd)"`, arrays like `(-v "$A:$A")`); unticked, it is literal. Unset
variables are errors; write `${NAME:-}` where empty is fine. Quote text
values in commands, and name arrays as `"${NAME[@]}"`. **Show resolved** in
the agent dialog displays the final command and environment, running any
`$(…)`, so secrets fetched that way appear on screen.

### Task variables

| Variable | Value |
| --- | --- |
| `HARMONIUM_PROJECT_NAME` | project name as in the sidebar |
| `HARMONIUM_TASK_GIT_ROOT` | the main repository |
| `HARMONIUM_TASK_WORKDIR` | the agent's worktree (or the repository) |
| `HARMONIUM_TASK_AGENT_ID` | stable agent id; unset while planning |
| `HARMONIUM_TASK_BRANCH` | the agent's branch; unset in the base checkout |

A sandbox must mount `$HARMONIUM_TASK_GIT_ROOT` at its own path: a
worktree's `.git` points into it.

## Keyboard

On macOS, `cmd` replaces `ctrl-shift` and `ctrl`.

| Key | |
| --- | --- |
| `ctrl-shift-c` / `ctrl-shift-v` | copy / paste in a terminal |
| `cmd-c` / `ctrl-c` | copy what is marked in a review's diff, from anywhere in the tab |
| `ctrl-shift-n` | new task in the current project |
| `ctrl-shift-t` | new shell tab |
| `ctrl-shift-f` | search what is on screen: a terminal's scrollback, a review's diff or conversation, a file's text |
| `ctrl-shift-p` | sidebar filter |
| `pageup` / `pagedown` | page through the tab on screen (a terminal's program gets them) |
| `shift-pageup` / `shift-pagedown` | page through a terminal's scrollback |
| `ctrl-enter` | submit a form (spawn, save); `enter` never does |
| `tab` / `enter`, `space` | move between / press buttons; a confirmation opens on its confirm button |
| `escape` | leave Settings without saving |
| `shift` + mouse | select or scroll in a terminal whose program grabs the mouse |
| `ctrl-q` | quit |

## Configuration

Everything is in Settings. These environment variables override it for one
run:

| Variable | Default |
| --- | --- |
| `HARMONIUM_PLANNER_CMD` | `claude -p --model haiku` |
| `HARMONIUM_PLANNER_MODEL` | `haiku` |
| `HARMONIUM_TERMINAL_FONT` | DejaVu Sans Mono; macOS: Menlo |
| `HARMONIUM_UI_FONT` | DejaVu Sans; macOS: system font |
| `HARMONIUM_DATA_DIR` | see above (env only) |
| `HARMONIUM_AGENT_BIN` | replaces the agent command (testing, env only) |

## Building and testing

```bash
cargo build --release --bins   # harmonium and its harmonium-{mcp,pdf,math}
cargo test
cargo test --no-default-features   # without the extensions
```

Needs Rust 1.100+ and GPUI's Linux dependencies (list in
`.github/actions/linux-build-deps/action.yml`). Default features:
`collab`, `review`, `file-view` (all on `mcp`), `agent-state`, `math`,
and the agents `claude` (also what an empty command runs), `opencode` and
`pi` (`src/agents/`); they reach the core only through `src/extension.rs`
and, for the agents, `state::Agent`. Headless UI testing:
`.claude/skills/headless-gui-testing/SKILL.md`. `harmonium plan <repo>
<task…>` prints a plan without the UI.

CI (`ci.yml`) builds, tests with and without extensions, checks dependency
licenses against `deny.toml` (`cargo deny check licenses sources`), and runs
clippy (advisory). `packages.yml` builds the packages below, attaches them to `v*`
releases and, on every push to `main`, replaces the `nightly` release.
`smoke.yml` starts the app under headless sway weekly, and `cache-prune.yml`
deletes build caches a newer one on `main` has replaced.

## Packaging

Each package ships `LICENSE` and the notices of everything compiled in,
which `packaging/third-party-licenses.sh` collects with cargo-about.

- **Debian/Ubuntu**: `packaging/third-party-licenses.sh && cargo deb`
  (config in `Cargo.toml`).
- **Arch**: `(cd packaging/arch && makepkg -sf)`, builds the working tree.
- **macOS**: `packaging/macos/bundle.sh dist` makes a universal
  `Harmonium.app`. It is signed ad hoc: `xattr -dr com.apple.quarantine
  /Applications/Harmonium.app`. Needs `brew install bash` (bash 4.4+).

## License

MIT, see `LICENSE`.

## Source layout

```
src/
  main.rs         entry point, window
  workspace/      root view: sidebar, tab bars, log panel
  dialogs.rs      spawn, agent and settings dialogs
  launch.rs       an agent's start: variables, environment, argv
  shell.rs        running bash; shell_syntax.rs reads it
  state.rs        persisted state
  planner.rs      LLM task planning
  git.rs          branches and worktrees
  terminal/       alacritty_terminal PTY and its rendering
  platform/       per-OS code (Linux, macOS)
  extension.rs    the only way extensions reach the core
  mcp/            the channel into each agent (extension)
  collab/         messaging and spawning (on mcp)
  review/         diff review (on mcp)
  file_view/      show_file and Open: images, PDFs, text and its editor (on mcp)
  math/           LaTeX math in Markdown
  agent_state.rs  what each agent is doing, from its hooks
  bin/            harmonium-mcp, harmonium-pdf, harmonium-math
```
