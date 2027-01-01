//! The leftover check in `test-support/hygiene.rs` fails a run that leaks.
//!
//! `leak_probe` does nothing unless `HYGIENE_PROBE` names a kind of leak. The
//! other test runs this binary again for each kind and expects the run to
//! exit non-zero and name the leak.

use std::process::Command;

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;
#[path = "../../../test-support/skip.rs"]
mod skip;

/// The variables the scrub must keep, named here rather than taken from
/// `hygiene::KEPT_VARS`, so a name dropped from that list fails the test.
const KEPT: [&str; 3] = [
    "AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN",
    "AUTOBAHN_TEST_SYSTEMD",
    "AUTOBAHN_TEST_LAUNCHSERVICES",
];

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
            // A worktree of the repository named by HYGIENE_REPO (a scratch
            // repository made by the outer test), inside the temp dir.
            let repo = std::env::var("HYGIENE_REPO").unwrap();
            let wt = tmp.join("probe-worktree");
            let st = hygiene::git_command(
                std::path::Path::new(&repo),
                &["worktree", "add", "--detach", wt.to_str().unwrap(), "HEAD"],
            )
            .status()
            .unwrap();
            assert!(st.success(), "git worktree add failed");
            // Remove the checkout but leave the registration behind.
            std::fs::remove_dir_all(&wt).unwrap();
        }
        #[cfg(target_os = "linux")]
        "detached" => {
            // Detached with nothing of the sandbox in its arguments; found
            // only because orphans are re-parented to this process.
            Command::new("sh")
                .arg("-c")
                .arg("nohup sleep 62 >/dev/null 2>&1 &")
                .status()
                .unwrap();
        }
        "child" => {
            // A direct child that is never waited for.
            std::mem::forget(Command::new("sleep").arg("61").spawn().unwrap());
        }
        "named" => {
            // Detached from this process's children by a double fork, with
            // the sandbox in its arguments like a worker's script path. On
            // macOS only the command-line match finds it; on Linux the
            // subreaper also makes it a descendant.
            Command::new("sh")
                .arg("-c")
                .arg("sh -c 'sleep 60; :' \"$0\" >/dev/null 2>&1 &")
                .arg(&tmp)
                .status()
                .unwrap();
        }
        "skip_scrubbed" => {
            assert!(
                std::env::var_os("HYGIENE_SKIP").is_none(),
                "HYGIENE_SKIP was not scrubbed"
            );
        }
        "kept" => {
            // Each kept variable reached this binary, and no other
            // `AUTOBAHN_*` did. Names only: values are not printed.
            for k in KEPT {
                assert_eq!(std::env::var(k).as_deref(), Ok("1"), "{k} was scrubbed");
            }
            let stray: Vec<String> = std::env::vars_os()
                .filter_map(|(k, _)| k.into_string().ok())
                .filter(|k| k.starts_with("AUTOBAHN_") && !KEPT.contains(&k.as_str()))
                .collect();
            assert!(stray.is_empty(), "not scrubbed: {stray:?}");
        }
        "skip_sandbox" => skip::skip(Some(skip::REQUIRE_SANDBOX_RUN), "the probe's reason"),
        "skip_systemd" => skip::skip(Some(skip::SYSTEMD), "the probe's reason"),
        other => panic!("unknown probe {other}"),
    }
}

fn probe(kind: &str) -> (bool, String) {
    // The worktree probe needs a repository that is not the developer's.
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let st = hygiene::git_command(repo.path(), args).output().unwrap();
        assert!(st.status.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.com",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "init",
    ]);
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "leak_probe", "--test-threads=1"])
        .env("HYGIENE_PROBE", kind)
        .env("HYGIENE_REPO", repo.path())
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
        ("child", "still running: sleep 61"),
        ("named", "still running: sh -c sleep 60; :"),
        #[cfg(target_os = "linux")]
        ("detached", "still running"),
    ] {
        let (ok, stderr) = probe(kind);
        assert!(!ok, "{kind}: the run passed\n{stderr}");
        assert!(
            stderr.contains(expect),
            "{kind}: no {expect:?} in\n{stderr}"
        );
    }
}

/// `HYGIENE_SKIP` turns hygiene off only when `TMPDIR` is a sandbox's `tmp`
/// directory; elsewhere it is ignored and scrubbed.
#[test]
fn hygiene_skip_is_honoured_only_in_a_sandbox_tmp() {
    let run = |kind: &str, tmpdir: &std::path::Path| {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "leak_probe", "--test-threads=1"])
            .env("HYGIENE_PROBE", kind)
            .env("HYGIENE_SKIP", "1")
            .env("TMPDIR", tmpdir)
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let outside = tempfile::tempdir().unwrap();
    let (ok, stderr) = run("tmpdir", outside.path());
    assert!(!ok, "the leak was not reported outside a sandbox\n{stderr}");
    assert!(stderr.contains("temp dir leaked"), "{stderr}");
    let (ok, stderr) = run("skip_scrubbed", outside.path());
    assert!(ok, "{stderr}");
    // Each half of the sandbox check alone: a directory named `tmp` whose
    // parent is not a sandbox (as `/tmp` is), and a sandbox's other
    // directory.
    let named_tmp = outside.path().join("tmp");
    std::fs::create_dir(&named_tmp).unwrap();
    let (ok, stderr) = run("tmpdir", &named_tmp);
    assert!(
        !ok,
        "the leak was not reported in a non-sandbox tmp\n{stderr}"
    );
    assert!(stderr.contains("temp dir leaked"), "{stderr}");
    let base = tempfile::tempdir().unwrap();
    let other = base.path().join("autobahn-test-1-probe").join("other");
    std::fs::create_dir_all(&other).unwrap();
    let (ok, stderr) = run("tmpdir", &other);
    assert!(
        !ok,
        "the leak was not reported in a sandbox's other dir\n{stderr}"
    );
    assert!(stderr.contains("temp dir leaked"), "{stderr}");
    let sandbox_tmp = base.path().join("autobahn-test-1-probe").join("tmp");
    std::fs::create_dir_all(&sandbox_tmp).unwrap();
    let (ok, stderr) = run("tmpdir", &sandbox_tmp);
    assert!(ok, "the skip was not honoured in a sandbox tmp\n{stderr}");
}

/// AB-5451: the scrub keeps the variables that make a skipped test fail or
/// turn a test on ([`KEPT`]), and still removes every other
/// `AUTOBAHN_*`, test hooks included.
#[test]
fn the_scrub_keeps_only_the_listed_test_variables() {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "leak_probe", "--test-threads=1"])
        .env("HYGIENE_PROBE", "kept");
    for k in KEPT {
        cmd.env(k, "1");
    }
    // Test hooks of other binaries, and one with no meaning.
    for k in [
        "AUTOBAHN_TEST_SLEEP",
        "AUTOBAHN_TEST_SETSID",
        "AUTOBAHN_TEST_AB5451_HOOK",
    ] {
        cmd.env(k, "1");
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// AB-5451: with its variable `1` a skip fails the test; without it the
/// test passes and its skip line, with the test's name and the reason,
/// shows in the output of a plain run (no `--nocapture`).
#[test]
fn a_skip_fails_only_where_its_variable_requires_the_test() {
    for (kind, var) in [
        ("skip_sandbox", skip::REQUIRE_SANDBOX_RUN),
        ("skip_systemd", skip::SYSTEMD),
    ] {
        let run = |set: bool| {
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", "leak_probe"])
                .env("HYGIENE_PROBE", kind)
                .env_remove(skip::REQUIRE_SANDBOX_RUN)
                .env_remove(skip::SYSTEMD);
            if set {
                cmd.env(var, "1");
            }
            let out = cmd.output().unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            (out.status.success(), text)
        };
        let (ok, text) = run(true);
        assert!(!ok, "{kind}: passed with {var}=1\n{text}");
        assert!(
            text.contains(&format!(
                "{var}=1, but leak_probe would skip: the probe's reason"
            )),
            "{kind}: {text}"
        );
        let (ok, text) = run(false);
        assert!(ok, "{kind}: failed without {var}\n{text}");
        let lines = skip::lines_in(&text);
        assert_eq!(
            lines,
            ["test skipped: leak_probe: the probe's reason"],
            "{kind}: {text}"
        );
    }
}

#[test]
fn a_sibling_sandbox_is_not_a_leak() {
    let ps = "\
 100 1 S sh -c sleep 60 /tmp/autobahn-test-12-ab/tmp/x
 101 1 S sh -c sleep 60 /tmp/autobahn-test-12-abc/tmp/x
 102 1 S sh -c sleep 60 /tmp/autobahn-test-123-ab/tmp/x
 103 100 S sleep 60
 104 101 S sleep 60
 105 1 Z (sh)
 106 12 Z (sh)
 107 12 S sleep 5
";
    let found = hygiene::leaked_in(ps, 12, "/tmp/autobahn-test-12-ab");
    let pids: Vec<i32> = found.iter().map(|(p, _)| *p).collect();
    assert_eq!(pids, [100, 103, 107], "{found:?}");
}
