//! The leftover check in `test-support/hygiene.rs` fails a run that leaks.
//!
//! `leak_probe` does nothing unless `HYGIENE_PROBE` names a kind of leak. The
//! other test runs this binary again for each kind and expects the run to
//! exit non-zero and name the leak.

use std::process::Command;

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

#[test]
fn leak_probe() {
    let Ok(kind) = std::env::var("HYGIENE_PROBE") else {
        return;
    };
    let tmp = std::env::temp_dir();
    match kind.as_str() {
        "tmpdir" => {
            std::mem::forget(tempfile::tempdir().unwrap());
        }
        "home" => {
            let d = std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join(".config");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("autobahn-probe"), "x").unwrap();
        }
        "state" => {
            let d = std::path::PathBuf::from(std::env::var_os("XDG_STATE_HOME").unwrap());
            std::fs::write(d.join("autobahn-probe"), "x").unwrap();
        }
        "worktree" => {
            // A worktree of the real repository, inside the temp dir.
            let manifest = env!("CARGO_MANIFEST_DIR");
            let wt = tmp.join("probe-worktree");
            hygiene::git_command(
                std::path::Path::new(manifest),
                &["worktree", "add", "--detach", wt.to_str().unwrap(), "HEAD"],
            )
            .output()
            .unwrap();
            // Remove the checkout but leave the registration behind.
            std::fs::remove_dir_all(&wt).unwrap();
        }
        "child" => {
            // Detached from this process's children by a double fork, with
            // the sandbox in its arguments like a worker's script path.
            Command::new("sh")
                .arg("-c")
                .arg("sh -c 'sleep 60; :' \"$0\" >/dev/null 2>&1 &")
                .arg(&tmp)
                .status()
                .unwrap();
            std::mem::forget(Command::new("sleep").arg("61").spawn().unwrap());
        }
        other => panic!("unknown probe {other}"),
    }
}

fn probe(kind: &str) -> (bool, String) {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "leak_probe", "--test-threads=1"])
        .env("HYGIENE_PROBE", kind)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn a_clean_run_passes() {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "leak_probe"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn each_kind_of_leak_fails_the_run() {
    for (kind, expect) in [
        ("tmpdir", "temp dir leaked"),
        ("home", "test wrote to HOME"),
        ("state", "test wrote to XDG_STATE_HOME"),
        ("worktree", "registered in the real repository"),
        ("child", "still running"),
    ] {
        let (ok, stderr) = probe(kind);
        assert!(!ok, "{kind}: the run passed\n{stderr}");
        assert!(
            stderr.contains(expect),
            "{kind}: no {expect:?} in\n{stderr}"
        );
    }
}
