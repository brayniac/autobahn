//! `autobahn-client notices` as a hook runs it: the binary, its environment
//! and stdin (AB-78).

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use autobahn_client::dispatch::Job;
use autobahn_client::jobfiles::{self, End, LOCK_FILE, Layout, Phase, State};
use serde_json::json;

/// Write a job record for a job that timed out.
fn timed_out_job(state_dir: &Path, id: &str, task: &str) {
    let layout = Layout::new(state_dir);
    let ctl = layout.ctl(id);
    std::fs::create_dir_all(&ctl).unwrap();
    std::fs::write(ctl.join(LOCK_FILE), b"").unwrap();
    let job: Job = serde_json::from_value(json!({
        "id": id, "task": task, "worker": "claude-opus", "agent": "claude-code",
        "model": null, "billing": "subscription", "state": "failed", "branch": "b",
        "base": "HEAD", "warnings": [], "worktree": "/w", "cleaned_up": false,
        "repo": "/r", "log": "/l", "exit_code": null,
        "error": "worker timed out after 60s", "code": null, "handoff": null,
        "base_commit": "abc", "attempt": "att-1",
    }))
    .unwrap();
    let mut st = State::new(job, "ready".into(), "w".into());
    st.phase = Phase::Done;
    st.end = Some(End::TimedOut);
    jobfiles::write_state(&ctl, &mut st, false).unwrap();
}

/// Run `notices` with `args`, `stdin` on its stdin, and `AUTOBAHN_WORKER`
/// set to `worker` (unset for `None`). Returns the exit code and stdout.
fn run(state_dir: &Path, args: &[&str], stdin: &str, worker: Option<&str>) -> (i32, String) {
    run_with(state_dir, args, stdin, worker, None)
}

/// [`run`], with `AUTOBAHN_SESSION` set to `session` (unset for `None`).
fn run_with(
    state_dir: &Path,
    args: &[&str],
    stdin: &str,
    worker: Option<&str>,
    session: Option<&str>,
) -> (i32, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_autobahn-client"));
    cmd.arg("notices")
        .args(args)
        .arg("--state-dir")
        .arg(state_dir)
        .env_remove("AUTOBAHN_WORKER")
        .env_remove("AUTOBAHN_SESSION")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(w) = worker {
        cmd.env("AUTOBAHN_WORKER", w);
    }
    if let Some(v) = session {
        cmd.env("AUTOBAHN_SESSION", v);
    }
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn a_dispatched_worker_gets_no_notices_and_consumes_none() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    timed_out_job(dir, "j1", "AB-1");
    let stop = r#"{"session_id":"s1","hook_event_name":"Stop","stop_hook_active":false}"#;
    let prompt = r#"{"session_id":"s1","hook_event_name":"UserPromptSubmit","prompt":"hi"}"#;

    // In a worker: nothing printed, for the plain command and each hook.
    for (args, input) in [
        (&["--session", "s1"][..], ""),
        (&["--hook", "claude"][..], stop),
        (&["--hook", "claude"][..], prompt),
    ] {
        let (code, out) = run(dir, args, input, Some("job-x"));
        assert_eq!((code, out.as_str()), (0, ""), "{args:?} in a worker");
    }
    assert!(
        !dir.join("notices").exists(),
        "a worker's call wrote a seen-marker"
    );

    // The same calls from a lead print the notice, once per session.
    let (code, out) = run(dir, &["--hook", "claude"], stop, None);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["decision"], "block", "{out}");
    let reason = v["reason"].as_str().unwrap();
    for want in [
        "AB-1",
        "timed_out",
        "attempt att-1",
        "job_status",
        "release",
    ] {
        assert!(reason.contains(want), "{want:?} missing from {reason}");
    }
    let (code, out) = run(dir, &["--hook", "claude"], prompt, None);
    assert_eq!((code, out.as_str()), (0, ""), "s1 was told twice");
    let (code, out) = run(dir, &["--session", "s2"], "", None);
    assert_eq!(code, 0);
    assert!(out.contains("AB-1 job j1"), "{out}");
}

#[test]
fn a_stop_already_continued_by_a_stop_hook_ends_and_consumes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    timed_out_job(dir, "j1", "AB-2");
    let active = r#"{"session_id":"s1","hook_event_name":"Stop","stop_hook_active":true}"#;
    let (code, out) = run(dir, &["--hook", "claude"], active, None);
    assert_eq!((code, out.as_str()), (0, ""), "blocked a continued stop");
    // The notice waits for the next event in that session.
    let prompt = r#"{"session_id":"s1","hook_event_name":"UserPromptSubmit","prompt":"hi"}"#;
    let (code, out) = run(dir, &["--hook", "claude"], prompt, None);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let ctx = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(ctx.contains("AB-2 job j1"), "{out}");
}

#[test]
fn a_hook_keys_the_marker_on_its_own_session_id_over_autobahn_session() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    timed_out_job(dir, "j1", "AB-3");
    for sid in ["s1", "s2"] {
        let input = format!(r#"{{"session_id":"{sid}","hook_event_name":"UserPromptSubmit"}}"#);
        let (code, out) = run_with(dir, &["--hook", "claude"], &input, None, Some("shared"));
        assert_eq!(code, 0);
        assert!(
            out.contains("AB-3 job j1"),
            "{sid} missed the notice: {out:?}"
        );
    }
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;
