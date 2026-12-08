#!/usr/bin/env python3
"""A stand-in for the planner (`HARMONIUM_PLANNER_CMD`): the same plan for
the same task, every recording, without asking a model. The prompt is the
last argument; the task sits between "Task description:" and "Reply with"."""

import json
import re
import sys

prompt = sys.argv[-1]
m = re.search(r"Task description:\n(.*?)\n\nReply with", prompt, re.S)
task = (m.group(1) if m else prompt).lower()

PLANS = [
    ("plot_scaling", "scaling-plot", "Scaling plot"),
    ("introduction", "draft-introduction", "Draft introduction"),
]
for keyword, branch, name in PLANS:
    if keyword in task:
        break
else:
    words = re.findall(r"[a-z0-9]+", task)[:4]
    branch, name = "-".join(words) or "task", " ".join(words).capitalize() or "Task"

print(json.dumps({"mode": "new_branch", "branch": branch,
                  "base_branch": "main", "agent_name": name}))
