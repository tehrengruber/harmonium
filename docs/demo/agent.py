#!/usr/bin/env python3
"""A scripted stand-in for a coding agent, for recording the README demo.

Harmonium runs it in place of the agent command (`HARMONIUM_AGENT_BIN`), with
the task as its last argument. It speaks MCP to `harmonium-mcp` — the same
server a real Claude Code session gets through `$HARMONIUM_MCP_CONFIG` — so
everything harmonium shows (the PDF tab, thread replies, the spawn request,
the message) comes from real tool calls. Only the "thinking" is scripted.

Which script it plays is chosen from the task text; see `main`. Stdlib only,
plus matplotlib and typst, which the scripted work really runs.
"""

import json
import os
import re
import textwrap
import subprocess
import sys
import threading
import time
import queue

# ── terminal output ─────────────────────────────────────────────────────────

DIM, BOLD, RESET = "\x1b[2m", "\x1b[1m", "\x1b[0m"
GREEN, BLUE, MAGENTA, YELLOW, CYAN = (
    "\x1b[32m", "\x1b[34m", "\x1b[35m", "\x1b[33m", "\x1b[36m")
PACE = float(os.environ.get("DEMO_AGENT_PACE", "1.0"))


def pause(seconds):
    time.sleep(seconds * PACE)


def say(text="", delay=0.35):
    sys.stdout.write(text + "\n")
    sys.stdout.flush()
    pause(delay)


def step(kind, what, color=GREEN):
    say(f" {color}●{RESET} {BOLD}{kind}{RESET} {what}", 0.5)


def result(text):
    say(f"   {DIM}└ {text}{RESET}", 0.6)


def prompt_box(text):
    lines = [wrapped for line in (text.strip().splitlines() or [""])
             for wrapped in (textwrap.wrap(line, 96) or [""])]
    say(f" {CYAN}>{RESET} {lines[0]}", 0.1)
    for line in lines[1:]:
        say(f"   {line}", 0.1)
    pause(0.7)
    say()


def reply(text):
    say()
    for line in text.splitlines():
        say(f" {line}", 0.12)
    say()


def working(label, seconds):
    frames = "|/-\\"
    end = time.time() + seconds * PACE
    i = 0
    while time.time() < end:
        sys.stdout.write(f"\r {YELLOW}{frames[i % 4]}{RESET} {DIM}{label}…{RESET}  ")
        sys.stdout.flush()
        time.sleep(0.12)
        i += 1
    sys.stdout.write("\r\x1b[2K")
    sys.stdout.flush()


def idle_prompt():
    say(f"{DIM}{'─' * 60}{RESET}", 0)
    sys.stdout.write(f" {CYAN}>{RESET} ")
    sys.stdout.flush()


# ── MCP client ──────────────────────────────────────────────────────────────

class Mcp:
    """A minimal MCP client over harmonium-mcp's stdio."""

    def __init__(self, workdir):
        self.messages = queue.Queue()
        self.pending = {}
        self.next_id = 1
        self.lock = threading.Lock()
        config_path = os.environ.get("HARMONIUM_MCP_CONFIG")
        if not config_path or not os.path.exists(config_path):
            self.proc = None
            return
        with open(config_path) as f:
            server = json.load(f)["mcpServers"]["harmonium"]
        self.proc = subprocess.Popen(
            [server["command"], *server["args"]],
            cwd=workdir, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=open(os.path.join(workdir, ".demo-agent-mcp.log"), "ab"),
            text=True, bufsize=1)
        threading.Thread(target=self._read, daemon=True).start()
        self.request("initialize", {
            "protocolVersion": "2025-06-18",
            "capabilities": {"experimental": {"claude/channel": {}}},
            "clientInfo": {"name": "demo-agent", "version": "1"},
        })
        self._send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def _send(self, message):
        with self.lock:
            self.proc.stdin.write(json.dumps(message) + "\n")
            self.proc.stdin.flush()

    def _read(self):
        for line in self.proc.stdout:
            try:
                message = json.loads(line)
            except ValueError:
                continue
            if "id" in message and "method" in message:
                # A request from the server (ping, roots): answer emptily.
                self._send({"jsonrpc": "2.0", "id": message["id"], "result": {}})
            elif "id" in message:
                slot = self.pending.pop(message["id"], None)
                if slot:
                    slot.put(message)
            elif message.get("method") == "notifications/claude/channel":
                self.messages.put(message["params"])

    def request(self, method, params, timeout=600):
        slot = queue.Queue()
        with self.lock:
            rid = self.next_id
            self.next_id += 1
            self.pending[rid] = slot
        self._send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
        return slot.get(timeout=timeout)

    def call(self, tool, **arguments):
        """The tool's answer as parsed JSON (or text), and whether it failed."""
        if not self.proc:
            return None, True
        answer = self.request("tools/call", {"name": tool, "arguments": arguments})
        res = answer.get("result", {})
        text = "".join(c.get("text", "") for c in res.get("content", []))
        try:
            value = json.loads(text)
        except ValueError:
            value = text
        return value, bool(res.get("isError")) or "error" in answer


# ── shared ──────────────────────────────────────────────────────────────────

def emit(event):
    """Tell record.sh how far the agent is, so it waits no longer than needed."""
    path = os.environ.get("DEMO_EVENTS")
    if path:
        with open(path, "a") as f:
            f.write(event + "\n")


def run(workdir, *argv):
    env = dict(os.environ, MPLCONFIGDIR=os.path.join(workdir, ".mplconfig"))
    subprocess.run(argv, cwd=workdir, check=True, env=env,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def build_paper(workdir):
    step("Bash", "typst compile paper/main.typ build/paper.pdf")
    os.makedirs(os.path.join(workdir, "build"), exist_ok=True)
    run(workdir, "typst", "compile", "--root", ".", "paper/main.typ", "build/paper.pdf")
    result("build/paper.pdf, 2 pages")


def edit(workdir, path, old, new):
    full = os.path.join(workdir, path)
    with open(full) as f:
        text = f.read()
    with open(full, "w") as f:
        f.write(text.replace(old, new, 1))


def write(workdir, path, text):
    full = os.path.join(workdir, path)
    os.makedirs(os.path.dirname(full), exist_ok=True)
    with open(full, "w") as f:
        f.write(text)


def git(workdir, *args):
    identity = ["-c", "user.name=Demo Agent", "-c", "user.email=agent@example.com"]
    subprocess.run(["git", *identity, *args], cwd=workdir, check=True,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def sender(message):
    """Who sent it — "you" for the user, whose name stays out of the video."""
    meta = message.get("meta", {})
    return "you" if meta.get("from") == "user" else meta.get("from_name", "agent")


def heard(message):
    text = message.get("content", "")
    first = text.strip().splitlines()[0] if text.strip() else ""
    sys.stdout.write("\r\x1b[2K")
    say(f" {BLUE}◆ {sender(message)}{RESET} {DIM}{first.lstrip('# ')[:70]}{RESET}", 0.6)
    return text


def thread_of(text):
    m = re.search(r"[Tt]hread (\d+)", text)
    return int(m.group(1)) if m else None


# ── the main task: draft the introduction ──────────────────────────────────

INTRO = '''\
= Introduction

Recurrent meetings, long short-term planning @scrum and gated code review
in particular, have been firmly established as state of the art approaches
in software production. Numerous efforts have since continued to push the
boundaries of stand-ups @standup and sprint planning @sprints.

Such workflows typically factor computation along the positions of the
backlog. Aligning the positions to steps in calendar time, they generate a
sequence of meetings, each a function of the previous meeting and the input
for the current one. This inherently sequential nature precludes
parallelization within a team, which becomes critical at longer backlogs.

#figure(
  rect(width: 100%, height: 4.6cm, stroke: (paint: gray, dash: "dashed"))[
    #align(center + horizon)[#text(gray)[_scaling plot goes here_]]
  ],
  caption: [Merged pull requests per day against agents per developer.],
  placement: top,
) <fig-scaling>

In this work we propose the _Harmonium_, a workflow eschewing meetings and
instead relying entirely on agents to draw global dependencies between
tasks and reviews. The Harmonium allows for significantly more
parallelization and reaches a new state of the art in merged pull requests:
3.2$times$ the throughput of a single developer with eight agents
(@fig-scaling), after as little as twelve minutes of review a day.
'''

INCLUDE_OFF = '// #include "sections/intro.typ"'
INCLUDE_ON = '#include "sections/intro.typ"'
ONE_COLUMN = 'margin: (x: 1.9cm, y: 2.2cm))'
TWO_COLUMNS = 'margin: (x: 1.9cm, y: 2.2cm), columns: 2)'

FOLLOW_UP = ("Write experiments/plot_scaling.py, plotting merged PRs per day "
             "against agents per developer from data/scaling.csv, and put the "
             "plot into the paper in place of the placeholder figure "
             "(paper/sections/intro.typ).")


def draft_intro(task, workdir, mcp):
    prompt_box(task)
    working("Reading the notes", 1.0)
    step("Read", "notes/intro.md")
    result("4 points: state of the art, sequential, proposal, headline")
    step("Read", "paper/sections/abstract.typ")
    result("13 lines")
    working("Drafting the introduction", 1.6)
    write(workdir, "paper/sections/intro.typ", INTRO)
    step("Write", "paper/sections/intro.typ")
    result(f"{INTRO.count(chr(10))} lines, figure placeholder for the scaling plot")
    edit(workdir, "paper/main.typ", INCLUDE_OFF, INCLUDE_ON)
    step("Edit", "paper/main.typ")
    result("include the introduction")
    build_paper(workdir)
    step("harmonium", "show_file build/paper.pdf", MAGENTA)
    shown, failed = mcp.call("show_file", path="build/paper.pdf")
    tab = shown.get("tab") if isinstance(shown, dict) else None
    result("shown in a tab beside this session" if not failed else f"failed: {shown}")
    emit("shown")
    reply("The introduction is in, after the attention paper's: what the field\n"
          "does, why it is sequential, what we propose, the 3.2x headline.\n"
          "Figure 1 is a placeholder until the scaling plot exists.")
    idle_prompt()

    while True:
        message = mcp.messages.get()
        text = heard(message)
        if "**Approved.**" in text:
            approved(workdir, mcp)
        elif "?" in text:
            answer_question(text, mcp)
        elif "column" in text.lower():
            two_columns(text, workdir, mcp, tab)
        else:
            reply("Noted.")
        idle_prompt()


def two_columns(text, workdir, mcp, tab):
    working("Switching to two columns", 1.0)
    edit(workdir, "paper/main.typ", ONE_COLUMN, TWO_COLUMNS)
    step("Edit", "paper/main.typ")
    result("#set page(..., columns: 2)")
    build_paper(workdir)
    step("harmonium", "show_file build/paper.pdf (same tab)", MAGENTA)
    mcp.call("show_file", path="build/paper.pdf", **({"tab": tab} if tab else {}))
    result("updated")
    thread = thread_of(text)
    if thread:
        mcp.call("reply_to_thread", thread=thread,
                 text="Done: the page is two columns now; title, authors and "
                      "abstract still span both. The tab shows the new PDF.")
        step("harmonium", f"reply_to_thread {thread}", MAGENTA)
    emit("updated")
    reply("Two columns; the PDF tab shows the new build.")


def answer_question(text, mcp):
    working("Checking data/scaling.csv", 1.2)
    thread = thread_of(text)
    if thread:
        mcp.call("reply_to_thread", thread=thread,
                 text="From the full study: the median over all 48 repositories "
                      "with 8 agents per developer, six weeks each "
                      "(data/scaling.csv: 3.20 ± 0.14). The pilot's 2.9x is not "
                      "reported anywhere in the paper.")
        step("harmonium", f"reply_to_thread {thread}", MAGENTA)
    emit("answered")
    reply("Answered in the review thread.")


def approved(workdir, mcp):
    working("Committing", 0.8)
    git(workdir, "add", "-A", "paper")
    git(workdir, "commit", "-m", "Introduction, and the paper in two columns")
    step("Bash", 'git commit -m "Introduction, and the paper in two columns"')
    result("2 files changed")
    project = os.environ.get("HARMONIUM_PROJECT_NAME", "")
    branch = os.environ.get("HARMONIUM_TASK_BRANCH")
    step("harmonium", "spawn_agent  (waiting for you to allow it)", MAGENTA)
    emit("spawn")
    spawned, failed = mcp.call("spawn_agent", project=project, task=FOLLOW_UP,
                               **({"base_branch": branch} if branch else {}))
    if failed or not isinstance(spawned, dict):
        result(f"not spawned: {spawned}")
        return
    result(f"started {spawned.get('name')}, on top of this branch")
    step("harmonium", f"send_message → {spawned.get('name')}  (waiting for you to allow it)",
         MAGENTA)
    emit("message")
    mcp.call("send_message", to=spawned["agent_id"],
             text="The intro claims 3.2x at 8 agents per developer (Figure 1). "
                  "Please mark that point in the plot, so readers find it.")
    result("delivered")
    reply("Committed, and handed the scaling plot to a new agent.")


# ── the follow-up: the scaling plot ─────────────────────────────────────────

PLOT = '''\
"""Figure 1: merged PRs per day against agents per developer."""

import csv

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt

plt.rcParams.update({"font.family": "serif", "font.size": 9})
with open("data/scaling.csv") as f:
    rows = list(csv.DictReader(f))

fig, ax = plt.subplots(figsize=(3.4, 2.3))
for workflow, label, color in [("harmonium", "Harmonium", "tab:blue"),
                               ("scrum", "Scrum team", "tab:gray")]:
    points = [(int(r["agents"]), float(r["prs_per_day"]), float(r["stderr"]))
              for r in rows if r["workflow"] == workflow]
    xs, ys, errs = zip(*points)
    ax.errorbar(xs, ys, yerr=errs, marker="o", ms=4, capsize=2,
                label=label, color=color)

ax.set_xscale("log", base=2)
ax.xaxis.set_major_formatter("{x:.0f}")
ax.set_xlabel("agents per developer")
ax.set_ylabel("merged PRs / day (relative)")
ax.grid(alpha=0.3)
ax.legend(frameon=False)
fig.tight_layout()
fig.savefig("figures/scaling.png", dpi=250)
'''

MARK = '''ax.grid(alpha=0.3)
'''
MARKED = '''ax.annotate("3.2×", (8, 3.2), xytext=(9.5, 2.45),
            arrowprops={"arrowstyle": "->", "lw": 0.8})
ax.grid(alpha=0.3)
'''
PLACEHOLDER = '''  rect(width: 100%, height: 4.6cm, stroke: (paint: gray, dash: "dashed"))[
    #align(center + horizon)[#text(gray)[_scaling plot goes here_]]
  ],'''
FIGURE = '  image("/figures/scaling.png", width: 100%),'


def scaling_plot(task, workdir, mcp):
    prompt_box(task)
    working("Reading the data", 1.0)
    step("Read", "data/scaling.csv")
    result("10 rows: 2 workflows × 5 team sizes, with standard errors")
    working("Writing the plot", 1.4)
    write(workdir, "experiments/plot_scaling.py", PLOT)
    step("Write", "experiments/plot_scaling.py")
    result(f"{PLOT.count(chr(10))} lines")
    step("Bash", "python3 experiments/plot_scaling.py")
    run(workdir, sys.executable, "experiments/plot_scaling.py")
    result("wrote figures/scaling.png")
    emit("plotted")
    reply("figures/scaling.png is ready.")
    idle_prompt()

    message = mcp.messages.get()
    heard(message)
    for line in textwrap.wrap(message.get("content", ""), 76):
        say(f"   {DIM}{line}{RESET}", 0.15)
    working("Marking the 3.2x point", 1.0)
    edit(workdir, "experiments/plot_scaling.py", MARK, MARKED)
    step("Edit", "experiments/plot_scaling.py")
    result("+2: annotate 8 agents, 3.2x")
    step("Bash", "python3 experiments/plot_scaling.py")
    run(workdir, sys.executable, "experiments/plot_scaling.py")
    result("wrote figures/scaling.png")
    edit(workdir, "paper/sections/intro.typ", PLACEHOLDER, FIGURE)
    step("Edit", "paper/sections/intro.typ")
    result("placeholder → figures/scaling.png")
    build_paper(workdir)
    step("harmonium", "show_file build/paper.pdf", MAGENTA)
    mcp.call("show_file", path="build/paper.pdf")
    result("shown in a tab beside this session")
    emit("final")
    reply("Figure 1 is the real plot now, with the 3.2x point marked.")
    idle_prompt()
    while True:
        heard(mcp.messages.get())
        reply("Noted.")
        idle_prompt()


# ── tasks already under way ─────────────────────────────────────────────────

def idle(task, workdir, mcp):
    """A task worked on before the video: a short history, then the prompt."""
    if task:
        prompt_box(task)
    changed = subprocess.run(
        ["git", "show", "--stat", "--format=", "HEAD"], cwd=workdir,
        capture_output=True, text=True).stdout.split("|")[0].strip()
    step("Read", os.path.dirname(changed) + "/" if "/" in changed else changed)
    result(f"{len(os.listdir(os.path.dirname(os.path.join(workdir, changed)) or workdir))} files")
    step("Edit", changed)
    result("+24 -3")
    reply("Done; the change is ready in the Review tab.")
    idle_prompt()
    while True:
        mcp.messages.get()


def main():
    args = [a for a in sys.argv[1:] if not a.startswith("-")]
    task = args[-1] if args else ""
    workdir = os.getcwd()
    if not task:
        # A resumed session: its task is in harmonium's state.
        try:
            with open(os.path.join(os.environ["HARMONIUM_DATA_DIR"], "state.json")) as f:
                state = json.load(f)
            me = os.environ.get("HARMONIUM_TASK_AGENT_ID")
            task = next(a["description"] for p in state["projects"]
                        for a in p["agents"] if a["id"] == me)
        except (KeyError, OSError, StopIteration, ValueError):
            pass
    mcp = Mcp(workdir)
    lowered = task.lower()
    if "plot_scaling" in lowered:
        scaling_plot(task, workdir, mcp)
    elif "introduction" in lowered:
        draft_intro(task, workdir, mcp)
    else:
        idle(task, workdir, mcp)


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        pass
