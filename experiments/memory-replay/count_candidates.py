#!/usr/bin/env python3
"""Count Stage 1 replay candidates from a screened copy of the tracker DB.

Inputs, neither of which is committed (both hold other projects' task text):

  DB      a copy of autobahn.db (`sqlite3 -readonly ... "VACUUM INTO ..."`)
  SCREEN  a directory of out*.jsonl files, one line per rejected review, with
          fields review_id, attempt_id, task, class (RULE, TASK or PROCESS),
          rule, check, deterministic and other_findings, as written by the
          screening pass described in
          docs/journal/2026-12-17-memory-stage1-replay.md.

Prints counts only, so the output can go in the public journal.

Usage: count_candidates.py DB SCREEN [--exclude-repo REGEX]... [--json OUT]
  --exclude-repo drops candidates whose attempt repository URL matches REGEX
  (client repositories, which this experiment does not replay).
  --json OUT writes the candidate list (task keys and rule texts) to OUT;
  keep OUT outside the repository.
"""

import argparse
import collections
import glob
import json
import os
import re
import sqlite3
import statistics

# Theme of a rule, matched on its rule and check text. The first match wins.
THEMES = [
    ("line width", r"column|wrap|\b80\b|\b78\b|line width|line length"),
    ("journal", r"journal"),
    ("changelog", r"changelog"),
    ("task ids or history in docs and comments",
     r"task id|task key|\[A-Z\]|history|ticket|run id"),
    ("fmt, clippy or gate not run", r"fmt|clippy|gate|test command|\bci\b"),
    ("internal or confidential names",
     r"confidential|client|internal|hostname|home path|personal"),
    ("blocking on SystemsLab instead of parking", r"systemslab|foreground|park"),
]

# Workers that can be replayed with Claude Code's auto-memory switched off.
REPLAY_AGENTS = {"claude-code"}


def theme(rule):
    text = (rule.get("rule") or "") + " " + (rule.get("check") or "")
    for name, pat in THEMES:
        if re.search(pat, text, re.I):
            return name
    return "other"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("db")
    ap.add_argument("screen")
    ap.add_argument("--exclude-repo", action="append", default=[])
    ap.add_argument("--json")
    args = ap.parse_args()

    excluded = args.exclude_repo
    db = sqlite3.connect(f"file:{args.db}?mode=ro", uri=True)
    rows = []
    for path in sorted(glob.glob(os.path.join(args.screen, "out*.jsonl"))):
        with open(path) as f:
            rows.extend(json.loads(line) for line in f)

    rejects = db.execute(
        "SELECT count(*) FROM reviews WHERE verdict = 'reject'").fetchone()[0]
    print(f"rejected reviews in DB: {rejects}; screened: {len(rows)}")
    print("by class:", dict(collections.Counter(r["class"] for r in rows)))

    rule = [r for r in rows if r["class"] == "RULE"]
    det = [r for r in rule if r["deterministic"]]
    print(f"RULE: {len(rule)} reviews, {len({r['task'] for r in rule})} tasks")
    print(f"RULE with a deterministic check: {len(det)} reviews, "
          f"{len({r['task'] for r in det})} tasks")
    print("RULE, deterministic, rule was the main reason (no other findings):",
          sum(1 for r in det if not r["other_findings"]))

    meta = {}
    for aid, agent, model, repo, created, task_id, cost, toks, ms in db.execute(
        """SELECT id, agent, model, repo, created_at, task_id, cost_usd,
                  input_tokens + output_tokens + coalesce(cache_read_tokens, 0)
                    + coalesce(cache_write_tokens, 0),
                  duration_ms
           FROM attempts"""):
        meta[aid] = dict(agent=agent, model=model, repo=repo, created=created,
                         task_id=task_id, cost=cost, tokens=toks, ms=ms)

    print("deterministic RULE by agent:",
          dict(collections.Counter(meta[r["attempt_id"]]["agent"] for r in det)))

    # One candidate per task: its earliest rejected attempt with such a rule.
    det.sort(key=lambda r: meta[r["attempt_id"]]["created"])
    per_task = {}
    for r in det:
        m = meta[r["attempt_id"]]
        if m["agent"] not in REPLAY_AGENTS:
            continue
        if not m["repo"] or any(re.search(x, m["repo"]) for x in excluded):
            continue
        per_task.setdefault(r["task"], dict(r, **m))
    cands = list(per_task.values())
    for c in cands:
        c["prior_attempts"] = db.execute(
            "SELECT count(*) FROM attempts WHERE task_id = ? AND created_at < ?",
            (c["task_id"], c["created"])).fetchone()[0]

    print(f"\nreplayable candidates (Claude Code, repository known, not excluded): "
          f"{len(cands)} tasks")
    for model in sorted({c["model"] for c in cands}):
        xs = [c for c in cands if c["model"] == model]
        cost = [c["cost"] for c in xs if c["cost"] is not None]
        toks = [c["tokens"] for c in xs if c["tokens"]]
        mins = [c["ms"] / 60000 for c in xs if c["ms"]]
        print(f"  {model}: {len(xs)} tasks, "
              f"{sum(1 for c in xs if c['prior_attempts'] == 0)} first attempts")
        print(f"    original attempt cost USD mean {statistics.mean(cost):.2f} "
              f"median {statistics.median(cost):.2f} (n={len(cost)})")
        print(f"    tokens mean {statistics.mean(toks) / 1e6:.1f}M "
              f"median {statistics.median(toks) / 1e6:.1f}M; minutes mean "
              f"{statistics.mean(mins):.0f} median {statistics.median(mins):.0f}")
        print("    themes:", dict(collections.Counter(theme(c) for c in xs)))

    if args.json:
        with open(args.json, "w") as f:
            json.dump(cands, f, indent=1)


if __name__ == "__main__":
    main()
