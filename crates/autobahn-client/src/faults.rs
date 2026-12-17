//! Pause points in the MCP process's tool calls, for tests that kill the
//! client part-way through a call (docs/design.md, "Interrupted tool
//! calls"). Honoured only in debug builds, which is how `cargo test` builds
//! the binary.
//!
//! `AUTOBAHN_TEST_PAUSE=<name>=<path>` makes the point `<name>` create
//! `<path>.paused` and wait until `<path>` exists. A test waits for the
//! `.paused` file, then kills the client.
//!
//! Every file wait in this module fails after [`HOOK_DEADLINE`] with a
//! message naming what was waiting and the path it waited for (AB-590).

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

/// Wait until `<path>` exists without writing a `.paused` marker (for wait-only
/// hooks such as `dispatch_first_poll_after`).
///
/// `what` is evaluated only if the wait times out at [`HOOK_DEADLINE`], so it
/// can read the job's current phase at the deadline. Returns `Ok(())` once
/// `<path>` exists, or immediately outside a debug build.
pub async fn wait_for_file(path: &Path, what: impl FnOnce() -> String) -> Result<()> {
    wait_for_file_within(path, what, HOOK_DEADLINE).await
}

/// [`wait_for_file`] with the deadline given, so tests of the deadline itself
/// need not wait for it.
pub(crate) async fn wait_for_file_within(
    path: &Path,
    what: impl FnOnce() -> String,
    deadline: Duration,
) -> Result<()> {
    if !cfg!(debug_assertions) {
        return Ok(());
    }
    let started = tokio::time::Instant::now();
    while !path.exists() {
        if started.elapsed() >= deadline {
            anyhow::bail!(
                "{}: the test hook waited {} ms for {} to appear and it never did",
                what(),
                deadline.as_millis(),
                path.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

/// Create `<path>.paused` and wait until `<path>` exists (a test hook).
///
/// `what` names what the hook is holding (for example `job <id> in phase
/// <phase>`), and goes into the error when `<path>` does not appear within
/// [`HOOK_DEADLINE`]. Returns `Ok(())` once `<path>` exists, or immediately
/// outside a debug build.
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
                "{what}: the test hook waited {} ms for release file {} to appear and it never \
                 did (paused marker: {})",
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
        let paused = paused_path(&path);
        assert!(msg.contains("job j123 in phase dispatching"), "{msg}");
        assert!(msg.contains("never did"), "{msg}");
        assert!(msg.contains("200 ms"), "{msg}");
        assert!(
            msg.contains(&format!("release file {}", path.display())),
            "{msg}"
        );
        assert!(
            msg.contains(&format!("paused marker: {}", paused.display())),
            "{msg}"
        );
        // The marker the wait writes so a test can see it is waiting.
        assert!(paused.exists());
    }

    /// A hook released after writing `<path>.paused` returns once `<path>` appears.
    #[tokio::test]
    async fn a_released_hook_returns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("released");
        let paused = paused_path(&path);
        let release_path = path.clone();
        let releaser = tokio::spawn(async move {
            while !paused.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            std::fs::write(&release_path, b"").unwrap();
        });
        wait_for_release_within(&path, "job j123", Duration::from_secs(30))
            .await
            .unwrap();
        releaser.await.unwrap();
    }

    /// Wait-only hooks (`dispatch_first_poll_after`) do not write a `.paused`
    /// marker and compute their timeout context at the deadline.
    #[tokio::test]
    async fn wait_for_file_does_not_write_paused_marker_and_evaluates_label_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("signal");
        let phase = std::sync::Arc::new(std::sync::Mutex::new("dispatching".to_string()));
        let phase_bg = phase.clone();
        let updater = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            *phase_bg.lock().unwrap() = "running".to_string();
        });
        let e = wait_for_file_within(
            &path,
            || format!("job j123 in phase {}", phase.lock().unwrap()),
            Duration::from_millis(200),
        )
        .await
        .expect_err("the wait must time out");
        updater.await.unwrap();
        let msg = format!("{e:#}");
        assert!(msg.contains("job j123 in phase running"), "{msg}");
        assert!(msg.contains(&path.display().to_string()), "{msg}");
        assert!(
            !paused_path(&path).exists(),
            "wait_for_file must not create a .paused marker"
        );
    }
}
