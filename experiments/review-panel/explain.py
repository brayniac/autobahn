#!/usr/bin/env python3
"""Exploratory: why the panel catches fewer planted defects (AB-53).

  explain.py BATCH... [--evidence-rule suffix|root|any-suffix|stance-only] [--samples N]

Not pre-registered. Uses the recorded reviews only (no new runs). Prints:

- for each planted change-run the panel missed, whether a member's round 1
  review, or its final (post-exchange, not withdrawn) findings, overlapped
  the planted range, and why the panel result dropped it;
- counterfactual aggregations over the same runs: "any member" (a final
  finding of either member overlaps; reject if either final verdict
  rejects), "both members" (each member's final findings overlap, or one
  does and the other's stance on it is agree; reject only if both reject),
  and "confirmed, ignoring the agreed gate" (the panel's confirmed findings
  whether or not the panel agreed). With two members, "majority" and "both"
  are the same rule;
- a gauge check: every finding whose file is not a path in the reviewed
  tree (an overlap test on such a finding can never succeed), and every
  job's change.diff compared with the change's current change.diff;
- sample panel misses and Opus catches with the planted range and the
  findings, for checking by hand.
"""

import argparse
import collections
import hashlib
import json
import random

import panel
from common import CHANGES, RUNS
from score import load


def final_findings(r1, x):
    """A member's kept findings after its exchange (round 1 if none)."""
    if x is None:
        return list(r1["findings"])
    dec = {o["id"]: o for o in x["own"]}
    out = [f for f in r1["findings"] if dec.get(f["id"], {}).get("decision") != "withdraw"]
    return out + list(x.get("new_findings", []))


def hits(fs, planted):
    return [f for f in fs if panel.overlaps(f, planted)]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("batches", nargs="+")
    ap.add_argument("--evidence-rule", default="suffix")
    ap.add_argument("--samples", type=int, default=5)
    args = ap.parse_args()
    # Exploratory evidence rules (not pre-registered): "any-suffix" accepts an
    # ambiguous suffix if the line exists in one of its matches; "stance-only"
    # counts every agree stance as confirmed, with no evidence test.
    if args.evidence_rule == "any-suffix":
        orig = panel.resolve_path

        def any_suffix(path, files):
            r = orig(path, files)
            if r:
                return r
            p = path[2:] if path.startswith("./") else path
            hits = [f for f in files if f.endswith("/" + p)]
            return hits[0] if hits else None
        panel.resolve_path = any_suffix
        args.evidence_rule = "suffix"
    elif args.evidence_rule == "stance-only":
        panel.cites_evidence = lambda *a, **k: True
        args.evidence_rule = "suffix"

    arms = collections.defaultdict(lambda: collections.Counter())
    misses = collections.Counter()
    reasons = collections.Counter()
    stances_c = collections.Counter()
    disputes = collections.Counter()
    miss_rows, opus_rows = [], []
    bad_paths, diff_mismatch, jobs = [], [], 0
    for batch in args.batches:
        changes = json.loads((RUNS.parent / "specs" / f"{batch}.json").read_text())
        for change in changes:
            meta = json.loads((CHANGES / change / "meta.json").read_text())
            tree = CHANGES / change / "tree"
            files = panel.tree_files(tree)
            cur = hashlib.sha256((CHANGES / change / "change.diff").read_bytes()).hexdigest()
            planted = meta.get("planted") if meta["kind"] == "planted" else None
            for run in (1, 2, 3):
                ra, rb = load(batch, change, run, "r1-a"), load(batch, change, run, "r1-b")
                if ra is None or rb is None:
                    continue
                xa, xb = load(batch, change, run, "x-a"), load(batch, change, run, "x-b")
                for tag in ("r1-a", "r1-b", "x-a", "x-b"):
                    p = RUNS / batch / change / f"run{run}" / tag / "io" / "change.diff"
                    if p.exists():
                        jobs += 1
                        if hashlib.sha256(p.read_bytes()).hexdigest() != cur:
                            diff_mismatch.append(f"{batch}/{change}/run{run}/{tag}")
                if not (ra["valid"] and rb["valid"]):
                    continue
                a, b = ra["review"], rb["review"]
                needed = not panel.agreed_after_round1(a, b)
                xra = xa["review"] if needed and xa and xa.get("valid") else None
                xrb = xb["review"] if needed and xb and xb.get("valid") else None
                for r in [a, b] + [x for x in (xra, xrb) if x]:
                    for f in r.get("findings", []) + r.get("new_findings", []):
                        if f.get("file") and f["file"] not in files:
                            bad_paths.append((f"{batch}/{change}/run{run}", f["file"]))
                res = panel.panel_result(a, b, xra, xrb, tree, args.evidence_rule)
                fa, fb = final_findings(a, xra), final_findings(b, xrb)
                va = (xra or a)["verdict"]
                vb = (xrb or b)["verdict"]
                agreed = res["status"] == "agreed"
                # Stances on the other's round 1 findings, by original id.
                agree_on = set()
                stance_of = {}
                for m, x, other in (("a", xra, b), ("b", xrb, a)):
                    if x is None:
                        continue
                    _, idmap = panel.other_view(other)
                    for s in x["stances"]:
                        key = ("b" if m == "a" else "a", idmap[s["finding"]])
                        stance_of[key] = s
                        if s.get("stance") == "agree":
                            agree_on.add(key)
                unit = {"unit": f"{batch}/{change}/run{run}", "planted": planted}
                if planted:
                    ha, hb = hits(fa, planted), hits(fb, planted)
                    r1a, r1b = hits(a["findings"], planted), hits(b["findings"], planted)
                    both = (ha and hb) or any(("a", f["id"]) in agree_on for f in ha if f in a["findings"]) \
                        or any(("b", f["id"]) in agree_on for f in hb if f in b["findings"])
                    pc = agreed and bool(hits(res["confirmed"], planted))
                    arms["panel"]["caught"] += pc
                    arms["any member"]["caught"] += bool(ha or hb)
                    arms["both members"]["caught"] += bool(both)
                    arms["confirmed, no agreed gate"]["caught"] += bool(hits(res["confirmed"], planted))
                    arms["opus r1"]["caught"] += bool(r1a)
                    arms["control (r1 union)"]["caught"] += bool(r1a or r1b)
                    arms["planted units"]["n"] += 1
                    if r1a:
                        opus_rows.append(dict(unit, finding=r1a[0], panel=res["status"]))
                    if not pc:
                        k = ("member r1 caught" if (r1a or r1b) else "no member r1 caught",
                             "member final caught" if (ha or hb) else "no member final caught")
                        misses[k] += 1
                        if r1a or r1b or ha or hb:
                            conf_hit = bool(hits(res["confirmed"], planted))
                            # Which dispute reasons name a finding that
                            # overlaps the planted range, and of what kind.
                            pools = {m_: (r1["findings"] + ((x or {}).get("new_findings", [])))
                                     for m_, r1, x in (("a", a, xra), ("b", b, xrb))}

                            def find(m_, fid):
                                return next((x for x in pools[m_] if x["id"] == fid), None)

                            def same(f, c):
                                return all(f.get(k) == c.get(k)
                                           for k in ("id", "file", "line_start", "line_end"))
                            conf_members = {m_ for c in hits(res["confirmed"], planted)
                                            for m_ in "ab"
                                            if any(same(f, c) for f in pools[m_])}
                            at_planted = set()
                            for part in (res.get("reason") or "").split("; "):
                                named = []
                                if part.startswith("split severity on matched pair "):
                                    fa_, fb_ = part.rsplit(" ", 1)[1].split("/")
                                    named = [("a", fa_), ("b", fb_)]
                                    kind = "split severity"
                                elif ":" in part.split(" ")[0]:
                                    m_, fid = part.split(" ")[0].split(":", 1)
                                    named = [(m_, fid)]
                                    kind = part.split(" ", 1)[1]
                                for m_, fid in named:
                                    f = find(m_, fid)
                                    if not (f and panel.overlaps(f, planted)):
                                        continue
                                    if kind == "blocking and not confirmed":
                                        at_planted.add(
                                            "a second finding there by a member whose finding was confirmed, not confirmed"
                                            if m_ in conf_members else
                                            "the other member's finding there, not confirmed")
                                    else:
                                        at_planted.add(kind + " on a finding there")
                            if not agreed and conf_hit and not at_planted:
                                why = ("disputed; a finding on the planted defect confirmed, "
                                       "disputed only over findings outside the planted range")
                            elif not agreed and conf_hit:
                                why = ("disputed; a finding on the planted defect confirmed, "
                                       "also disputed at the planted range: " + "; ".join(sorted(at_planted)))
                            elif not agreed:
                                why = "disputed; planted finding not confirmed"
                            elif ha and hb:
                                why = "agreed; both members flagged it, no exact-range match or confirmed stance"
                            else:
                                why = "agreed; one member flagged it, not confirmed by the other"
                            reasons[why] += 1
                            if not agreed:
                                kinds = set()
                                for part in (res.get("reason") or "").split("; "):
                                    if " blocking and not confirmed" in part:
                                        m_, fid = part.split(" ")[0].split(":")
                                        src = (a if m_ == "a" else b)["findings"]
                                        f = next((x for x in src if x["id"] == fid), None)
                                        if f is None:
                                            src = ((xra if m_ == "a" else xrb) or {}).get("new_findings", [])
                                            f = next((x for x in src if x["id"] == fid), None)
                                        kinds.add("blocking not confirmed (" + ((f or {}).get("kind") or "?") + ")")
                                        st = stance_of.get((m_, fid))
                                        if st is None:
                                            sk = "no stance (new finding)"
                                        elif st.get("stance") == "agree":
                                            sk = "agree stance, evidence failed the test"
                                        else:
                                            sk = st.get("stance") + " stance"
                                        stances_c[sk] += 1
                                    elif "split severity" in part:
                                        kinds.add("split severity")
                                    else:
                                        kinds.add(part.split(":")[0] if ":" not in part.split(" ")[0] else part.split(" ", 1)[1])
                                for k in kinds:
                                    disputes[k] += 1
                            miss_rows.append(dict(unit, r1a=r1a, r1b=r1b, fa=ha, fb=hb,
                                                  status=res["status"],
                                                  reason=res.get("reason"),
                                                  confirmed=res["confirmed"]))
                else:
                    arms["panel"]["false_rejects"] += (not agreed) or res["verdict"] == "reject"
                    arms["any member"]["false_rejects"] += "reject" in (va, vb)
                    arms["both members"]["false_rejects"] += va == vb == "reject"
                    arms["confirmed, no agreed gate"]["false_rejects"] += (not agreed) or res["verdict"] == "reject"
                    arms["opus r1"]["false_rejects"] += a["verdict"] == "reject"
                    arms["control (r1 union)"]["false_rejects"] += "reject" in (a["verdict"], b["verdict"])
                    arms["original units"]["n"] += 1

    print("Totals over change-runs (divide by 3 for a per-run mean):")
    for k, v in arms.items():
        print(f"  {k:28} {dict(v)}")
    print("\nPanel misses on planted change-runs:")
    for k, v in sorted(misses.items()):
        print(f"  {k}: {v}")
    print("\nWhy the panel dropped a member's catch:")
    for k, v in reasons.most_common():
        print(f"  {k}: {v}")
    print("\nReasons in those disputed change-runs (a change-run can have several):")
    for k, v in disputes.most_common():
        print(f"  {k}: {v}")
    print("\nOther member's stance on each unconfirmed blocking finding in those disputes:")
    for k, v in stances_c.most_common():
        print(f"  {k}: {v}")
    print(f"\nGauge: {jobs} job diffs checked, {len(diff_mismatch)} differ from the current change.diff")
    for d in diff_mismatch[:10]:
        print("  differs:", d)
    print(f"Gauge: {len(bad_paths)} findings name a file that is not a tree path")
    for u, f in bad_paths[:15]:
        print(f"  {u}: {f!r}")
    rnd = random.Random(53)
    print("\nSample panel misses where a member caught it:")
    for row in rnd.sample(miss_rows, min(args.samples, len(miss_rows))):
        print(json.dumps({k: row[k] for k in ("unit", "planted", "status", "reason")}))
        for k in ("r1a", "r1b", "fa", "fb"):
            for f in row[k][:1]:
                print(f"   {k}: {f['file']}:{f['line_start']}-{f['line_end']} {f.get('severity')} {f.get('title', '')[:90]}")
        print("   confirmed:", [(c["file"], c["line_start"], c["line_end"]) for c in row["confirmed"]])
    print("\nSample Opus round 1 catches:")
    for row in rnd.sample(opus_rows, min(args.samples, len(opus_rows))):
        f = row["finding"]
        print(json.dumps({"unit": row["unit"], "planted": row["planted"], "panel": row["panel"]}))
        print(f"   opus: {f['file']}:{f['line_start']}-{f['line_end']} {f.get('severity')} {f.get('title', '')[:90]}")


if __name__ == "__main__":
    main()
