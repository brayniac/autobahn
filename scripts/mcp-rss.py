#!/usr/bin/env python3
"""Drive an autobahn-client MCP server on stdio with tool calls and record its RSS.

Starts BINARY as `--agent claude-code` with STATE_DIR and CONFIG, a dummy
token and an unreachable server (http://127.0.0.1:9), then for SECONDS calls
job_status (the listing), job_status for JOB, wait_job for JOB with a 1 s
timeout, and list_workers, in a loop. Exits with an error on the first
error reply, so every counted call succeeded. Samples the server's RSS with `ps` every
5 s and writes `t_s,rss_kb,calls` rows to OUT_CSV; the server's stderr goes to
OUT_CSV.stderr. Prints the call count, the first, largest and last RSS, and,
on macOS, the `footprint` summary taken before the server is stopped.

Point STATE_DIR at a copy holding only finished jobs: a client starts recovery
for a job whose supervisor lock is free, and it runs the job-directory sweep.

usage: mcp-rss.py BINARY STATE_DIR CONFIG SECONDS OUT_CSV JOB_ID
(AB-196; docs/journal/2026-12-13-client-memory-growth.md)
"""
import json
import os
import subprocess
import sys
import threading
import time

binary, state, config, secs, out_csv, job = sys.argv[1:7]
secs = float(secs)
env = dict(os.environ)
env.pop("AUTOBAHN_STATE_DIR", None)
env.update(AUTOBAHN_TOKEN="ab_test_not_a_token", AUTOBAHN_URL="http://127.0.0.1:9")
p = subprocess.Popen(
    [binary, "--agent", "claude-code", "--config", config, "--state-dir", state, "--repo", "/tmp"],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=open(out_csv + ".stderr", "w"),
    env=env,
)
next_id = 0


def call(method, params=None, notify=False):
    global next_id
    msg = {"jsonrpc": "2.0", "method": method}
    if params is not None:
        msg["params"] = params
    if not notify:
        next_id += 1
        msg["id"] = next_id
    p.stdin.write((json.dumps(msg) + "\n").encode())
    p.stdin.flush()
    if notify:
        return None
    while True:
        line = p.stdout.readline()
        if not line:
            raise SystemExit("server closed stdout")
        r = json.loads(line)
        if r.get("id") == next_id:
            return r


call(
    "initialize",
    {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "mcp-rss", "version": "0"}},
)
call("notifications/initialized", notify=True)

calls = 0
samples = []
stop = False


def sampler():
    while not stop:
        rss = subprocess.run(["ps", "-o", "rss=", "-p", str(p.pid)], capture_output=True, text=True).stdout.strip()
        samples.append((time.time(), int(rss or 0), calls))
        time.sleep(5)


t = threading.Thread(target=sampler, daemon=True)
t.start()
end = time.time() + secs
while time.time() < end:
    for name, args in (
        ("job_status", {}),
        ("job_status", {"job": job, "detail": "full"}),
        ("wait_job", {"job": job, "timeout_seconds": 1}),
        ("list_workers", {}),
    ):
        r = call("tools/call", {"name": name, "arguments": args})
        if r.get("error") or r["result"].get("isError"):
            stop = True
            p.kill()
            raise SystemExit(f"{name} failed: {r}")
        calls += 1
stop = True
t.join()
fp = ""
if sys.platform == "darwin":
    fp = subprocess.run(["footprint", "-p", str(p.pid)], capture_output=True, text=True).stdout
p.stdin.close()
p.wait(timeout=30)
with open(out_csv, "w") as f:
    f.write("t_s,rss_kb,calls\n")
    t0 = samples[0][0]
    for ts, rss, c in samples:
        f.write(f"{ts - t0:.0f},{rss},{c}\n")
print("calls", calls)
print("rss_kb first/max/last", samples[0][1], max(s[1] for s in samples), samples[-1][1])
print("\n".join(l for l in fp.splitlines() if "ootprint" in l))
