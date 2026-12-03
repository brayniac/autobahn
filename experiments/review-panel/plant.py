#!/usr/bin/env python3
"""Write a planted defect as a patch on top of an original (AB-53).

  plant.py start ORIGINAL COPY   copy ORIGINAL's tree to $AB53_DATA/work/COPY
  (edit the copy: insert the defect, remove its regression test)
  plant.py finish COPY           write $AB53_DATA/patches/COPY.patch and print
                                 each changed file's new-side line ranges

The planted range recorded in the copy's spec is in the new file's numbering
of the built copy; corpus.py build re-applies the patch, so the ranges printed
here are the ones the copy has.
"""

import re
import shutil
import sys

from common import CHANGES, DATA, git

WORK = DATA / "work"
PATCHES = DATA / "patches"


def start(orig, copy):
    dst = WORK / copy
    if dst.exists():
        shutil.rmtree(dst)
    shutil.copytree(CHANGES / orig / "tree", dst, symlinks=True)
    print(dst)


def finish(copy):
    w = WORK / copy
    PATCHES.mkdir(parents=True, exist_ok=True)
    git(["add", "-A"], cwd=w)
    patch = git(["diff", "--cached", "--no-color", "-U3"], cwd=w).stdout
    (PATCHES / f"{copy}.patch").write_text(patch)
    print(PATCHES / f"{copy}.patch")
    # New-side ranges of added lines, and deletion points, per file.
    cur = None
    new_line = 0
    header = True
    for line in patch.splitlines():
        if line.startswith("diff "):
            cur, header = None, True
            continue
        if header and line.startswith("+++ "):
            cur = line[6:] if line.startswith("+++ b/") else None
            continue
        m = re.match(r"@@ -\d+(?:,\d+)? \+(\d+)(?:,\d+)? @@", line)
        if m:
            new_line = int(m.group(1))
            header = False
            continue
        if cur is None or header or line.startswith("\\"):
            continue
        if line.startswith("+"):
            print(f"  {cur}: added line {new_line}")
            new_line += 1
        elif line.startswith("-"):
            print(f"  {cur}: deleted before new line {new_line} (after {new_line - 1})")
        else:
            new_line += 1


if __name__ == "__main__":
    if sys.argv[1] == "start":
        start(sys.argv[2], sys.argv[3])
    elif sys.argv[1] == "finish":
        finish(sys.argv[2])
