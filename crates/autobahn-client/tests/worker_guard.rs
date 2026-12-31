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
    run_with_env(worker, config, &[], calls)
}

/// Like `run_with`, with `extra_env` set on the client's process.
fn run_with_env(
    worker: Option<&str>,
    config: &str,
    extra_env: &[(&str, &str)],
    calls: &[(&str, Value)],
) -> (String, Vec<Value>) {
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
    for (k, v) in extra_env {
        cmd.env(k, v);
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
        ("complete", json!({"task": "WEB-1", "summary": "s"})),
        ("cancel_job", json!({"job": "job-2"})),
        ("record_lead_usage", json!({"project": "WEB"})),
        ("list_workers", json!({})),
        ("job_status", json!({})),
    ]
}

/// The tools docs/design.md says a worker's client refuses; review_attempt
/// and select_attempt have tests of their own below. complete, cancel_job
/// and record_lead_usage were added for AB-4316, which checks that a switch
/// turns off all it is documented to.
#[test]
fn a_dispatched_worker_cannot_pickup_checkpoint_or_dispatch() {
    let r = run(Some("job-1"), &calls());
    let refused = [
        "pickup",
        "checkpoint",
        "dispatch",
        "complete",
        "cancel_job",
        "record_lead_usage",
    ];
    for (i, tool) in refused.iter().enumerate() {
        let t = text(&r[i]);
        assert_eq!(r[i]["isError"], true, "{tool}: {t}");
        assert!(
            t.contains("started by dispatch") && t.contains(tool) && t.contains("job-1"),
            "{tool}: {t}"
        );
    }
    // Read-only tools that need no project or server still work.
    for i in [6, 7] {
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

/// A `review_attempt` call naming a reviewer agent that has no transcript
/// under the profile. The guard's refusal must come first: a call that gets
/// past it fails looking for the transcript, not with the guard's words.
fn review_calls() -> Vec<(&'static str, Value)> {
    vec![(
        "review_attempt",
        json!({
            "task": "WEB-1",
            "attempt": "6b000000-1-0",
            "verdict": "accept",
            "reviewer_agent_id": "no-such-agent",
        }),
    )]
}

#[test]
fn a_dispatched_worker_cannot_review_an_attempt() {
    // No transcript exists under projects/, so a call that gets past the guard
    // fails looking for agent-no-such-agent.jsonl; and nothing listens on port
    // 9, so a call that reaches the server fails connecting.
    let empty = tempfile::tempdir().unwrap();
    let profile = empty.path().to_path_buf();
    std::fs::create_dir(profile.join("projects")).unwrap();
    let calls = review_calls();
    let (_, r) = run_with_env(
        Some("job-1"),
        "",
        &[("CLAUDE_CONFIG_DIR", profile.to_str().unwrap())],
        &calls,
    );
    let t = text(&r[0]);
    assert_eq!(r[0]["isError"], true, "{t}");
    assert!(
        t.contains("started by dispatch") && t.contains("review_attempt") && t.contains("job-1"),
        "{t}"
    );
    // No transcript was read and no request was made.
    assert!(
        !t.contains("no-such-agent") && !t.contains("connection"),
        "{t}"
    );
}

/// With the variable unset or empty, `review_attempt` reaches the code
/// behind the guard: it fails reading a transcript that is not there, not
/// with the guard's refusal.
#[test]
fn without_the_variable_review_attempt_is_not_refused() {
    let empty = tempfile::tempdir().unwrap();
    let profile = empty.path().to_path_buf();
    std::fs::create_dir(profile.join("projects")).unwrap();
    let calls = review_calls();
    for worker in [None, Some("")] {
        let (_, r) = run_with_env(
            worker,
            "",
            &[("CLAUDE_CONFIG_DIR", profile.to_str().unwrap())],
            &calls,
        );
        let t = text(&r[0]);
        assert_eq!(r[0]["isError"], true, "AUTOBAHN_WORKER={worker:?}: {t}");
        assert!(
            !t.contains("started by dispatch")
                && t.contains("no transcript")
                && t.contains("no-such-agent"),
            "AUTOBAHN_WORKER={worker:?}: {t}"
        );
    }
}

fn select_calls() -> Vec<(&'static str, Value)> {
    vec![(
        "select_attempt",
        json!({
            "group": "g19a2b3c4-100-1-0a1b2c3d",
            "chosen": null,
            "reason": "neither passed",
            "model": "claude-opus-5-5",
        }),
    )]
}

#[test]
fn a_dispatched_worker_cannot_select_an_attempt() {
    let r = run(Some("job-1"), &select_calls());
    let t = text(&r[0]);
    assert_eq!(r[0]["isError"], true, "{t}");
    assert!(
        t.contains("started by dispatch") && t.contains("select_attempt") && t.contains("job-1"),
        "{t}"
    );
    assert!(!t.contains("connection"), "{t}");
}

#[test]
fn without_the_variable_select_attempt_is_not_refused() {
    let r = run(None, &select_calls());
    let t = text(&r[0]);
    assert_eq!(r[0]["isError"], true, "{t}");
    assert!(!t.contains("started by dispatch"), "{t}");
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
