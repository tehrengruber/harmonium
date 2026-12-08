# The README demo

The video at the top of the README shows a task going from idea to approved
change, and on to a follow-up task. This file is the
storyboard and the recipe. After harmonium changes, re-record from it, and keep
the story the same unless a feature it shows has changed.

## The story

The project is a paper, **productivity-paper**: *Productivity Is All You
Need*, whose text follows *Attention Is All You Need*. It is a Typst paper with
sections, a bibliography, data and experiment scripts
(`docs/demo/project/`). Three of its tasks are already under way (*Related
work*, *Ablation figure*, *Rebuttal draft*), and a second project,
*agent-bench*, sits below it with two more. *Related work* is selected, so the
first frame shows an agent's finished transcript rather than an empty pane.

| # | The user… | Harmonium / the agent… |
|---|-----------|------------------------|
| 1 | hovers the project, clicks **+**, types *"Draft the introduction from notes/intro.md and show me the paper"*, `ctrl-enter` | a new task, *Draft introduction*, appears; its terminal shows the agent reading the notes, writing `paper/sections/intro.typ`, compiling with typst |
| 2 | watches | `show_file`: the paper opens in a **paper.pdf** tab, single column, with a dashed placeholder where the scaling plot will go |
| 3 | **Review**, closes the "no pull request" banner, picks `intro.typ` line 1, **+**, *"Two columns, please, like the venue template."*, **Comment now**, then the **Agent** tab | the agent edits `main.typ` and rebuilds; `show_file` into the same tab switches the view to the PDF, now two columns; it replies in thread 1 |
| 4 | **Review**, **Refresh** (the reply shows under thread 1); scrolls to line 26 (*"3.2× the throughput…"*), asks *"Is the 3.2x from the pilot or the full study?"*, `ctrl-shift-enter` | the agent answers in thread 2, under the code, without changing it |
| 5 | picks line 16 (the placeholder), *"Still a placeholder: this needs the real plot from data/scaling.csv."*, `ctrl-enter` (to the review); **Submit review…**, *"Great intro! Please hand the scaling plot to a new agent."*, **Approve**, **Submit**, then the **Agent** tab | the agent commits and calls `spawn_agent` (base branch: its own), which waits in **Messages** |
| 6 | **Messages**: reads the request (task, base branch `draft-introduction`), **Spawn** | the view moves to the new task, *Scaling plot*: it reads `data/scaling.csv`, writes `experiments/plot_scaling.py`, runs it |
| 7 | back to *Draft introduction* → **Messages**: its `send_message` to *Scaling plot* waits there (the first message between two agents) → **Allow**; then *Scaling plot* again | the message (*"mark the 3.2× point"*) arrives; the agent annotates the point, puts the plot in place of the placeholder, rebuilds, and `show_file` shows the paper with Figure 1 |

It ends on that PDF.

Pacing: the video only waits on what the agent does, and then holds so the
viewer can read what appeared (about 3 s for a PDF or an answer, 4.5 s at the
end). The holds are the `hold`/`await … N` numbers in `record.sh`; the agent's
own speed is `DEMO_AGENT_PACE` (0.6 in `lib.sh`); the video plays at 1.15×
(`VIDEO_SPEED`). About 84 s recorded, 73 s in the video (WebM, ~1.4 MB).

## The pieces

Everything is scripted, so a recording comes out the same each time and costs
no model calls:

- `project/`: the paper repository as committed on `main`.
- `setup.sh <dir>` builds the world from nothing: both repositories, the
  five existing tasks as branches + worktrees with a commit each, and
  `<dir>/data/state.json` listing them under the `claude-code` preset with the
  `harmonium` environment.
- `agent.py` stands in for the agent (`HARMONIUM_AGENT_BIN`). It starts
  `harmonium-mcp` from `$HARMONIUM_MCP_CONFIG` and makes real MCP calls
  (`show_file`, `reply_to_thread`, `spawn_agent`, `send_message`), and really
  runs typst and matplotlib, so everything harmonium shows is real; only what
  the agent "thinks" is scripted. It picks a script by its task: *introduction*
  → the main task, *plot_scaling* → the follow-up, anything else → a short
  history for the existing tasks (a resumed session reads its task from
  `state.json`). The main task reacts to channel messages: a review with
  **Approved.** (commit, spawn, message), a comment with a `?` (answer), a
  comment saying *column* (two columns). It prints the user as "you": the
  channel's `from_name` is the reviewer's GitHub name, which must not end up in
  a published video. It commits as "Demo Agent", for the same reason and
  because the sandbox has no git identity. It writes progress events (`shown`,
  `updated`, `answered`, `spawn`, `plotted`, `final`) to `$DEMO_EVENTS`, and
  `record.sh` waits on those.
- `planner.py` stands in for the planner (`HARMONIUM_PLANNER_CMD`): fixed names
  per task (*Draft introduction*, *Scaling plot*).
- `lib.sh` starts headless sway, the `wlpoint` pointer and the app (always with
  `HARMONIUM_DATA_DIR` in the demo directory, never the real one). It also has
  the helpers: `click`/`move` glide the cursor so viewers can follow it,
  `typed` types visibly, `await` waits for an agent event.
- `record.sh` plays the story, records with `wf-recorder`, and writes
  `docs/demo/demo.webm` (gitignored).
- `upload.sh` puts the video on GitHub and the README. GitHub plays a video in
  a README only if GitHub hosts it, and has no API for uploading one, but
  `gh issue comment --attach` (gh 2.106+) uploads to a comment. So the script
  attaches the video to a comment on a closed issue, *README demo video*,
  creating it the first time. It reads the asset URL back from the comment and
  writes it between the `<!-- demo-video -->` markers in `README.md`. Each
  upload is a new comment, so older ones keep playing for whatever links them.
  It publishes on the public repository.

## Re-recording

Prerequisites, inside the dev container (see
`.claude/skills/headless-gui-testing/SKILL.md`):

```bash
sudo pacman -S --needed sway grim wtype wf-recorder ffmpeg jq typst \
  python-matplotlib vulkan-swrast ttf-dejavu
sudo setcap -r /usr/bin/sway
cargo build --bins && (cd tools/wlpoint && cargo build --release)
# the build output is shared between checkouts: copy the binaries aside
mkdir -p /tmp/claude-1000/bin
cp "$CARGO_TARGET_DIR"/debug/harmonium{,-mcp,-pdf} \
   "$CARGO_TARGET_DIR"/release/wlpoint /tmp/claude-1000/bin/
```

Then a dry run, which keeps a screenshot after every step in
`$DEMO_DIR/steps/` (default `/tmp/claude-1000/demo/steps/`):

```bash
NO_RECORD=1 docs/demo/record.sh
```

Look at each step's screenshot: did the click land, is the next thing on
screen? Their timestamps show how long each step takes. When all steps land,
record:

```bash
docs/demo/record.sh     # → docs/demo/demo.webm
docs/demo/upload.sh     # → a comment on the "README demo video" issue, README.md
```

Then commit `README.md`.

### When the UI has moved

The coordinates in `record.sh` are for a 1280x800 output, and move whenever
the UI does. To fix one, run with `KEEP=1 NO_RECORD=1` so the app stays up
after the script, `source docs/demo/lib.sh`, and step by hand:
`shot /tmp/x.png`, look, `click X Y`. Things that move the coordinates:

- **Tabs**: *Agent, Review, paper.pdf*; *Messages* appears before *Review*
  once a spawn request or message is waiting.
- **Banners** above the diff ("no pull request…", "Commented in thread N",
  "Review N sent") push the diff down by ~37 px until closed.
- **Lines** in the diff: `paper/main.typ` comes first, then
  `paper/sections/intro.typ` (the text is `INTRO` in `agent.py`). The comment
  targets are intro lines 1, 26 and 16, and the scrolls in step 4 bring line 26
  to the bottom of the pane.
- **Threads** open under their line and push what follows down.

If a feature in the story changes (how a comment is sent, how a spawn is
allowed), change the story table here first, then `record.sh` to match.
