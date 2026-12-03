#!/usr/bin/env python3
"""Compute the experiment's measures and bars from recorded results (AB-53).

  score.py BATCH_NAME [BATCH_NAME ...] [--json OUT]

Reads $AB53_DATA/runs/<batch>/<change>/run<k>/{r1-a,r1-b,x-a,x-b}/result.json
and $AB53_DATA/changes/<change>/meta.json. Definitions are those of
docs/review-panel.md "Success criterion":

- caught: a planted copy whose arm's final result has a finding in the
  planted file overlapping the planted range (new-file numbering). Single and
  control: any finding of a valid review; panel: a confirmed finding of an
  agreed panel. Invalid or failed reviews and disputed panels catch nothing.
- false rejects: originals whose arm verdict is reject, plus invalid, failed
  or (panel) disputed ones.
- cost: USD at the recorded list prices; single is one reviewer's round 1,
  control both round 1 reviews, panel both round 1 reviews plus exchanges.

Noise per measure: the largest (max - min over runs) over all arms, floor 1
for the two counts. Means over runs. S is the single arm with the higher mean
caught (tie: lower mean cost); K the control; P the panel.
"""

import argparse
import json
import statistics
import sys
from pathlib import Path

import panel
from common import CHANGES, RUNS

ARMS = ["single-a", "single-b", "control", "panel"]


def load(batch, change, run, tag):
    return panel.load_json(RUNS / batch / change / f"run{run}" / tag / "result.json")


def score_unit(batch, change, run, meta, rule="suffix"):
    """Per-arm outcome for one change and run."""
    ra, rb = load(batch, change, run, "r1-a"), load(batch, change, run, "r1-b")
    xa, xb = load(batch, change, run, "x-a"), load(batch, change, run, "x-b")
    if ra is None or rb is None:
        return None  # not run (budget stop or not reached)
    planted = meta.get("planted") if meta["kind"] == "planted" else None
    out = {}
    cost_a = ra.get("usd", 0.0)
    cost_b = rb.get("usd", 0.0)
    cost_x = (xa or {}).get("usd", 0.0) + (xb or {}).get("usd", 0.0)

    def single(r):
        if not r["valid"]:
            return {"valid": False, "reject": True, "caught": False}
        f = r["review"]["findings"]
        return {"valid": True, "reject": r["review"]["verdict"] == "reject",
                "caught": bool(planted) and any(panel.overlaps(x, planted) for x in f)}

    out["single-a"] = dict(single(ra), usd=cost_a, tokens=ra.get("usage"))
    out["single-b"] = dict(single(rb), usd=cost_b, tokens=rb.get("usage"))
    if ra["valid"] and rb["valid"]:
        allf = ra["review"]["findings"] + rb["review"]["findings"]
        out["control"] = {"valid": True,
                          "reject": "reject" in (ra["review"]["verdict"], rb["review"]["verdict"]),
                          "caught": bool(planted) and any(panel.overlaps(x, planted) for x in allf)}
    else:
        out["control"] = {"valid": False, "reject": True, "caught": False}
    out["control"]["usd"] = cost_a + cost_b

    if ra["valid"] and rb["valid"]:
        needed = not panel.agreed_after_round1(ra["review"], rb["review"])
        xra = xa["review"] if xa and xa.get("valid") else None
        xrb = xb["review"] if xb and xb.get("valid") else None
        if needed and (xa is None or xb is None):
            # Exchange needed but a result file is missing (stopped, or the
            # job raised before writing one): leave the unit out. An invalid
            # exchange review has a file and scores as failed.
            res = {"status": "not run"}
        else:
            tree = CHANGES / change / "tree"
            res = panel.panel_result(ra["review"], rb["review"],
                                     xra if needed else None, xrb if needed else None, tree, rule)
        if res["status"] == "not run":
            out["panel"] = None
        else:
            agreed = res["status"] == "agreed"
            out["panel"] = {"valid": True, "status": res["status"],
                            "agreement": res.get("agreement"),
                            "reject": (not agreed) or res["verdict"] == "reject",
                            "caught": agreed and bool(planted) and
                            any(panel.overlaps(x, planted) for x in res["confirmed"]),
                            "reason": res.get("reason")}
    else:
        out["panel"] = {"valid": False, "status": "failed", "reject": True, "caught": False}
    if out["panel"] is not None:
        out["panel"]["usd"] = cost_a + cost_b + cost_x
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("batches", nargs="+")
    ap.add_argument("--json")
    ap.add_argument("--evidence-rule", choices=["root", "suffix"], default="suffix",
                    help="root: batch 1 as run; suffix: unique path-suffix match (default)")
    a = ap.parse_args()

    units = []
    for batch in a.batches:
        root = RUNS / batch
        for cdir in sorted(p for p in root.iterdir() if p.is_dir()):
            meta = json.loads((CHANGES / cdir.name / "meta.json").read_text())
            for rdir in sorted(cdir.glob("run*")):
                run = int(rdir.name[3:])
                u = score_unit(batch, cdir.name, run, meta, a.evidence_rule)
                if u is not None:
                    units.append({"batch": batch, "change": cdir.name, "run": run,
                                  "kind": meta["kind"], "origin": meta.get("origin"), "arms": u})

    runs = sorted({u["run"] for u in units})
    per_run = {arm: {} for arm in ARMS}
    for arm in ARMS:
        for r in runs:
            us = [u for u in units if u["run"] == r and u["arms"].get(arm) is not None]
            per_run[arm][r] = {
                "caught": sum(1 for u in us if u["kind"] == "planted" and u["arms"][arm]["caught"]),
                "false_rejects": sum(1 for u in us if u["kind"] == "original" and u["arms"][arm]["reject"]),
                "cost": round(sum(u["arms"][arm]["usd"] for u in us), 4),
                "units": len(us),
            }

    def mean(arm, m):
        vals = [per_run[arm][r][m] for r in runs]
        return statistics.mean(vals) if vals else 0.0

    noise = {}
    for m, floor in (("caught", 1), ("false_rejects", 1), ("cost", 0)):
        spreads = []
        for arm in ARMS:
            vals = [per_run[arm][r][m] for r in runs]
            if vals:
                spreads.append(max(vals) - min(vals))
        noise[m] = max([floor] + spreads)

    means = {arm: {m: mean(arm, m) for m in ("caught", "false_rejects", "cost")} for arm in ARMS}
    S = max(["single-a", "single-b"], key=lambda s: (means[s]["caught"], -means[s]["cost"]))
    P, K = means["panel"], means["control"]
    Sm = means[S]
    bars = {
        "a": P["caught"] >= 1.2 * Sm["caught"] and (P["caught"] - Sm["caught"]) > noise["caught"],
        "b": P["false_rejects"] <= Sm["false_rejects"] + noise["false_rejects"],
        "c": (K["false_rejects"] - P["false_rejects"]) > noise["false_rejects"]
             and P["caught"] >= K["caught"] - noise["caught"],
        "d": P["cost"] <= 3 * Sm["cost"] + noise["cost"],
    }
    n_planted = len({u["change"] for u in units if u["kind"] == "planted"})
    n_orig = len({u["change"] for u in units if u["kind"] == "original"})
    origins = {}
    for u in units:
        if u["kind"] == "planted" and u["run"] == runs[0]:
            origins[u["origin"]] = origins.get(u["origin"], 0) + 1
    report = {
        "batches": a.batches, "evidence_rule": a.evidence_rule, "runs": runs, "originals": n_orig, "planted": n_planted,
        "planted_origins": origins,
        "per_run": per_run, "means": means, "noise": noise, "best_single": S,
        "bars": bars, "go": all(bars.values()),
        "panel_status": {f"{u['change']}/run{u['run']}": (u["arms"]["panel"] or {}).get("status")
                         for u in units},
        "units": units,
    }
    printable = {k: v for k, v in report.items() if k != "units"}
    print(json.dumps(printable, indent=2))
    if a.json:
        Path(a.json).write_text(json.dumps(report, indent=2))


if __name__ == "__main__":
    sys.exit(main())
