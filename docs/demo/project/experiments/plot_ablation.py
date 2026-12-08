"""Bar chart of data/ablation.csv (appendix)."""

import csv

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt

with open("data/ablation.csv") as f:
    rows = list(csv.DictReader(f))
fig, ax = plt.subplots(figsize=(3.4, 2.2))
ax.barh([r["variant"] for r in rows], [float(r["prs_per_day"]) for r in rows])
ax.set_xlabel("merged PRs per day")
fig.tight_layout()
fig.savefig("figures/ablation.png", dpi=200)
