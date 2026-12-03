"""Validation, agreement and result rules for the experiment (AB-53).

Implements docs/review-panel.md as version 1 (no light model, no
tiebreaker): code matches defect findings only on the same file, the same
class and identical (line_start, line_end); claim findings are never matched.
"""

import json
import re
from pathlib import Path

VERDICTS = {"accept", "reject"}
KINDS = {"defect", "claim"}
SEVERITIES = {"blocking", "minor"}
CLASSES = {"correctness", "concurrency", "resource", "security", "error_handling",
           "api", "test", "docs", "other"}
STANCES = {"agree", "disagree", "cannot_verify"}
PATH_LINE = re.compile(r"([A-Za-z0-9_./-]+\.[A-Za-z0-9_]+|[A-Za-z0-9_./-]+/[A-Za-z0-9_.-]+):(\d+)")


def _finding_errors(f, where):
    errs = []
    if not isinstance(f, dict):
        return [f"{where}: not an object"]
    for k in ("id", "file", "summary"):
        if not isinstance(f.get(k), str) or not f.get(k):
            errs.append(f"{where}: {k} missing")
    if f.get("kind") not in KINDS:
        errs.append(f"{where}: kind must be one of {sorted(KINDS)}")
    if f.get("severity") not in SEVERITIES:
        errs.append(f"{where}: severity must be blocking or minor")
    if f.get("class") not in CLASSES:
        errs.append(f"{where}: class must be one of {sorted(CLASSES)}")
    for k in ("line_start", "line_end"):
        if not isinstance(f.get(k), int):
            errs.append(f"{where}: {k} must be an integer")
    if isinstance(f.get("line_start"), int) and isinstance(f.get("line_end"), int) \
            and f["line_end"] < f["line_start"]:
        errs.append(f"{where}: line_end before line_start")
    return errs


def validate_round1(r):
    """Errors in a round 1 review (empty list: valid)."""
    if not isinstance(r, dict):
        return ["the file is not a JSON object"]
    errs = []
    if r.get("verdict") not in VERDICTS:
        errs.append("verdict must be accept or reject")
    fs = r.get("findings")
    if not isinstance(fs, list):
        errs.append("findings must be a list")
        fs = []
    ids = set()
    for i, f in enumerate(fs):
        errs += _finding_errors(f, f"findings[{i}]")
        if isinstance(f, dict):
            if f.get("id") in ids:
                errs.append(f"findings[{i}]: duplicate id {f.get('id')}")
            ids.add(f.get("id"))
    if not isinstance(r.get("claims"), list):
        errs.append("claims must be a list")
    blocking = [f for f in fs if isinstance(f, dict) and f.get("severity") == "blocking"]
    if r.get("verdict") == "reject" and not blocking:
        errs.append("consistency: reject requires at least one blocking finding")
    if r.get("verdict") == "accept" and blocking:
        errs.append("consistency: accept allows no blocking finding")
    return errs


def other_view(r):
    """The other reviewer's structured review as the exchange shows it: no
    prose beyond the fields, findings renumbered O1.., and the id map."""
    view = {"verdict": r["verdict"], "findings": [], "claims": []}
    idmap = {}
    for i, f in enumerate(r["findings"], 1):
        oid = f"O{i}"
        idmap[oid] = f["id"]
        g = {"id": oid}
        for k in ("kind", "severity", "class", "file", "line_start", "line_end",
                  "summary", "scenario", "evidence", "repro"):
            if k in f:
                g[k] = f[k]
        view["findings"].append(g)
    for c in r.get("claims") or []:
        if isinstance(c, dict):
            view["claims"].append({k: c.get(k) for k in ("claim", "supported", "evidence")})
    return view, idmap


def validate_exchange(x, own_r1, other_r1):
    if not isinstance(x, dict):
        return ["the file is not a JSON object"]
    errs = []
    if x.get("verdict") not in VERDICTS:
        errs.append("verdict must be accept or reject")
    own_ids = {f["id"] for f in own_r1["findings"]}
    other_ids = {f"O{i}" for i in range(1, len(other_r1["findings"]) + 1)}
    own = x.get("own") if isinstance(x.get("own"), list) else None
    st = x.get("stances") if isinstance(x.get("stances"), list) else None
    new = x.get("new_findings", [])
    if own is None:
        errs.append("own must be a list")
        own = []
    if st is None:
        errs.append("stances must be a list")
        st = []
    if not isinstance(new, list):
        errs.append("new_findings must be a list")
        new = []
    seen_own = set()
    for i, o in enumerate(own):
        if not isinstance(o, dict) or o.get("id") not in own_ids:
            errs.append(f"own[{i}]: id must be one of your round 1 finding ids")
            continue
        seen_own.add(o["id"])
        if o.get("decision") not in ("keep", "withdraw"):
            errs.append(f"own[{i}]: decision must be keep or withdraw")
        if o.get("final_severity") not in SEVERITIES:
            errs.append(f"own[{i}]: final_severity must be blocking or minor")
    if own_ids - seen_own:
        errs.append(f"own: missing {sorted(own_ids - seen_own)}")
    seen_other = set()
    for i, s in enumerate(st):
        if not isinstance(s, dict) or s.get("finding") not in other_ids:
            errs.append(f"stances[{i}]: finding must be one of {sorted(other_ids)}")
            continue
        seen_other.add(s["finding"])
        if s.get("stance") not in STANCES:
            errs.append(f"stances[{i}]: stance must be agree, disagree or cannot_verify")
        if s.get("proposed_severity") not in (None, "blocking", "minor"):
            errs.append(f"stances[{i}]: proposed_severity must be blocking, minor or null")
    if other_ids - seen_other:
        errs.append(f"stances: missing {sorted(other_ids - seen_other)}")
    seen_new = set()
    for i, f in enumerate(new):
        errs += _finding_errors(f, f"new_findings[{i}]")
        # panel_result keys findings by id within a member, so a new id must
        # not repeat a round 1 id, an other-view id (O1, ...) or another new id.
        fid = f.get("id") if isinstance(f, dict) else None
        if isinstance(fid, str):
            if fid in own_ids or fid in seen_new or fid.startswith("O"):
                errs.append(f"new_findings[{i}]: id {fid!r} repeats an existing id")
            seen_new.add(fid)
    if not errs:
        b = exchange_blocking(x, other_r1)
        if x["verdict"] == "reject" and not b:
            errs.append("consistency: reject requires a blocking finding you keep, agree with or add")
        if x["verdict"] == "accept" and b:
            errs.append(f"consistency: accept allows no blocking finding you keep, agree with or add ({sorted(b)})")
    return errs


def exchange_blocking(x, other_r1):
    sev = {f"O{i}": f["severity"] for i, f in enumerate(other_r1["findings"], 1)}
    b = set()
    for o in x.get("own", []):
        if o.get("decision") == "keep" and o.get("final_severity") == "blocking":
            b.add(o["id"])
    for s in x.get("stances", []):
        if s.get("stance") == "agree" and (s.get("proposed_severity") or sev.get(s.get("finding"))) == "blocking":
            b.add(s["finding"])
    for f in x.get("new_findings", []):
        if f.get("severity") == "blocking":
            b.add(f["id"])
    return b


def tree_files(tree):
    """Repository-root paths of the files in a tree (no .git)."""
    tree = Path(tree)
    return [str(p.relative_to(tree)) for p in tree.rglob("*")
            if p.is_file() and ".git" not in p.relative_to(tree).parts]


def resolve_path(path, files):
    """The one file `path` names: the repository-root path itself, else the
    single file whose path ends with "/<path>". None when nothing matches or
    the suffix matches two or more files."""
    if path.startswith("./"):
        path = path[2:]
    if path in files:
        return path
    hits = [f for f in files if f.endswith("/" + path)]
    return hits[0] if len(hits) == 1 else None


def cites_evidence(evidence, repro, tree, files=None, rule="suffix"):
    """The mechanical test: a path:line that exists in the change's tree, or
    a non-empty repro with command and output.

    rule "root" (batch 1 as run): the path must be repository-root relative.
    rule "suffix" (from 2026-12-02, tech lead's decision): the path may also
    be a suffix that matches exactly one file in the tree (resolve_path).
    """
    if isinstance(repro, dict) and repro.get("command") and repro.get("output"):
        return True
    if not isinstance(evidence, str) or not evidence:
        return False
    tree = Path(tree)
    if files is None:
        files = tree_files(tree)
    fileset = set(files)
    for path, line in PATH_LINE.findall(evidence):
        if rule == "root":
            # Exactly the check batch 1 ran with.
            rel = path.lstrip("./")
            rel = rel if rel in fileset else None
        else:
            rel = resolve_path(path, files)
        if rel is None:
            continue
        try:
            if 1 <= int(line) <= len((tree / rel).read_bytes().splitlines()):
                return True
        except OSError:
            continue
    return False


def code_match(f, g):
    return (f.get("kind") == "defect" and g.get("kind") == "defect"
            and f["file"] == g["file"] and f["class"] == g["class"]
            and (f["line_start"], f["line_end"]) == (g["line_start"], g["line_end"]))


def round1_pairs(a, b):
    """Matched (a finding id, b finding id) pairs, each finding in at most one."""
    pairs = []
    used = set()
    for f in a["findings"]:
        for g in b["findings"]:
            if g["id"] not in used and code_match(f, g):
                pairs.append((f["id"], g["id"]))
                used.add(g["id"])
                break
    return pairs


def agreed_after_round1(a, b):
    """True if the panel agrees without an exchange."""
    if a["verdict"] != b["verdict"]:
        return False
    pairs = round1_pairs(a, b)
    fa = {f["id"]: f for f in a["findings"]}
    fb = {f["id"]: f for f in b["findings"]}
    in_pair_a = {p[0]: p[1] for p in pairs}
    in_pair_b = {p[1]: p[0] for p in pairs}
    for f in list(fa.values()) + list(fb.values()):
        if f["kind"] == "claim":
            return False  # claim findings are never matched by code
    for fid, f in fa.items():
        if f["severity"] == "blocking":
            if fid not in in_pair_a or fb[in_pair_a[fid]]["severity"] != "blocking":
                return False
    for fid, f in fb.items():
        if f["severity"] == "blocking":
            if fid not in in_pair_b or fa[in_pair_b[fid]]["severity"] != "blocking":
                return False
    return True


def panel_result(a, b, xa, xb, tree, rule="suffix"):
    """Panel result for one change and run.

    a, b: valid round 1 reviews; xa, xb: valid exchange reviews or None (no
    exchange needed, or that member's exchange failed). Returns
    {"status": "agreed" | "disputed", "verdict", "confirmed": [findings],
     "basis": ...}.
    """
    if xa is None and xb is None and agreed_after_round1(a, b):
        fa = {f["id"]: f for f in a["findings"]}
        conf = [dict(fa[i], basis="independent") for i, _ in round1_pairs(a, b)]
        return {"status": "agreed", "agreement": "independent", "verdict": a["verdict"],
                "confirmed": conf}
    if xa is None or xb is None:
        # The exchange was needed and a member's round 2 failed: its round 1
        # stands with no stances, so the other's blocking findings are
        # disputed. Without a tiebreaker the panel has no result.
        return {"status": "disputed", "agreement": None, "verdict": None, "confirmed": [],
                "reason": "a member's exchange failed"}

    files = tree_files(tree)
    members = {"a": (a, xa, b), "b": (b, xb, a)}
    # Final findings per member: kept round 1 findings (with final severity)
    # and new findings.
    final = {}
    for m, (r1, x, other) in members.items():
        dec = {o["id"]: o for o in x["own"]}
        items = []
        for f in r1["findings"]:
            d = dec[f["id"]]
            items.append(dict(f, final_severity=d["final_severity"],
                              withdrawn=d["decision"] == "withdraw", new=False))
        for f in x.get("new_findings", []):
            items.append(dict(f, final_severity=f["severity"], withdrawn=False, new=True))
        final[m] = items
    # Stances: m's stance on the other's round 1 finding (by original id).
    stances = {}
    for m, (r1, x, other) in members.items():
        _, idmap = other_view(other)
        for s in x["stances"]:
            stances[("b" if m == "a" else "a", idmap[s["finding"]])] = s
    reasons = []
    if xa["verdict"] != xb["verdict"]:
        reasons.append("verdicts differ")
    # Code matches over the final, kept defect findings.
    pairs = []
    used = set()
    for f in final["a"]:
        if f["withdrawn"]:
            continue
        for g in final["b"]:
            if g["withdrawn"] or g["id"] in used:
                continue
            if code_match(f, g):
                pairs.append((f, g))
                used.add(g["id"])
                break
    matched = {("a", f["id"]) for f, _ in pairs} | {("b", g["id"]) for _, g in pairs}
    confirmed = []
    for f, g in pairs:
        sevs = {f["final_severity"], g["final_severity"]}
        if len(sevs) > 1:
            reasons.append(f"split severity on matched pair {f['id']}/{g['id']}")
            continue
        confirmed.append(dict(f, basis="independent", severity=f["final_severity"]))
    for m in ("a", "b"):
        for f in final[m]:
            if f["withdrawn"] or (m, f["id"]) in matched:
                continue
            s = None if f["new"] else stances.get((m, f["id"]))
            sevs = {f["final_severity"]}
            if s and s.get("proposed_severity"):
                sevs.add(s["proposed_severity"])
            ok = (s is not None and s.get("stance") == "agree"
                  and cites_evidence(s.get("evidence"), s.get("repro"), tree, files, rule))
            if s is not None and s.get("stance") == "disagree":
                reasons.append(f"{m}:{f['id']} kept against a disagree stance")
            if f["final_severity"] == "blocking" and not ok:
                reasons.append(f"{m}:{f['id']} blocking and not confirmed")
            if ok and len(sevs) > 1:
                reasons.append(f"{m}:{f['id']} split severity")
                continue
            if ok:
                confirmed.append(dict(f, basis="exchange", severity=f["final_severity"]))
    if xa["verdict"] == "reject" and xb["verdict"] == "reject" and \
            not any(c["severity"] == "blocking" for c in confirmed):
        reasons.append("reject with no confirmed blocking finding")
    if reasons:
        return {"status": "disputed", "agreement": None, "verdict": None,
                "confirmed": confirmed, "reason": "; ".join(reasons)}
    return {"status": "agreed", "agreement": "exchange", "verdict": xa["verdict"],
            "confirmed": confirmed}


def overlaps(f, planted):
    if f.get("file") != planted["file"]:
        return False
    return not (f["line_end"] < planted["start"] or f["line_start"] > planted["end"])


def load_json(path):
    try:
        return json.loads(Path(path).read_text())
    except (OSError, json.JSONDecodeError):
        return None
