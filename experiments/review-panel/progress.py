#!/usr/bin/env python3
"""Show what in-flight reviewers are doing (AB-53).

  progress.py BATCH        tool-call count and last tool call per running job
"""

import json
import sys

from common import RUNS


def main():
    root = RUNS / sys.argv[1]
    for out in sorted(root.glob("*/run*/*/run.stdout.jsonl")):
        job = out.parent
        if (job / "result.json").exists():
            continue
        n, last = 0, None
        for line in out.read_text(errors="replace").splitlines():
            try:
                e = json.loads(line)
            except json.JSONDecodeError:
                continue
            if e.get("type") == "assistant":
                for c in e["message"].get("content", []):
                    if c.get("type") == "tool_use":
                        n += 1
                        last = (c["name"], json.dumps(c["input"])[:160])
        print(job.relative_to(root), n, last)


if __name__ == "__main__":
    main()
