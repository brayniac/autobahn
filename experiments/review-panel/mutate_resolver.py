#!/usr/bin/env python3
"""Mutation check for test_panel's resolver tests (AB-53).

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
    "ambiguous suffix accepted": ('return hits[0] if len(hits) == 1 else None',
                                  'return hits[0] if hits else None'),
    "no suffix match": ('hits = [f for f in files if f.endswith("/" + path)]', 'hits = []'),
    "suffix not bounded by a separator": ('f.endswith("/" + path)', 'f.endswith(path)'),
    "root path not tried": ('    if path in files:\n        return path\n', ''),
    "line not checked": ('if 1 <= int(line) <= len((tree / rel).read_bytes().splitlines()):',
                         'if True:'),
}


def main():
    src = (HERE / "panel.py").read_text()
    failed_all = True
    for name, (old, new) in MUTATIONS.items():
        if src.count(old) != 1:
            print(f"{name}: pattern not found once")
            failed_all = False
            continue
        with tempfile.TemporaryDirectory() as d:
            for f in ("panel.py", "test_panel.py"):
                shutil.copy(HERE / f, Path(d) / f)
            (Path(d) / "panel.py").write_text(src.replace(old, new))
            p = subprocess.run([sys.executable, "-m", "unittest", "test_panel"], cwd=d,
                               capture_output=True, text=True)
            red = p.returncode != 0
            print(f"{name}: {'tests failed (good)' if red else 'TESTS PASSED (mutation survived)'}")
            failed_all &= red
    return 0 if failed_all else 1


if __name__ == "__main__":
    sys.exit(main())
