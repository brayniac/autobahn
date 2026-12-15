#!/usr/bin/env python3
"""Capture the autobahn /mcp fixtures in this directory from a scratch server.

    python3 tests/fixtures/autobahn/capture.py [AUTOBAHN_SERVER]

Starts AUTOBAHN_SERVER (default: autobahn-server on PATH) on a scratch
database in a temporary directory, creates the user `alice`, the customer
`example` and the project NET, and writes each raw response body named in
README.md to this directory. Nothing outside the temporary directory is
touched, and the server is stopped at the end.
"""

import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
SERVER = sys.argv[1] if len(sys.argv) > 1 else "autobahn-server"


def run(db, *args):
    out = subprocess.run(
        [SERVER, "--db", db, *args], check=True, capture_output=True, text=True
    )
    return out.stdout


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Mcp:
    def __init__(self, url, token):
        self.url = url
        self.token = token
        self.session = None
        self.id = 0

    def post(self, message):
        headers = {
            "Authorization": f"Bearer {self.token}",
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
        }
        if self.session:
            headers["Mcp-Session-Id"] = self.session
        req = urllib.request.Request(
            self.url, data=json.dumps(message).encode(), headers=headers
        )
        with urllib.request.urlopen(req) as r:
            if self.session is None:
                self.session = r.headers.get("mcp-session-id")
            return r.status, r.read().decode()

    def request(self, method, params):
        self.id += 1
        status, body = self.post(
            {"jsonrpc": "2.0", "id": self.id, "method": method, "params": params}
        )
        assert status == 200, (method, status, body)
        return body

    def call(self, name, arguments):
        return self.request("tools/call", {"name": name, "arguments": arguments})


def result(body):
    """The JSON-RPC result in an SSE body."""
    for line in body.splitlines():
        if line.startswith("data: {"):
            return json.loads(line[len("data: ") :])["result"]
    raise ValueError(body)


def structured(body):
    r = result(body)
    assert not r.get("isError"), body
    return r["structuredContent"]


def save(name, body):
    with open(os.path.join(HERE, name), "w") as f:
        f.write(body)


def main():
    scratch = tempfile.mkdtemp()
    server = None
    try:
        db = os.path.join(scratch, "autobahn.db")
        run(db, "user-add", "--name", "Alice", "alice")
        run(db, "customer-add", "--name", "Example", "example")
        run(db, "member-add", "example", "alice")
        token = run(db, "token-create", "--agent", "agent", "alice").split()[-1]
        port = free_port()
        server = subprocess.Popen(
            [SERVER, "--db", db, "serve", "--listen", f"127.0.0.1:{port}"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        mcp = Mcp(f"http://127.0.0.1:{port}/mcp", token)
        for _ in range(100):
            try:
                body = mcp.request(
                    "initialize",
                    {
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "clientInfo": {"name": "capture", "version": "0"},
                    },
                )
                break
            except (urllib.error.URLError, ConnectionError):
                time.sleep(0.1)
        else:
            raise SystemExit("the server did not start")
        save("initialize.sse", body)
        status, _ = mcp.post({"jsonrpc": "2.0", "method": "notifications/initialized"})
        assert status == 202, status

        structured(
            mcp.call(
                "create_project",
                {"customer": "example", "key": "NET", "name": "netstack"},
            )
        )

        first = {
            "project": "NET",
            "title": "research: fixture capture (test task, ignore)",
            "body": "Fixture capture for match post and match feedback. Test task; "
            "it is completed or canceled at once.\n\n"
            "https://arxiv.org/abs/2612.99901",
            "acceptance": "Labelled relevant or not-relevant and moved to done, "
            "with a one-sentence summary.",
            "state": "ready",
            "priority": 3,
            "labels": ["research-flag", "research-test"],
        }
        body = mcp.call("create_task", first)
        save("create_task.sse", body)
        ref = structured(body)["ref"]

        save("get_task_ready.sse", mcp.call("get_task", {"task": ref}))
        save(
            "search_tasks.sse",
            mcp.call(
                "search_tasks",
                {
                    "project": "NET",
                    "query": "2612.99901",
                    "label": "research-flag",
                    "open_only": False,
                    "detail": "full",
                },
            ),
        )
        save(
            "update_labels.sse",
            mcp.call(
                "update_task",
                {"task": ref, "labels": ["relevant", "research-flag", "research-test"]},
            ),
        )
        save("get_task_missing.sse", mcp.call("get_task", {"task": "NET-99999"}))

        structured(mcp.call("claim_task", {"task": ref, "lease_minutes": 5}))
        structured(
            mcp.call(
                "complete_task",
                {
                    "task": ref,
                    "summary": "Fixture capture: bears on the fetch problem through "
                    "its paging scheme (test answer).",
                },
            )
        )
        save("get_task_done_relevant.sse", mcp.call("get_task", {"task": ref}))

        second = dict(
            first,
            title="research: fixture capture, second (test task, ignore)",
            body="Fixture capture. Test task; canceled at once.\n\n"
            "https://arxiv.org/abs/2612.99902",
            acceptance="x",
        )
        ref2 = structured(mcp.call("create_task", second))["ref"]
        structured(mcp.call("update_task", {"task": ref2, "state": "canceled"}))
        save("get_task_canceled.sse", mcp.call("get_task", {"task": ref2}))

        version = result(open(os.path.join(HERE, "initialize.sse")).read())
        print(
            "captured from",
            version["serverInfo"]["name"],
            version["serverInfo"]["version"],
            "as",
            ref,
            ref2,
        )
    finally:
        if server:
            server.terminate()
            server.wait()
        shutil.rmtree(scratch)


if __name__ == "__main__":
    main()
