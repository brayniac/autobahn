//! Pause points in the MCP process's tool calls, for tests that kill the
//! client part-way through a call (docs/design.md, "Interrupted tool
//! calls"). Honoured only in debug builds, which is how `cargo test` builds
//! the binary.
//!
//! `AUTOBAHN_TEST_PAUSE=<name>=<path>` makes the point `<name>` create
//! `<path>.paused` and wait until `<path>` exists. A test waits for the
//! `.paused` file, then kills the client.
//!
//! Every such wait has a deadline ([`HOOK_DEADLINE`]). A test that sets a
//! pause and never releases it, or a process that dies before the release
//! arrives, used to leave its test waiting for hours (AB-590); now the wait
//! fails at the deadline with a message naming what was being held.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;

/// The variable naming the pause point and its file.
pub const PAUSE_ENV: &str = "AUTOBAHN_TEST_PAUSE";

/// How long any test hook's release file is waited for before the hook
/// fails. Well above a loaded machine's normal time between the two halves
/// of a pause (the process that waits writes `<path>.paused` and the test
/// writes `<path>`), and below the point where a hung test looks hung.
pub const HOOK_DEADLINE: Duration = Duration::from_secs(120);

/// The path `AUTOBAHN_TEST_PAUSE` gives for `name`, in a debug build.
fn pause_path(name: &str) -> Option<PathBuf> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let v = std::env::var(PAUSE_ENV).ok()?;
    let (n, p) = v.split_once('=')?;
    (n == name && !p.is_empty()).then(|| PathBuf::from(p))
}

/// `<path>.paused`: the marker the waiting process writes so a test can see
/// that it is waiting.
fn paused_path(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_os_string();
    p.push(".paused");
    PathBuf::from(p)
}

/// Create `<path>.paused` and wait until `<path>` exists (a test hook).
///
/// `what` names the hook and what it is holding (`job <id> in phase
/// <phase>`), and goes into the error when `<path>` does not appear within
/// [`HOOK_DEADLINE`]. Returns `Ok(())` when it was released, or when no
/// hook was asked for (this is a no-op outside a debug build).
pub async fn wait_for_release(path: &Path, what: &str) -> Result<()> {
    wait_for_release_within(path, what, HOOK_DEADLINE).await
}

/// [`wait_for_release`] with the deadline given, so a test of the deadline
/// itself need not wait for it.
pub(crate) async fn wait_for_release_within(
    path: &Path,
    what: &str,
    deadline: Duration,
) -> Result<()> {
    if !cfg!(debug_assertions) {
        return Ok(());
    }
    let paused = paused_path(path);
    let _ = std::fs::write(&paused, b"");
    let started = tokio::time::Instant::now();
    while !path.exists() {
        if started.elapsed() >= deadline {
            anyhow::bail!(
                "{what}: the test hook waited {} ms for {} to appear and it never did; nothing \
                 released it (the release is {})",
                deadline.as_millis(),
                path.display(),
                paused.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

/// Pause at `name` if a test asked for it.
pub async fn pause(name: &str) -> Result<()> {
    let Some(path) = pause_path(name) else {
        return Ok(());
    };
    wait_for_release(&path, &format!("the test hook {name}")).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AB-590: a hook that is never released ends at the deadline with a
    /// message naming what it was holding, instead of hanging for hours.
    #[tokio::test]
    async fn an_unreleased_hook_fails_at_its_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("never");
        let e = wait_for_release_within(
            &path,
            "job j123 in phase dispatching",
            Duration::from_millis(200),
        )
        .await
        .expect_err("the wait must not go on forever");
        let msg = format!("{e:#}");
        assert!(msg.contains("job j123 in phase dispatching"), "{msg}");
        assert!(msg.contains("never did"), "{msg}");
        assert!(msg.contains("200 ms"), "{msg}");
        // The marker the wait writes so a test can see it is waiting.
        assert!(paused_path(&path).exists());
    }

    /// A released hook returns at once.
    #[tokio::test]
    async fn a_released_hook_returns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("released");
        std::fs::write(&path, b"").unwrap();
        wait_for_release_within(&path, "job j123", Duration::from_secs(30))
            .await
            .unwrap();
    }
}
