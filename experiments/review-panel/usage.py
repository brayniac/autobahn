#!/usr/bin/env python3
"""Token and USD usage of a batch, per model and round (AB-53).

  usage.py BATCH

Sums the stream-json usage recorded in each job's result.json (re-asks
included). Also lists invalid reviews, re-asks, reviews that left their tree
modified, and any model in the usage that has no recorded price.
"""

import collections
import json
import sys

from common import RUNS


def batch_usd(name):
    """USD of every review recorded in a batch (re-asks included)."""
    return sum(json.loads(p.read_text())["usd"]
               for p in (RUNS / name).glob("*/run*/*/result.json"))


def main():
    root = RUNS / sys.argv[1]
    agg = collections.defaultdict(collections.Counter)
    n = collections.Counter()
    wall = collections.Counter()
    invalid, reasked, modified, other = [], 0, 0, set()
    for p in sorted(root.glob("*/run*/*/result.json")):
        r = json.loads(p.read_text())
        key = (r["model"], "round1" if r["round"] == 1 else "exchange")
        n[key] += 1
        wall[key] += r["wall_s"]
        agg[key]["usd"] += r["usd"]
        for m, u in r["usage"].items():
            if m != r["model"]:
                other.add(m)
            for k, v in u.items():
                agg[key][k] += v
        if not r["valid"]:
            invalid.append((str(p.parent.relative_to(root)), r["errors"][:2]))
        reasked += bool(r.get("reasked"))
        modified += bool(r.get("tree_modified"))
        for c in r["calls"]:
            other |= set(c.get("unpriced_models") or [])
    total = collections.Counter()
    for k in sorted(agg):
        row = {a: (round(b, 2) if a == "usd" else b) for a, b in agg[k].items()}
        print(f"{k[0]:18} {k[1]:8} reviews={n[k]:3} mean_wall_s={wall[k] / n[k]:.0f} {row}")
        total.update(agg[k])
    print("total", {a: (round(b, 2) if a == "usd" else b) for a, b in total.items()})
    print("invalid:", invalid)
    print("re-asked:", reasked, "tree modified:", modified, "other models in usage:", sorted(other))


if __name__ == "__main__":
    main()
