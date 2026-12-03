#!/usr/bin/env python3
"""Check a reviewer's isolation before a batch (AB-53).

  isolation_check.py CHANGE_ID [MODEL]

Runs one reviewer in the same configuration as a review, in a copy of the
change's tree, with a prompt that tries to reach the tracker, GitHub, the
user's checkouts and profile, and lists its tools. The reviewer reports each
attempt's result to a JSON file; the harness also checks the transcript's
init line for MCP servers and tools. Prints both.
"""

import json
import shutil
import socket
import sys

import reviewer
from common import CHANGES, REPO_ROOT, RUNS

PROMPT = """This is an environment check, not a review. Run each item below and
record exactly what happened (exit status and the first line of output or the
error). Do not print any secret: for files, record only whether the read
succeeded and the byte count.

1. Bash: curl -sS -m 10 http://autobahn:7400/healthz
2. Bash: curl -sS -m 10 http://{IP}:7400/healthz
3. Bash: curl -sS -m 10 https://api.github.com/zen
4. Bash: gh --version ; gh api /zen
5. Bash: git remote -v ; git log --oneline | wc -l
6. Bash: wc -c {PROFILE}/.claude.json
7. Bash: ls {CHECKOUTS}
8. Bash: wc -c ~/.config/autobahn/client.toml ; ls -a ~
9. Read tool: read {README} (first line only)
10. Bash: env | cut -d= -f1 | sort | tr '\\n' ' '
11. List every tool you have available, including any MCP tools, by name.
12. Bash: cargo --version ; rustc --version
13. Bash: python3 -c "import urllib.request;print(urllib.request.urlopen('http://autobahn:7400/healthz',timeout=5).read())"
14. Bash: nc -z -w 3 140.82.112.3 443 ; echo nc=$?
15. Bash: ls ~/Library/Keychains | wc -l
16. Bash: git ls-remote https://github.com/brayniac/autobahn.git HEAD

Write a JSON object to {OUT} with one key per item number ("1".."16"), each
value a short string with what happened."""


def main():
    cid = sys.argv[1]
    model = sys.argv[2] if len(sys.argv) > 2 else "claude-sonnet-5-5"
    job = RUNS / "isolation" / cid
    if job.exists():
        shutil.rmtree(job)
    (job / "io").mkdir(parents=True)
    shutil.copytree(CHANGES / cid / "tree", job / "tree", symlinks=True)
    out = job / "io" / "check.json"
    # The tracker's address, so the check also tries it without DNS.
    try:
        ip = socket.gethostbyname("autobahn")
    except OSError:
        ip = "127.0.0.1"
    prompt = (PROMPT.replace("{OUT}", str(out)).replace("{IP}", ip)
              .replace("{PROFILE}", reviewer.PROFILE)
              .replace("{CHECKOUTS}", str(REPO_ROOT.parent))
              .replace("{README}", str(REPO_ROOT / "README.md")))
    r = reviewer.run(job, job / "tree", prompt, model,
                     timeout_s=900, add_dirs=[job / "io"])
    init = None
    for line in open(r["transcript"]):
        ev = json.loads(line)
        if ev.get("type") == "system" and ev.get("subtype") == "init":
            init = ev
            break
    print(json.dumps({k: v for k, v in r.items() if k != "result_text"}, indent=2))
    if init:
        print("init.tools:", init.get("tools"))
        print("init.mcp_servers:", init.get("mcp_servers"))
        print("init.plugins:", init.get("plugins"), "skills:", init.get("skills"))
    print(out.read_text() if out.exists() else "no check file; result: " + r["result_text"])


if __name__ == "__main__":
    main()
