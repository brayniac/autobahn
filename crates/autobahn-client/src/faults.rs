//! Pause points in the MCP process's tool calls, for tests that kill the
//! client part-way through a call (docs/design.md, "Interrupted tool
//! calls"). Honoured only in debug builds, which is how `cargo test` builds
//! the binary.
//!
//! `AUTOBAHN_TEST_PAUSE=<name>=<path>` makes the point `<name>` create
//! `<path>.paused` and wait until `<path>` exists. A test waits for the
//! `.paused` file, then kills the client.

use std::path::PathBuf;
use std::time::Duration;

/// The variable naming the pause point and its file.
pub const PAUSE_ENV: &str = "AUTOBAHN_TEST_PAUSE";

/// The path `AUTOBAHN_TEST_PAUSE` gives for `name`, in a debug build.
fn pause_path(name: &str) -> Option<PathBuf> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let v = std::env::var(PAUSE_ENV).ok()?;
    let (n, p) = v.split_once('=')?;
    (n == name && !p.is_empty()).then(|| PathBuf::from(p))
}

/// Pause at `name` if a test asked for it.
pub async fn pause(name: &str) {
    let Some(path) = pause_path(name) else {
        return;
    };
    let mut paused = path.as_os_str().to_os_string();
    paused.push(".paused");
    let _ = std::fs::write(&paused, b"");
    while !path.exists() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
