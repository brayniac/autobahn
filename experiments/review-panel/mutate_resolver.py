#!/usr/bin/env python3
"""Mutation check for test_panel's resolver and planted-check tests (AB-53).

Applies each mutation to a copy of panel.py in a temporary directory, runs
the tests there, and reports whether they failed (they should).
"""

import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
MUTATIONS = {
    "ambiguous suffix accepted": ("panel.py", 'return hits[0] if len(hits) == 1 else None',
                                  'return hits[0] if hits else None'),
    "no suffix match": ("panel.py", 'hits = [f for f in files if f.endswith("/" + path)]', 'hits = []'),
    "suffix not bounded by a separator": ("panel.py", 'f.endswith("/" + path)', 'f.endswith(path)'),
    "root path not tried": ("panel.py", '    if path in files:\n        return path\n', ''),
    "line not checked": ("panel.py", 'if 1 <= int(line) <= len((tree / rel).read_bytes().splitlines()):',
                         'if True:'),
    "defect lines not checked": ("corpus.py", "        if missing:\n            probs.append", "        if False:\n            probs.append"),
    "base text not consulted": ("corpus.py", "            missing = [n for n in missing if text.get(n) not in base]", "            pass"),
    "omission not exempt": ("corpus.py", "    if not omission and not any(", "    if not any("),
    "range rule dropped": ("corpus.py", "    if not omission and not any(planted[\"start\"] - 1 <= n <= planted[\"end\"] + 1", "    if False and not any(planted[\"start\"] - 1 <= n <= planted[\"end\"] + 1"),
    "deletions not counted as touched": ("corpus.py", "        elif line.startswith(\"-\"):\n            touched.add(n)", "        elif line.startswith(\"-\"):\n            pass"),
    "header lines skipped inside a hunk": ("corpus.py", "        if header and line.startswith((\"--- \", \"index \"", "        if line.startswith((\"--- \", \"index \""),
    "added lines read as headers": ("corpus.py", "        if header and line.startswith(\"+++ \"):", "        if line.startswith(\"+++ \"):"),
}


def main():
    base = subprocess.run([sys.executable, "-m", "unittest", "test_panel"], cwd=HERE,
                          capture_output=True, text=True)
    if base.returncode != 0:
        print("tests fail without a mutation; fix them first")
        return 1
    failed_all = True
    for name, (target, old, new) in MUTATIONS.items():
        src = (HERE / target).read_text()
        if src.count(old) != 1:
            print(f"{name}: pattern not found once")
            failed_all = False
            continue
        with tempfile.TemporaryDirectory() as d:
            for f in ("common.py", "corpus.py", "panel.py", "test_panel.py"):
                shutil.copy(HERE / f, Path(d) / f)
            (Path(d) / target).write_text(src.replace(old, new))
            p = subprocess.run([sys.executable, "-m", "unittest", "test_panel"], cwd=d,
                               capture_output=True, text=True)
            red = p.returncode != 0
            print(f"{name}: {'tests failed (good)' if red else 'TESTS PASSED (mutation survived)'}")
            failed_all &= red
    return 0 if failed_all else 1


if __name__ == "__main__":
    sys.exit(main())
