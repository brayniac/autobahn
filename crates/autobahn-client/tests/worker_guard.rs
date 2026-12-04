//! A client started with AUTOBAHN_WORKER set (by dispatch) refuses the tools
//! that take or give up the task's lease. Runs the real binary over stdio.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

/// Start the client, send each `(tool, arguments)` call, and return each
/// call's response (`result`).
fn run(worker: Option<&str>, calls: &[(&str, Value)]) -> Vec<Value> {
    run_with(worker, "", calls).1
}

/// Like `run`, with the client.toml text `config`; also returns the
/// `instructions` string from the initialize response.
fn run_with(worker: Option<&str>, config: &str, calls: &[(&str, Value)]) -> (String, Vec<Value>) {
    let tmp = tempfile::tempdir().unwrap();
    let config_path = tmp.path().join("client.toml");
    std::fs::write(&config_path, config).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_autobahn-client"));
    cmd.args(["--agent", "test", "--token", "t"])
        // Nothing listens here, so a call that gets past the guard fails
        // with a connection error rather than the guard's.
        .args(["--server", "http://127.0.0.1:9"])
        // ...after 100 ms of retries, not the 60 s a session gets.
        .env("AUTOBAHN_TEST_RETRY_BUDGET_MS", "100")
        .arg("--config")
        .arg(&config_path)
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
    let instructions = recv(0)["instructions"].as_str().unwrap_or("").to_string();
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
    (instructions, out)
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

const CONFIG: &str = r#"
dispatch_policy = "POLICYTEXT after one rejection, dispatch to claude"

[workers.pi-local]
agent = "pi"
model = "qwen"
billing = "local"
headless = true
command = ["true"]
notes = "NOTESTEXT good at small edits"
"#;

/// The instructions hold no client.toml content (they cannot be replaced
/// after `initialize`); `list_workers` returns the workers and the policy.
#[test]
fn initialize_instructions_send_a_non_worker_to_list_workers() {
    let (s, r) = run_with(None, CONFIG, &[("list_workers", json!({}))]);
    for want in ["When to dispatch", "call list_workers"] {
        assert!(s.contains(want), "{want} missing: {s}");
    }
    for not in ["pi-local", "NOTESTEXT", "POLICYTEXT"] {
        assert!(!s.contains(not), "{not} present: {s}");
    }
    let t = text(&r[0]);
    for want in ["pi-local", "NOTESTEXT", "POLICYTEXT"] {
        assert!(t.contains(want), "{want} missing from list_workers: {t}");
    }
    let (s, _) = run_with(Some("job-1"), CONFIG, &[]);
    assert!(s.contains("headless worker"), "{s}");
    for not in ["When to dispatch", "pi-local", "NOTESTEXT", "POLICYTEXT"] {
        assert!(!s.contains(not), "{not} present: {s}");
    }
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;
