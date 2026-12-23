# Harmonium — agent notes

## Build & test

- **Before the first cargo command in a session, check `CARGO_TARGET_DIR` is
  set** (`env | grep CARGO`). If it isn't, **stop and ask the user** for
  `.claude/settings.local.json` — do not build, and do not set the variables
  by hand for one command. That file is personal and gitignored, so a fresh
  worktree does not have it; it must look like this, with `<git root>` the
  directory `git rev-parse --path-format=absolute --git-common-dir` names
  (minus the trailing `/.git`):

  ```json
  {
    "env": {
      "CARGO_HOME": "<git root>/.cargo-home",
      "CARGO_TARGET_DIR": "<git root>/target"
    }
  }
  ```

  Building without it is not a slower build, it is a wasted one: cargo falls
  back to `~/.cargo` and the worktree's own `target/`, both tmpfs, re-downloads
  the registry, recompiles gpui, wgpu and alacritty_terminal from scratch into
  RAM, and throws all of it away when the session ends.
- Those paths are the main checkout's, shared by every worktree, and only
  reachable because the session bind-mounts the git root — see the sandbox
  section. If a build starts recompiling gpui, wgpu and alacritty_terminal from
  scratch, check the mount before anything else. Do **not** "fix" it by
  pointing either variable at `$PWD` — a per-worktree cache re-downloads the
  registry and rebuilds every dependency for no benefit. Two builds at once
  serialize on cargo's target-dir lock (`Blocking waiting for file lock`);
  that's expected. `target/debug/harmonium` is one path shared by all
  checkouts, so it holds whichever build ran last; copy the binary aside if you
  need it to stay yours.
- `cargo test` covers the planner and worktree lifecycle. For visual/UI
  verification use the `headless-gui-testing` skill
  (`.claude/skills/headless-gui-testing/SKILL.md`).
- **Nothing you run for testing may touch `~/.local/share/harmonium`** — a
  harmonium may be running out of it, and a second one there takes its session
  lock, saves over its `state.json` on the way out, and can delete worktrees
  live agents are working in. `cargo test` is safe on its own: under
  `cfg(test)` `data_dir()` refuses to resolve to a real data directory and
  falls back to a per-process temp dir. **Running the binary is not** — always
  start it with `HARMONIUM_DATA_DIR` pointing somewhere disposable.
- **No `Rc<Cell>`/`RefCell` flags in tests** to record that a callback ran or
  a view was notified. Assert on the outcome instead: what is drawn (tag the
  element with `debug_selector` and read `cx.debug_bounds`) or the state an
  entity holds. Only fall back to a cell when the outcome can't be observed
  without adding test-only code to the app.
- When a test needs the real `claude` CLI running inside a terminal (e.g.
  reproducing TUI rendering or selection behaviour), **always pin a cheap
  model**: `claude --model haiku`. The same goes for the planner, which
  already defaults to haiku (`HARMONIUM_PLANNER_MODEL`). Never drive tests
  with the default premium model.
- `HARMONIUM_AGENT_BIN` replaces the agent command entirely, which is the
  easiest way to put a scripted or cheap stand-in in the agent tab.

## Showing agents' files to the user: keep it safe

`show_file` (`src/file_view/mod.rs`) puts something an agent chose in front of
the user, from an app that runs outside every agent's sandbox. **Read the
rules at the top of `src/file_view/mod.rs` before changing it or adding a kind of
file**, and keep to them:

- **Harmonium never opens a path an agent names.** The tool lists the
  argument in `file_params`; `harmonium-mcp`, inside the agent's sandbox,
  reads the file and sends its bytes (`FileArg` in `src/mcp/protocol.rs`).
  Opening it in the app would read past the sandbox with the user's access.
- **The bytes are untrusted** — an agent can send anything over the socket —
  and are checked by content. The name must agree (`.png`, `.pdf`, `.md`, …)
  but can only refuse, never let bytes pass for something they are not.
- **Only inert content is shown**: plain images, PDFs rendered to pixels
  by hayro, and UTF-8 text as Markdown. Nothing that can run code, load other
  files or reach the network (no SVG, HTML; Markdown loads no images, links
  only http(s)/mailto, raw HTML stays text).
- **Nothing that parses a document runs in the app.** A PDF is rendered in a
  `harmonium-pdf` process per tab, under memory and CPU limits
  (`src/file_view/pdf/renderer.rs`): a hostile document must end that
  process, never harmonium and every agent with it. A new kind of file
  needing a parser gets the same treatment. The one exception is Markdown,
  capped at 1 MiB and parsed by the same renderer as every message an agent
  sends (`thread::inert`), so it adds no parser the app did not already run.
- **Size and dimensions are capped** before decoding — per frame only, so
  animated images remain a memory risk (see the module docs).

## Reverting from the review view: the app writes into an agent's worktree

`src/review/revert.rs` is the one place harmonium changes an agent's files on
the user's say-so, so keep to how it works:

- **What is written back comes from a state harmonium already captured**
  (`state::entry`, `diff::content`), never from a git command in the worktree:
  no checkout, no `git apply`, no fetch. A path whose content a state did not
  keep is refused, like a rename, whose two ends are one change over two paths.
- **A change is found in the file as it stands**, by its own lines plus up to
  `CONTEXT` lines around them, not by the line numbers the comparison gives:
  the agent writes while the user reads. Nothing that appears twice, or not at
  all, is touched — the ask says to revert the whole file instead.
- **Reverts are asked about first**, in the bar over the diff, and the agent is
  told afterwards over MCP: it cannot see the file change under it and will
  otherwise re-apply what was taken. An undo puts back only what the revert
  took, and refuses once something else has written to the file.
- The work runs in `AgentReview`'s job queue, so a revert never crosses a
  capture, and every one is followed by a fresh capture: the code shown and the
  code on disk agree again before the view is drawn.

## The repository is public: keep personal data out of it

Everything committed (files, commit messages, author lines, screenshots)
is published with the history. Taking something out afterwards means
rewriting history and force-pushing, which every agent's branch then has
to follow; this was done once already. Catch it before the commit instead:

- **No real machines, clusters, accounts, organisations or people** in code,
  tests, docs or commit messages. Fixtures use made-up names, like the ones
  the tests already use: `ACCOUNT=proj01`, `HOST=gpu01`, presets
  `site base`/`site gpu`, paths like `/repo` and `/work`.
- **No paths from this machine.** Write `$HOME`, `<git root>` or "the main
  checkout", not the home directory, checkout location or worktree directory
  they stand for, and not pasted command output that contains them. The
  sandbox's `/tmp/claude-<uid>` paths in the testing skill and demo scripts
  are fine: they show only a uid.
- **Look at every screenshot or recording before committing it.** It shows
  whatever was on screen: login banners, account and organisation names,
  email addresses, paths with the username. Record a demo project with
  `HARMONIUM_DATA_DIR` under `/tmp`.
- **No secrets, local state or logs**: tokens, `.claude/settings.local.json`,
  `state.json`, log files.
- Before asking for a merge, check what the branch adds with
  `git log -p main..HEAD`, its messages included.

## Merging into main: keep the README current

`README.md` is brief and concise by design, and easy to let drift. On every
merge into `main`, check what the branch changes against it: new or changed
features, keys, settings, environment variables, binaries, cargo features,
packaging, CI and the source layout. Update it in the same merge, or as a
`docs(readme)` commit right after, in the README's terse style: what a user
needs to know, not how it is implemented.

## Sandbox: what is actually mounted

Sessions run inside claude-container-isolation
(github.com/tehrengruber/claude-container-isolation), and only a few host
directories come along. Check with `findmnt` before assuming a path exists:

- **This worktree** — bind-mounted at its real path, so edits here persist.
- **The git root** (the main checkout), mounted by the preset's
  `-v $HARMONIUM_TASK_GIT_ROOT:$HARMONIUM_TASK_GIT_ROOT`. Two things depend
  on it: the shared cargo cache above, and git itself — a worktree's `.git`
  is a *file* pointing into `<git root>/.git/worktrees/…`, so without the
  mount every git command fails with `fatal: not a repository`.
- **`~/.claude`**, `~/.claude.json`, `~/.config/gh`, `~/.gitconfig` — Claude
  Code's own state. Not a scratch space: keep build caches out of it.
- **Everything else under `$HOME` and `/` is tmpfs**: writes go to RAM
  and vanish with the session. Sibling worktrees are not mounted either, so
  the git root is the only place two worktrees can share anything.
- If the git root is missing, don't work around it — no repairing `.git`, no
  private cache. Say so and let the user restart the session with the mount.

## Sandbox: sudo may be impossible — stop and ask

In `--local`
(bubblewrap) mode sudo can never work: bwrap sets no-new-privileges and
uid-maps root away. Symptoms: `sudo: The "no new privileges" flag is set`,
`/etc/sudo.conf is owned by uid 65534`, missing pacman database.

If you hit this and the task needs system packages, **stop and ask the
user** to either restart the session in container mode (without `--local`)
or install the packages host-side. Do not build no-root workarounds
(manual package extraction, prefix installs) — they waste time and clutter
the repo.
