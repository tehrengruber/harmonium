"""Aggregate the per-repository logs into data/scaling.csv and data/ablation.csv."""

import csv
import statistics


def median_by(rows, key, value):
    groups = {}
    for row in rows:
        groups.setdefault(row[key], []).append(float(row[value]))
    return {k: statistics.median(v) for k, v in groups.items()}
