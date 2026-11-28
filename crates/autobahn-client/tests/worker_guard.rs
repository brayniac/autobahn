//! A client started with AUTOBAHN_WORKER set (by dispatch) refuses the tools
//! that take or give up the task's lease. Runs the real binary over stdio.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

/// Start the client, send each `(tool, arguments)` call, and return each
/// call's response (`result`).
fn run(worker: Option<&str>, calls: &[(&str, Value)]) -> Vec<Value> {
    let tmp = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_autobahn-client"));
    cmd.args(["--agent", "test", "--token", "t"])
        // Nothing listens here, so a call that gets past the guard fails
        // with a connection error rather than the guard's.
        .args(["--server", "http://127.0.0.1:9"])
        .arg("--config")
        .arg(tmp.path().join("none.toml"))
        .arg("--state-dir")
        .arg(tmp.path().join("state"))
        .arg("--repo")
        .arg(tmp.path())
        .env_remove("AUTOBAHN_WORKER")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(w) = worker {
        cmd.env("AUTOBAHN_WORKER", w);
    }
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut send = |v: Value| writeln!(stdin, "{v}").unwrap();
    let mut recv = |id: u64| loop {
        let mut line = String::new();
        assert!(stdout.read_line(&mut line).unwrap() > 0, "client exited");
        let v: Value = serde_json::from_str(&line).unwrap();
        if v["id"] == id {
            return v["result"].clone();
        }
    };
    send(
        json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
        "protocolVersion":"2025-03-26","capabilities":{},
        "clientInfo":{"name":"test","version":"0"}}}),
    );
    recv(0);
    send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    let mut out = Vec::new();
    for (i, (tool, args)) in calls.iter().enumerate() {
        let id = i as u64 + 1;
        send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":tool,"arguments":args}}));
        out.push(recv(id));
    }
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    out
}

fn text(r: &Value) -> String {
    r.to_string()
}

fn calls() -> Vec<(&'static str, Value)> {
    vec![
        ("pickup", json!({"task": "WEB-1"})),
        ("checkpoint", json!({"task": "WEB-1", "body": "## Goal\nx"})),
        ("dispatch", json!({"task": "WEB-1", "worker": "w"})),
        ("list_workers", json!({})),
        ("job_status", json!({})),
    ]
}

#[test]
fn a_dispatched_worker_cannot_pickup_checkpoint_or_dispatch() {
    let r = run(Some("job-1"), &calls());
    for (i, tool) in ["pickup", "checkpoint", "dispatch"].iter().enumerate() {
        let t = text(&r[i]);
        assert_eq!(r[i]["isError"], true, "{tool}: {t}");
        assert!(
            t.contains("started by dispatch") && t.contains(tool) && t.contains("job-1"),
            "{tool}: {t}"
        );
    }
    // Read-only tools that need no project or server still work.
    for i in [3, 4] {
        assert_ne!(r[i]["isError"], true, "{}", text(&r[i]));
    }
}

#[test]
fn without_the_variable_the_guard_does_not_fire() {
    let r = run(None, &calls()[..3]);
    for v in r {
        assert!(!text(&v).contains("started by dispatch"), "{}", text(&v));
    }
}
