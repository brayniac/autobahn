#!/usr/bin/env python3
"""Inventory and build the experiment's inputs (AB-53).

  corpus.py mirror            fetch a bare mirror of every repository named by
                              an accepted attempt
  corpus.py inventory         count originals and real-defect sources
  corpus.py originals         eligible originals, in the seeded order
  corpus.py build SPEC.json   build one change (original or planted copy)

An original is an attempt whose newest review is accept, from a customer with
training_opt_in set, whose diff applies at its base commit. AB-49 added a
per-project override; export.sql says why it still reads the customer value. A change directory holds:

  tree/        single-commit repository of the changed tree, no remote
  change.diff  the base-to-change diff given to the reviewer
  handoff.md   the handoff with task and branch references removed (and, for a
               re-inserted real defect, the fix and its test removed)
  meta.json    origin, planted file and range, notes
"""

import json
import random
import re
import shutil
import tempfile
import sys
from pathlib import Path

from common import CHANGES, DATA, EXTRA_REMOTES, MIRRORS, git, load_attempts

SEED = 53
# Bound one review's cost: originals and real-defect sources with a larger
# stored diff are skipped.
MAX_DIFF = 100_000
SOURCE_SEED = 5301
# Some stored diffs lost trailing context lines, so their hunk headers count
# more lines than the hunk holds ("corrupt patch"); --recount trusts the body.
APPLY_FLAGS = ["--recount", "--whitespace=nowarn"]
TASK_REF = re.compile(r"\b[A-Z][A-Z0-9]{1,9}-\d+\b")
BRANCH_REF = re.compile(r"\b(?:task|attempt)/[A-Za-z0-9._/-]+")


def mirror_path(slug):
    return MIRRORS / (slug.replace("/", "__") + ".git")


def cmd_mirror():
    slugs = sorted({a["slug"] for a in load_attempts() if a["slug"] and a["latest"]})
    MIRRORS.mkdir(parents=True, exist_ok=True)
    for slug in slugs:
        m = mirror_path(slug)
        if not m.exists():
            git(["init", "--bare", "-q", str(m)])
        for i, src in enumerate([slug, *EXTRA_REMOTES.get(slug, [])]):
            name = f"r{i}"
            if git(["remote", "get-url", name], cwd=m, check=False).returncode != 0:
                git(["remote", "add", name, f"https://github.com/{src}.git"], cwd=m)
            p = git(["fetch", "-q", name, f"+refs/heads/*:refs/remotes/{name}/*",
                     "+refs/pull/*/head:refs/remotes/{0}/pull/*".format(name)],
                    cwd=m, check=False)
            print(slug, src, "ok" if p.returncode == 0 else p.stderr.strip()[:200])


def has_commit(slug, sha):
    m = mirror_path(slug)
    if git(["cat-file", "-e", f"{sha}^{{commit}}"], cwd=m, check=False).returncode == 0:
        return True
    # A branch deleted after merge can still be fetched by id from GitHub.
    for name in ("r0", "r1"):
        if git(["fetch", "-q", name, sha], cwd=m, check=False).returncode == 0:
            return True
    return False


def applies(a):
    """True if the attempt's diff applies cleanly at its base commit."""
    m = mirror_path(a["slug"])
    # A directory per call, so two processes can run this at once.
    DATA.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix="tmp-apply-", dir=DATA))
    tmp.rmdir()
    git(["worktree", "add", "-q", "--detach", str(tmp), a["base_commit"]], cwd=m)
    try:
        p = git(["apply", "--check", *APPLY_FLAGS, "-"], cwd=tmp,
                input=a["diff"], check=False)
        return p.returncode == 0, p.stderr.strip()[:200]
    finally:
        git(["worktree", "remove", "--force", str(tmp)], cwd=m, check=False)


def eligible(verbose=False):
    out = []
    for a in load_attempts():
        if a["latest"] != "accept" or not a["training_in"]:
            continue
        why = None
        # outcome "failed" with an accept review is kept: the doc's criterion is
        # "accepted attempts with a review" (a worker that exited non-zero after
        # committing still produced the change the review accepted).
        if not a["diff"]:
            why = "no diff"
        elif not a["slug"] or not mirror_path(a["slug"]).exists():
            why = "no repository"
        elif not has_commit(a["slug"], a["base_commit"]):
            why = "base commit missing"
        else:
            ok, err = applies(a)
            if not ok:
                why = "diff does not apply: " + err
        if verbose:
            print(f"{a['ref']:14} {a['id'][:8]} {len(a['diff'] or ''):7} {why or 'eligible'}")
        if why is None:
            out.append(a)
    return out


def cmd_inventory():
    rows = load_attempts()
    el = eligible(verbose=True)
    acc = [a for a in rows if a["latest"] == "accept" and a["training_in"]]
    print(f"\naccepted attempts with a review, training in: {len(acc)}")
    print(f"eligible originals (diff applies at base): {len(el)}")
    el_tasks = {a["ref"] for a in el}
    rej = [a for a in rows if a["latest"] == "reject" and a["training_in"] and a["ref"] in el_tasks]
    print(f"rejected attempts on tasks with an eligible accepted attempt: {len(rej)} "
          f"on {len({a['ref'] for a in rej})} tasks, "
          f"{sum(len(a['reviews'][-1]['findings']) for a in rej)} findings in their newest review")


def originals():
    return [a for a in _originals_all() if len(a["diff"]) <= MAX_DIFF]


def _originals_all():
    el = eligible()
    # One original per task: the newest accepted attempt.
    by_task = {}
    for a in el:
        if a["ref"] not in by_task or a["created_at"] > by_task[a["ref"]]["created_at"]:
            by_task[a["ref"]] = a
    order = sorted(by_task.values(), key=lambda a: a["id"])
    random.Random(SEED).shuffle(order)
    # Diffs over MAX_DIFF are skipped after the shuffle (in originals()), so
    # the order of the rest does not depend on the limit.
    return order


def sources():
    """Real-defect source tasks in seeded order: tasks with an original and a
    rejected attempt created before it. Defects are taken from them in this
    order; a task with no re-insertable defect is skipped.

    The shuffle is over every task with an eligible accepted attempt and any
    rejected attempt; the size limit and the created-before rule are applied
    after it, so they do not change the order of the rest."""
    orig = {a["ref"]: a for a in _originals_all()}
    rows = load_attempts()
    tasks = sorted({a["ref"] for a in rows
                    if a["latest"] == "reject" and a["training_in"] and a["ref"] in orig})
    random.Random(SOURCE_SEED).shuffle(tasks)
    out = []
    for t in tasks:
        if len(orig[t]["diff"]) > MAX_DIFF:
            continue
        rej = [a for a in rows if a["ref"] == t and a["latest"] == "reject"
               and a["created_at"] < orig[t]["created_at"]]
        if rej:
            out.append((t, orig[t], rej))
    return out


def cmd_sources():
    for t, o, rej in sources():
        print(t, "original", o["id"], "rejected before it:",
              [(a["id"], len(a["reviews"][-1]["findings"])) for a in rej])


def task_base_of(a, rows):
    """The base the task's work started from: follow attempts of the same task
    whose commit is this attempt's base (a fix-up of a rejected attempt), back
    to the first. Returns (base commit, ids of the attempts followed)."""
    by_commit = {}
    for r in rows:
        if r["commit_sha"] and r["ref"] == a["ref"]:
            by_commit.setdefault(r["commit_sha"], []).append(r)
    cur, seen, chain = a, {a["id"]}, []
    while True:
        prev = [p for p in by_commit.get(cur["base_commit"], []) if p["id"] not in seen]
        if not prev:
            return cur["base_commit"], chain
        cur = prev[0]
        seen.add(cur["id"])
        chain.append(cur["id"])


def diff_lines(diff):
    """{file: (added, touched)}: the new-side line numbers a unified diff
    adds, and those plus, for each deleted line, the new-side line where the
    deletion sits."""
    out, cur, n, header = {}, None, 0, True
    for line in diff.splitlines():
        if header and line.startswith("+++ "):
            cur = line[6:] if line.startswith("+++ b/") else None
            continue
        if line.startswith("diff "):
            cur, header = None, True
            continue
        if header and line.startswith(("--- ", "index ", "new file", "deleted file",
                                       "old mode", "new mode", "similarity", "rename")):
            continue
        m = re.match(r"@@ -\d+(?:,\d+)? \+(\d+)(?:,\d+)? @@", line)
        if m:
            n = int(m.group(1))
            header = False
            continue
        if cur is None or line.startswith("\\"):
            continue
        added, touched = out.setdefault(cur, (set(), set()))
        if line.startswith("+"):
            added.add(n)
            touched.add(n)
            n += 1
        elif line.startswith("-"):
            touched.add(n)
        else:
            n += 1
    return out


def split_patch(patch):
    """{file: the patch's lines for that file}."""
    out, cur = {}, None
    for line in patch.splitlines():
        if line.startswith("diff --git "):
            cur = None
        elif line.startswith("+++ b/"):
            cur = line[6:]
            out[cur] = []
        elif cur is not None:
            out[cur].append(line)
    return {f: "\n".join(v) for f, v in out.items()}


def added_text(body):
    """{new-side line number: text} for the lines one file's hunks add."""
    out, n = {}, 0
    for line in body.splitlines():
        m = re.match(r"@@ -\d+(?:,\d+)? \+(\d+)(?:,\d+)? @@", line)
        if m:
            n = int(m.group(1))
        elif line.startswith("+"):
            out[n] = line[1:]
            n += 1
        elif not line.startswith(("-", "\\")):
            n += 1
    return out


def planted_problems(change_diff, defect_patch, planted, omission=False, base_text=None):
    """Why a planted copy's defect is not in its reviewed diff ([] if it is).

    - Every line the defect patch adds must be a line the diff adds, or a
      line of the base's version of the file (`base_text(file)`, the defect
      undoing part of the change, which the reviewer sees as an edit the
      change did not make). Otherwise the defect's text sits in the base
      unchanged, where a reviewer of the diff is not shown it.
    - The planted range must touch a line the diff adds or deletes (or the
      line next to one), unless the copy is an omission: the change leaves
      out a line it needed, such as a guard it adds to two of three tools, so
      the planted line is one the diff does not touch.

    Lines the defect patch deletes are not checked one by one: deleting a
    base line shows in the diff as a deleted line, and deleting a line the
    change added (a removed regression test) leaves nothing in the diff."""
    probs = []
    have = diff_lines(change_diff)
    plines = {}
    for f, body in split_patch(defect_patch).items():
        plines[f] = body
    for f, (dadd, _) in diff_lines(defect_patch).items():
        missing = sorted(dadd - have.get(f, (set(), set()))[0])
        if missing and base_text is not None:
            base = set(base_text(f).splitlines())
            text = added_text(plines.get(f, ""))
            missing = [n for n in missing if text.get(n) not in base]
        if missing:
            probs.append(f"{f}: defect adds lines the diff does not: {missing[:5]}")
    touched = have.get(planted["file"], (set(), set()))[1]
    if not omission and not any(planted["start"] - 1 <= n <= planted["end"] + 1
                                for n in touched):
        probs.append(f"{planted['file']}:{planted['start']}-{planted['end']}: "
                     "planted range touches no line of the diff")
    return probs


def cmd_check():
    """Every built planted copy's defect must be in its reviewed diff
    (planted_problems). Returns the number of copies that fail."""
    bad = 0
    for meta_path in sorted(CHANGES.glob("*/meta.json")):
        meta = json.loads(meta_path.read_text())
        if meta.get("kind") != "planted":
            continue
        pl = meta["planted"]
        diff = (meta_path.parent / "change.diff").read_text()
        m = mirror_path(meta["repo"])
        base = meta.get("task_base") or meta["base_commit"]

        def base_text(f, m=m, base=base):
            r = git(["show", f"{base}:{f}"], cwd=m, check=False)
            return r.stdout if r.returncode == 0 else ""
        probs = planted_problems(diff, meta.get("defect_patch", ""), pl,
                                 meta.get("omission", False), base_text)
        bad += bool(probs)
        state = "NOT IN DIFF" if probs else (
            "in diff (omission)" if meta.get("omission") else "in diff")
        print(f"{meta['id']:18} {pl['file']}:{pl['start']}-{pl['end']} {state}")
        for p in probs:
            print("    " + p)
    return bad


def cmd_originals():
    for i, a in enumerate(originals()):
        print(i, a["ref"], a["id"], a["slug"], len(a["diff"]))


def sanitize_handoff(text, edits=()):
    """Apply each edit [old, new] (exact text, once), then remove task and
    branch references."""
    notes = []
    for old, new in edits:
        if text.count(old) != 1:
            raise SystemExit(f"handoff edit must match once: {old[:80]!r}")
        text = text.replace(old, new)
        notes.append({"removed": old, "replaced_with": new})
    n_task = len(TASK_REF.findall(text))
    n_branch = len(BRANCH_REF.findall(text))
    text = TASK_REF.sub("[ref]", text)
    text = BRANCH_REF.sub("[branch]", text)
    notes.append(f"replaced {n_task} task references and {n_branch} branch references")
    return text, notes


def cmd_build(spec_path):
    """Build one change from a spec:

    {"id": "c01", "attempt": "<attempt id>", "kind": "original" | "planted",
     "description": "neutral description of the change",
     "handoff_edits": [["exact old text", "replacement"], ...],
     "defect_patch": "path to a patch applied on top of the changed tree",
     "origin": "real" | "written", "class": "...",
     "planted": {"file": "...", "start": N, "end": N} (new-file numbering),
     "note": "per-copy note: source review and finding, file, hunk, test removed"}
    """
    spec = json.loads(Path(spec_path).read_text())
    atts = {a["id"]: a for a in load_attempts()}
    a = atts[spec["attempt"]]
    d = CHANGES / spec["id"]
    if d.exists():
        shutil.rmtree(d)
    d.mkdir(parents=True)
    m = mirror_path(a["slug"])
    work = d / "tree"
    git(["worktree", "prune"], cwd=m, check=False)
    git(["worktree", "add", "-q", "--detach", str(work), a["base_commit"]], cwd=m)
    git(["apply", *APPLY_FLAGS, "-"], cwd=work, input=a["diff"])
    if spec.get("defect_patch"):
        git(["apply", "--whitespace=nowarn", str(Path(spec["defect_patch"]).resolve())], cwd=work)
    git(["add", "-A"], cwd=work)
    # The reviewed diff runs from the task's base, not the attempt's: an
    # attempt that fixed up a rejected one starts at the rejected commit, and a
    # defect re-inserted from that rejected attempt would sit in the base and
    # outside the diff.
    rows = load_attempts()
    task_base, chain = task_base_of(a, rows)
    if not has_commit(a["slug"], task_base):
        raise SystemExit(f"task base {task_base} not in the mirror")
    diff = git(["diff", "--cached", "--no-color", task_base], cwd=work).stdout
    (d / "change.diff").write_text(diff)
    # Replace the worktree with a fresh single-commit repository: no remote, no
    # history, no link back to the mirror.
    files = git(["ls-files", "-z"], cwd=work).stdout.split("\0")
    fresh = d / "fresh"
    fresh.mkdir()
    for f in filter(None, files):
        src = work / f
        dst = fresh / f
        dst.parent.mkdir(parents=True, exist_ok=True)
        if src.is_symlink():
            dst.symlink_to(src.readlink())
        elif src.exists():
            shutil.copy2(src, dst)
    git(["worktree", "remove", "--force", str(work)], cwd=m)
    fresh.rename(work)
    env = {"GIT_AUTHOR_NAME": "reviewer", "GIT_AUTHOR_EMAIL": "reviewer@example.invalid",
           "GIT_COMMITTER_NAME": "reviewer", "GIT_COMMITTER_EMAIL": "reviewer@example.invalid",
           "GIT_AUTHOR_DATE": "2026-01-01T00:00:00Z", "GIT_COMMITTER_DATE": "2026-01-01T00:00:00Z",
           "PATH": "/usr/bin:/bin"}
    git(["init", "-q", "-b", "main"], cwd=work)
    git(["add", "-A"], cwd=work, env=env)
    git(["commit", "-q", "--no-verify", "-m", "change under review"], cwd=work, env=env)
    commit = git(["rev-parse", "HEAD"], cwd=work).stdout.strip()
    handoff, hnotes = sanitize_handoff(a["handoff"] or "", spec.get("handoff_edits", []))
    (d / "handoff.md").write_text(handoff)
    meta = {k: v for k, v in spec.items() if k not in ("defect_patch",)}
    meta.update({"ref": a["ref"], "repo": a["slug"], "base_commit": a["base_commit"],
                 "task_base": task_base, "chained_via": chain,
                 "commit_sha": commit, "handoff_notes": hnotes,
                 "diff_lines": diff.count("\n")})
    if spec.get("defect_patch"):
        meta["defect_patch"] = Path(spec["defect_patch"]).read_text()
    (d / "meta.json").write_text(json.dumps(meta, indent=2))
    if meta.get("kind") == "planted":
        probs = planted_problems(
            diff, meta.get("defect_patch", ""), meta["planted"], meta.get("omission", False),
            lambda f: git(["show", f"{task_base}:{f}"], cwd=m, check=False).stdout)
        if probs:
            raise SystemExit(f"{d}: defect not in the reviewed diff: " + "; ".join(probs))
    print(d, commit, meta["diff_lines"], "diff lines")


if __name__ == "__main__":
    cmd = sys.argv[1] if len(sys.argv) > 1 else ""
    if cmd == "mirror":
        cmd_mirror()
    elif cmd == "inventory":
        cmd_inventory()
    elif cmd == "originals":
        cmd_originals()
    elif cmd == "check":
        sys.exit(1 if cmd_check() else 0)
    elif cmd == "sources":
        cmd_sources()
    elif cmd == "build":
        cmd_build(sys.argv[2])
    else:
        print(__doc__)
        sys.exit(2)
