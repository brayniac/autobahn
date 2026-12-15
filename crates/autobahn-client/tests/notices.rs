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
    timed_out_job_of(state_dir, id, task, Some(PROFILE))
}

/// The profile the hook runs in, unless a test says otherwise.
const PROFILE: &str = "/profiles/lead";

/// [`timed_out_job`], dispatched from `profile` (`None`: a record written by
/// a client before AB-123, with no dispatcher).
fn timed_out_job_of(state_dir: &Path, id: &str, task: &str, profile: Option<&str>) {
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
    st.dispatcher = profile.map(|p| jobfiles::DispatcherId {
        profile: p.into(),
        client_config: None,
        session: None,
        socket: None,
    });
    jobfiles::write_state(&ctl, &mut st, false).unwrap();
}

/// Record that a client of `profile` returned the job's done state to its
/// caller through `wait_job` or `job_status` (AB-99).
fn mark_reported(state_dir: &Path, id: &str, profile: &str) {
    let layout = Layout::new(state_dir);
    let ctl = layout.ctl(id);
    let mut st = jobfiles::read_state(&ctl).unwrap();
    st.reported_profiles.insert(profile.to_string());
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
    run_as(PROFILE, state_dir, args, stdin, worker, session)
}

/// [`run_with`], in the Claude Code profile `profile` (`CLAUDE_CONFIG_DIR`).
fn run_as(
    profile: &str,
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
        .env("CLAUDE_CONFIG_DIR", profile)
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
fn a_failure_marked_reported_for_this_profile_is_not_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    timed_out_job(dir, "j1", "AB-1");
    timed_out_job(dir, "j2", "AB-2");
    mark_reported(dir, "j1", PROFILE);
    // A read by another profile does not count for this one.
    mark_reported(dir, "j2", "/profiles/other");
    let stop = r#"{"session_id":"s1","hook_event_name":"Stop","stop_hook_active":false}"#;

    // The delivered job is not reported; the other one blocks.
    let (code, out) = run(dir, &["--hook", "claude"], stop, None);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["decision"], "block", "{out}");
    let reason = v["reason"].as_str().unwrap();
    assert!(reason.contains("AB-2 job j2"), "{reason}");
    assert!(!reason.contains("j1"), "{reason}");
    // The block is consumed: the next Stop in that session does not block.
    let (code, out) = run(dir, &["--hook", "claude"], stop, None);
    assert_eq!((code, out.as_str()), (0, ""));
    // The delivered job is not reported to any session of the profile, nor
    // to `--any-profile` read from it.
    for args in [
        &["--session", "s2"][..],
        &["--session", "s3", "--any-profile"][..],
    ] {
        let (code, out) = run(dir, args, "", None);
        assert_eq!(code, 0);
        assert!(out.contains("AB-2 job j2"), "{args:?}: {out}");
        assert!(!out.contains("j1"), "{args:?}: {out}");
    }
    // `--any-profile` read from a profile that received neither lists j1.
    let (_, out) = run_as(
        "/profiles/third",
        dir,
        &["--all", "--any-profile"],
        "",
        None,
        None,
    );
    assert!(out.contains("j1") && out.contains("j2"), "{out}");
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

fn hook_input(session: &str) -> String {
    json!({"session_id": session, "hook_event_name": "UserPromptSubmit", "prompt": "x"}).to_string()
}

#[test]
fn a_hook_reports_a_job_only_to_its_dispatchers_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    timed_out_job_of(dir, "ja", "AB-1", Some("/profiles/a"));
    timed_out_job_of(dir, "jb", "AB-2", Some("/profiles/b"));
    let hook = ["--hook", "claude"];
    let (code, out) = run_as("/profiles/a", dir, &hook, &hook_input("s"), None, None);
    assert_eq!(code, 0);
    assert!(out.contains("AB-1"), "{out}");
    assert!(!out.contains("AB-2"), "{out}");
    let (_, out) = run_as("/profiles/b", dir, &hook, &hook_input("s"), None, None);
    assert!(out.contains("AB-2") && !out.contains("AB-1"), "{out}");
    let (_, out) = run_as("/profiles/c", dir, &hook, &hook_input("s"), None, None);
    assert_eq!(out, "");
}

#[test]
fn a_hook_does_not_report_a_job_record_with_no_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    timed_out_job_of(dir, "jold", "AB-9", None);
    let (_, out) = run_as(
        "/profiles/a",
        dir,
        &["--hook", "claude"],
        &hook_input("s"),
        None,
        None,
    );
    assert_eq!(out, "");
}

#[test]
fn any_profile_reports_every_job_and_profile_overrides_the_environment() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    timed_out_job_of(dir, "ja", "AB-1", Some("/profiles/a"));
    timed_out_job_of(dir, "jb", "AB-2", Some("/profiles/b"));
    timed_out_job_of(dir, "jold", "AB-9", None);
    let (_, out) = run_as(
        "/profiles/c",
        dir,
        &["--all", "--any-profile"],
        "",
        None,
        None,
    );
    for t in ["AB-1", "AB-2", "AB-9"] {
        assert!(out.contains(t), "{t} missing: {out}");
    }
    let (_, out) = run_as(
        "/profiles/c",
        dir,
        &["--all", "--profile", "/profiles/b"],
        "",
        None,
        None,
    );
    assert!(
        out.contains("AB-2") && !out.contains("AB-1") && !out.contains("AB-9"),
        "{out}"
    );
}

/// What Claude Code 2.1.336 gave a hook and an MCP server process
/// (tests/fixtures/claude-hook-env.txt): `CLAUDE_CONFIG_DIR` in both, and
/// the hook's `session_id` equal to the MCP server's `CLAUDE_CODE_SESSION_ID`.
#[test]
fn the_captured_hook_and_mcp_environments_name_the_profile_and_session() {
    let cap = include_str!("fixtures/claude-hook-env.txt");
    let mut sections = std::collections::HashMap::new();
    let mut cur = String::new();
    for line in cap.lines().filter(|l| !l.starts_with('#')) {
        if let Some(name) = line.strip_prefix("=== ") {
            cur = name.to_string();
        } else {
            sections
                .entry(cur.clone())
                .or_insert_with(Vec::new)
                .push(line);
        }
    }
    let var = |sec: &str, k: &str| {
        sections[sec]
            .iter()
            .find_map(|l| l.strip_prefix(&format!("{k}=")))
            .map(String::from)
    };
    let hook_profile = var("sessionstart", "CLAUDE_CONFIG_DIR").unwrap();
    assert_eq!(
        var("userpromptsubmit", "CLAUDE_CONFIG_DIR"),
        Some(hook_profile.clone())
    );
    assert_eq!(var("mcp-env", "CLAUDE_CONFIG_DIR"), Some(hook_profile));
    let stdin: serde_json::Value = serde_json::from_str(
        sections["sessionstart"]
            .iter()
            .find(|l| l.starts_with('{'))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        var("mcp-env", "CLAUDE_CODE_SESSION_ID").as_deref(),
        stdin["session_id"].as_str()
    );
    // The dispatcher is matched by this socket, so both sides must have it.
    let socket = var("mcp-env", "CLAUDE_CODE_MESSAGING_SOCKET");
    assert!(socket.is_some());
    assert_eq!(
        var("userpromptsubmit", "CLAUDE_CODE_MESSAGING_SOCKET"),
        socket
    );
}

/// [`run_as`] in `PROFILE`, with `CLAUDE_CODE_MESSAGING_SOCKET` set to
/// `socket` (unset for `None`).
fn run_hook_socket(state_dir: &Path, session: &str, socket: Option<&str>) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_autobahn-client"));
    cmd.args(["notices", "--hook", "claude", "--state-dir"])
        .arg(state_dir)
        .env_remove("AUTOBAHN_WORKER")
        .env_remove("AUTOBAHN_SESSION")
        .env_remove("CLAUDE_CODE_MESSAGING_SOCKET")
        .env("CLAUDE_CONFIG_DIR", PROFILE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(s) = socket {
        cmd.env("CLAUDE_CODE_MESSAGING_SOCKET", s);
    }
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(hook_input(session).as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Record `dispatcher.session` and `dispatcher.socket` on job `id`.
fn set_dispatcher(state_dir: &Path, id: &str, session: &str, socket: Option<&str>) {
    let ctl = Layout::new(state_dir).ctl(id);
    let mut st = jobfiles::read_state(&ctl).unwrap();
    let d = st.dispatcher.as_mut().unwrap();
    d.session = Some(session.into());
    d.socket = socket.map(String::from);
    jobfiles::write_state(&ctl, &mut st, false).unwrap();
}

#[test]
fn a_hook_tells_the_dispatching_session_at_once_and_another_session_not_yet() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    timed_out_job(dir, "j", "AB-1");
    set_dispatcher(dir, "j", "disp", None);
    let other = run_hook_socket(dir, "other", None);
    assert_eq!(other, "", "{other}");
    let disp = run_hook_socket(dir, "disp", None);
    assert!(disp.contains("AB-1"), "{disp}");
}

#[test]
fn a_hook_with_the_dispatchers_socket_is_told_after_its_session_id_changed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    timed_out_job(dir, "j", "AB-1");
    set_dispatcher(dir, "j", "disp", Some("/tmp/cc-socks/1.sock"));
    let other = run_hook_socket(dir, "other", Some("/tmp/cc-socks/2.sock"));
    assert_eq!(other, "", "{other}");
    let cleared = run_hook_socket(dir, "cleared", Some("/tmp/cc-socks/1.sock"));
    assert!(cleared.contains("AB-1"), "{cleared}");
}

#[test]
fn antigravity_hook_cli_skips_workers_with_empty_json_and_reports_to_lead() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    timed_out_job(dir, "j1", "AB-1");
    let pre = r#"{"hookEventName":"PreInvocation","conversationId":"c1","invocationNum":0}"#;
    let stop = r#"{"hookEventName":"Stop","conversationId":"c2","continuationActive":false,"terminationReason":"NO_TOOL_CALL"}"#;

    // Inside a dispatched worker: exits 0 with `{}` and consumes no notice.
    for input in [pre, stop] {
        let (code, out) = run(dir, &["--hook", "antigravity"], input, Some("job-x"));
        assert_eq!(code, 0);
        assert_eq!(out.trim(), "{}", "worker stdout: {out:?}");
    }
    // Malformed stdin or unsupported hookEventName: exits 0 with `{}` and consumes nothing.
    for input in [
        "not json",
        r#"{"hookEventName":"PostToolUse","conversationId":"c1"}"#,
    ] {
        let (code, out) = run(dir, &["--hook", "antigravity"], input, None);
        assert_eq!(code, 0);
        assert_eq!(out.trim(), "{}", "fallback stdout for {input}: {out:?}");
    }
    assert!(
        !dir.join("notices").exists(),
        "a worker or unsupported call wrote a seen-marker"
    );

    // Lead PreInvocation at invocationNum 0 gets injectSteps; second call gets `{}`.
    let (code, out) = run(dir, &["--hook", "antigravity"], pre, None);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert!(
        v["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap()
            .contains("AB-1 job j1"),
        "{out}"
    );
    let (code, out) = run(dir, &["--hook", "antigravity"], pre, None);
    assert_eq!((code, out.trim()), (0, "{}"));

    // Lead Stop on a fresh conversation continues with the notice.
    let (code, out) = run(dir, &["--hook", "antigravity"], stop, None);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["decision"], "continue", "{out}");
    assert!(
        v["reason"].as_str().unwrap().contains("AB-1 job j1"),
        "{out}"
    );
}
