#!/usr/bin/env bash
# Build the demo's world from nothing: two git repositories — the paper,
# `productivity-paper` (copied from docs/demo/project), and a small
# `agent-bench` beside it — with tasks already under way (each a branch in a
# worktree, with a commit), and a harmonium data directory whose state.json
# lists them.
#
#   docs/demo/setup.sh <demo dir>
#
# Everything lands under <demo dir>; run harmonium with
# HARMONIUM_DATA_DIR=<demo dir>/data. Re-running starts over.
set -euo pipefail

src=$(cd "$(dirname "$0")" && pwd)
demo=$(realpath -m "${1:?usage: setup.sh <demo dir>}")
rm -rf "$demo"
data=$demo/data
mkdir -p "$data"

export GIT_AUTHOR_NAME=Demo GIT_AUTHOR_EMAIL=demo@example.com
export GIT_COMMITTER_NAME=Demo GIT_COMMITTER_EMAIL=demo@example.com
g() { git -C "$1" "${@:2}" >/dev/null; }

# A repository from $2 (a directory to copy, or empty), committed on main.
repo() {
  mkdir -p "$1"
  [[ -n $2 ]] && cp -r "$2/." "$1/"
  g "$1" init -b main
  g "$1" add -A
  g "$1" commit -m "${3:-initial commit}"
}

# Tasks under way: "id|name|branch|task|file the task's commit touches".
# Prints the agents' records, one JSON object per line.
tasks() {
  local repo=$1 project=$2 entry id name branch task file wt
  shift 2
  for entry in "$@"; do
    IFS='|' read -r id name branch task file <<<"$entry"
    wt=$data/worktrees/$project/$branch
    g "$repo" worktree add -b "$branch" "$wt" main
    mkdir -p "$(dirname "$wt/$file")"
    printf '\n%s %s\n' "${COMMENT:-#}" "$task" >> "$wt/$file"
    g "$wt" add -A
    g "$wt" commit -m "$task"
    jq -cn --arg id "$id" --arg name "$name" --arg task "$task" \
      --arg wt "$wt" --arg branch "$branch" \
      '{id: $id, name: $name, description: $task, workdir: $wt, branch: $branch,
        preset: "claude-code", env_presets: ["harmonium"], terminals: []}'
  done
}

paper=$demo/productivity-paper
repo "$paper" "$src/project" "Productivity Is All You Need: draft without the introduction"
paper_agents=$(COMMENT=// tasks "$paper" productivity-paper \
  "demo-related|Related work|related-work|Extend the related work with multi-agent systems|paper/sections/related.typ" \
  "demo-ablation|Ablation figure|ablation-figure|Turn the ablation table into a bar chart for the appendix|experiments/plot_ablation.py" \
  "demo-rebuttal|Rebuttal draft|rebuttal|Draft the answer to reviewer 2|notes/rebuttal.md")

bench=$demo/agent-bench
mkdir -p "$bench/src"
printf '# agent-bench\n\nReplays recorded agent sessions against a repository.\n' > "$bench/README.md"
printf 'fn main() {\n    println!("agent-bench");\n}\n' > "$bench/src/main.rs"
repo "$bench" "" "agent-bench: replay runner"
bench_agents=$(COMMENT=// tasks "$bench" agent-bench \
  "demo-flaky|Flaky timeout test|flaky-timeout|Fix the flaky timeout in the replay test|src/main.rs" \
  "demo-json|JSON output|json-output|Add a --json flag for machine-readable results|src/main.rs")

jq -n --arg paper "$paper" --arg bench "$bench" \
  --argjson pa "$(jq -s . <<<"$paper_agents")" \
  --argjson ba "$(jq -s . <<<"$bench_agents")" '{
  projects: [
    {path: $paper, name: "productivity-paper", expanded: true, groups: [], agents: $pa},
    {path: $bench, name: "agent-bench", expanded: true, groups: [], agents: $ba}
  ],
  settings: {last_spawned_preset: "claude-code"}
}' > "$data/state.json"

echo "demo world ready in $demo"
