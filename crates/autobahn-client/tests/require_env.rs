//! AB-154: `resume` and `maintain` refuse to start when the worker's `env`
//! lists a variable their environment does not set, and they refuse before
//! they take the project lock or contact the server, so no task is created,
//! claimed or has a try counted, and no cursor is stored.

use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const MISSING: &str = "AB154_NOT_IN_THE_CLIENT_ENV";

/// A server address that counts connections and closes each at once, so a
/// client that does reach it fails fast instead of waiting.
fn counting_server() -> (String, Arc<AtomicUsize>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let n = Arc::new(AtomicUsize::new(0));
    let c = n.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            c.fetch_add(1, Ordering::SeqCst);
            drop(s);
        }
    });
    (url, n)
}

/// A client.toml with worker `w`, configured as README's
/// `[workers.triage]` so `maintain`'s triage check passes, whose `env`
/// lists `PRESENT` and [`MISSING`]. `server` is the autobahn server URL.
fn write_config(dir: &Path, server: &str) -> std::path::PathBuf {
    let mcp = dir.join("triage-mcp.json");
    let servers =
        format!(r#"{{"mcpServers":{{"autobahn":{{"type":"http","url":"{server}/mcp"}}}}}}"#);
    std::fs::write(&mcp, servers).unwrap();
    let cfg = format!(
        r#"[workers.w]
agent = "claude-code"
model = "claude-sonnet-5-5"
billing = "subscription"
headless = true
command = ["claude", "-p",
  "--permission-mode", "dontAsk",
  "--tools", "",
  "--setting-sources", "",
  "--strict-mcp-config", "--mcp-config", "{}",
  "--allowedTools", "mcp__autobahn__get_task,mcp__autobahn__create_task",
  "--output-format", "stream-json", "--verbose", "--model", "{{model}}", "{{prompt}}"]
trajectory_format = "claude-stream-json"
trajectory_stdout = true
env = ["PRESENT", "{MISSING}"]
"#,
        mcp.display()
    );
    let p = dir.join("client.toml");
    std::fs::write(&p, cfg).unwrap();
    p
}

/// Runs `autobahn-client <sub> AB --worker w ...` with [`MISSING`] unset,
/// and checks it exits 1 naming the worker and the variable, without
/// contacting the server or writing to the state directory.
fn assert_refused(sub: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let (url, hits) = counting_server();
    let config = write_config(tmp.path(), &url);
    let state = tmp.path().join("state");
    std::fs::create_dir(&state).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_autobahn-client"));
    cmd.args([sub, "AB", "--worker", "w"]);
    if sub == "maintain" {
        // Sweep now, whatever the interval.
        cmd.arg("--force");
    }
    let out = cmd
        .env_clear()
        // No `gh` or `systemslab` on PATH, so a run that gets past the
        // check fails on its own and reads nothing real.
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", tmp.path())
        .env("PRESENT", "1")
        .arg("--config")
        .arg(&config)
        .arg("--state-dir")
        .arg(&state)
        .args(["--server", &url, "--token", "t", "--repo"])
        .arg(tmp.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("worker w") && stderr.contains(MISSING),
        "{stderr}"
    );
    assert!(!stderr.contains("PRESENT"), "{stderr}");
    // The server saw nothing: no task was read, created or claimed.
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(hits.load(Ordering::SeqCst), 0, "{stderr}");
    // No lock, try count, cursor or job was written.
    let left: Vec<_> = std::fs::read_dir(&state)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert!(left.is_empty(), "{left:?}\n{stderr}");
}

#[test]
fn resume_refuses_a_missing_worker_env_variable() {
    assert_refused("resume");
}

#[test]
fn maintain_refuses_a_missing_worker_env_variable() {
    assert_refused("maintain");
}
