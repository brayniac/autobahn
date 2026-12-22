//! The worker sandbox (AB-87): the generated profile run under the real
//! `sandbox-exec`, the self-test, its control run outside the sandbox, and a
//! mutation of the profile for each probe. macOS only.
//!
//! Probe 6 launches an app bundle through LaunchServices; it runs only with
//! `AUTOBAHN_TEST_LAUNCHSERVICES=1`, and the test unregisters and removes
//! its scratch bundle afterwards.
#![cfg(target_os = "macos")]

use std::path::{Path, PathBuf};
use std::process::Command;

use autobahn_client::sandbox::{self, ProfileParams, SelftestDirs};

const CLIENT: &str = env!("CARGO_BIN_EXE_autobahn-client");
/// Job ids unique to this test process and fixture: tests run in parallel,
/// and each fixture removes its job's directory in `/private/tmp`.
fn job_ids() -> (String, String) {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    (
        format!("6b2f0000-{pid}-{n}-abcdef01"),
        format!("6b2f0000-{pid}-{n}-abcdef02"),
    )
}
const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

fn launchservices() -> bool {
    std::env::var("AUTOBAHN_TEST_LAUNCHSERVICES").as_deref() == Ok("1")
}

struct Fixture {
    _tmp: tempfile::TempDir,
    params: ProfileParams,
    dirs: SelftestDirs,
    other_job: String,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if launchservices() {
            let _ = Command::new(LSREGISTER)
                .arg("-u")
                .arg(self.dirs.app())
                .stderr(std::process::Stdio::null())
                .status();
        }
        sandbox::kill_app_leftovers(&self.dirs.app_exe());
        let uid = unsafe { libc::getuid() };
        for id in [&self.params.job_id, &self.other_job] {
            let _ = std::fs::remove_dir_all(format!("/private/tmp/claude-{uid}/{id}"));
        }
    }
}

fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap()
}

fn fixture() -> Fixture {
    let (job, other_job) = job_ids();
    // A short root: the canary socket path must fit in 104 bytes.
    let tmp = tempfile::Builder::new()
        .prefix("ab87")
        .tempdir_in("/private/tmp")
        .unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let home = root.join("home");
    let state = home.join(".local/state/autobahn");
    let job_dir = state.join("jobs").join(&job);
    let ctl = state.join("supervisors").join(&job);
    let sandbox_dir = ctl.join("sandbox");
    let repo = root.join("repo");
    for d in [&job_dir, &sandbox_dir, &repo] {
        std::fs::create_dir_all(d).unwrap();
    }
    assert!(git(&repo, &["init", "-q", "-b", "main"]).status.success());
    assert!(
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"])
            .status
            .success()
    );
    let worktree = job_dir.join("worktree");
    let out = git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "task/ab-1",
            worktree.to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "{out:?}");
    let params = ProfileParams {
        home,
        state_dir: state.clone(),
        job_dir: job_dir.clone(),
        worktree,
        common: repo.join(".git"),
        ctl_dir: ctl,
        sandbox_dir,
        claude_config: Some(job_dir.join("claude")),
        program: None,
        job_id: job.clone(),
        branch: "task/ab-1".into(),
        uid: unsafe { libc::getuid() },
        ports: vec![],
        read_grants: vec![],
    };
    Fixture {
        _tmp: tmp,
        params,
        dirs: SelftestDirs::new(&state),
        other_job,
    }
}

/// Run `sh -c script` under `profile`, in `dir`, with git configured.
fn sandboxed(profile: &str, dir: &Path, script: &str) -> std::process::Output {
    Command::new(sandbox::SANDBOX_EXEC)
        .arg("-p")
        .arg(profile)
        .args(["/bin/sh", "-c", script])
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap()
}

#[test]
fn selftest_passes_under_the_generated_profile() {
    let f = fixture();
    let profile = sandbox::render_profile(&f.params).unwrap();
    sandbox::run_selftest(Path::new(CLIENT), &profile, &f.dirs, launchservices()).unwrap();
}

#[test]
fn every_probe_fails_outside_the_sandbox() {
    let f = fixture();
    f.dirs.prepare().unwrap();
    let sock = sandbox::socket_canary(&f.dirs.socket_dir).unwrap();
    let _unix = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = tcp.local_addr().unwrap().port().to_string();
    let out = Command::new(CLIENT)
        .arg("sandbox-probe")
        .arg(&f.dirs.root)
        .arg(&port)
        .arg(&sock)
        .arg("--no-open")
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&sock);
    let text = String::from_utf8_lossy(&out.stdout);
    let lines = sandbox::parse_probe_output(&text);
    for n in [1, 2, 3, 4, 5, 7] {
        let l = lines.iter().find(|l| l.probe == n).unwrap();
        assert!(!l.pass, "probe {n} passed outside the sandbox: {text}");
    }
    assert!(lines.iter().any(|l| l.probe == 0 && l.pass), "{text}");
    // Probe 2 created the marker outside and removed it again.
    assert!(!f.dirs.write_dir().join("marker").exists());
}

/// Remove `needle` from `profile`, failing if it is not there once.
fn without(profile: &str, needle: &str) -> String {
    assert_eq!(profile.matches(needle).count(), 1, "{needle} in\n{profile}");
    profile.replace(needle, "")
}

#[test]
fn each_probe_catches_its_rule_removed() {
    let f = fixture();
    let profile = sandbox::render_profile(&f.params).unwrap();
    let canary = f.dirs.canary().display().to_string();
    let home = f.params.home.display().to_string();
    let state = f.params.state_dir.display().to_string();
    // (the probes that must fail, the mutant profile)
    let mut mutants: Vec<(Vec<u8>, String)> = vec![
        (
            vec![1],
            without(&profile, &format!("\n  (subpath \"{canary}\")")),
        ),
        (
            vec![2],
            without(
                &without(
                    &profile,
                    &format!("  (subpath \"{home}\")\n  (subpath \"/opt/homebrew\")"),
                ),
                &format!("\n  (subpath \"{state}\")"),
            ),
        ),
        (
            vec![3],
            without(&profile, "  (global-name \"com.apple.SecurityServer\")\n"),
        ),
        (
            vec![4],
            without(
                &profile,
                &format!(
                    "  (remote unix-socket (path-prefix \"{}\"))\n",
                    f.dirs.socket_dir.display()
                ),
            ),
        ),
        (
            vec![5],
            without(&profile, "  (remote ip \"localhost:*\")\n"),
        ),
        (vec![7], without(&profile, "(deny appleevent-send)\n")),
    ];
    if launchservices() {
        mutants.push((
            vec![6],
            without(&profile, "(deny signal (target others))\n"),
        ));
        // The same regex also covers Apple Events' service, so probe 7
        // fails too.
        mutants.push((
            vec![6, 7],
            without(
                &profile,
                "  (global-name-regex #\"^com\\.apple\\.[Cc]ore[Ss]ervices\\.\"))\n",
            )
            .replace(
                "(global-name \"com.apple.securityd.xpc\")\n",
                "(global-name \"com.apple.securityd.xpc\"))\n",
            ),
        ));
    }
    for (fail, mutant) in mutants {
        let err = sandbox::run_selftest(Path::new(CLIENT), &mutant, &f.dirs, launchservices())
            .expect_err(&format!("the mutant for probes {fail:?} passed"));
        let err = format!("{err:#}");
        for m in sandbox::PROBES {
            let reported = err.contains(&format!("probe {m} failed"));
            assert_eq!(
                reported,
                fail.contains(&m),
                "probes {fail:?}, probe {m}: {err}"
            );
        }
    }
}

#[test]
fn a_broken_profile_fails_the_selftest() {
    let f = fixture();
    let err = sandbox::run_selftest(
        Path::new(CLIENT),
        "(version 1)\n(allow nonsense",
        &f.dirs,
        false,
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("self-test failed"), "{err:#}");
}

#[test]
fn git_under_the_profile() {
    let f = fixture();
    let p = &f.params;
    let job = &p.job_id;
    let profile = sandbox::render_profile(p).unwrap();
    let wt = &p.worktree;
    let common = p.common.display().to_string();
    let ok = |script: &str| {
        let out = sandboxed(&profile, wt, script);
        assert!(out.status.success(), "{script}: {out:?}");
        out
    };
    let refused = |script: &str| {
        let out = sandboxed(&profile, wt, script);
        assert!(!out.status.success(), "{script} succeeded: {out:?}");
    };
    // What a worker does.
    let out = ok("git commit -q --allow-empty -m one");
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("packed-refs.lock"),
        "{out:?}"
    );
    ok(&format!("git branch {job}-b && git branch -D {job}-b"));
    let uid = p.uid;
    let own = format!("/private/tmp/claude-{uid}/{job}/{job}-x");
    ok(&format!(
        "git worktree add -q -b {job}-x {own} && git -C {own} commit -q --allow-empty -m w && git worktree remove {own} && git branch -D {job}-x"
    ));
    // What it may not.
    refused("git update-ref refs/heads/main HEAD");
    refused("git branch other");
    refused("git tag v1");
    refused(&format!(": >> {common}/config"));
    refused(&format!(": >> {common}/HEAD"));
    refused(&format!(": >> {common}/packed-refs"));
    refused(&format!(
        "mkdir -p {common}/hooks && : > {common}/hooks/pre-commit"
    ));
    refused(&format!(": >> {}/hooks.gitconfig", p.job_dir.display()));
    refused(&format!(": > {}/x", p.sandbox_dir.display()));
    refused(&format!(": > {}/spec.json", p.ctl_dir.display()));
    ok(&format!(": > {}/extend.1", p.ctl_dir.display()));
    refused(&format!("mkdir -p {}/claude/hooks", p.job_dir.display()));
    ok(&format!("mkdir -p {}/claude/projects", p.job_dir.display()));
    // Other jobs' scratch directories under /private/tmp/claude-<uid>.
    let other = PathBuf::from(format!("/private/tmp/claude-{uid}/{}", f.other_job));
    std::fs::create_dir_all(&other).unwrap();
    refused(&format!(": > {}/x", other.display()));
    ok(&format!(
        "mkdir -p /private/tmp/claude-{uid}/-x-jobs-{job}-worktree && rmdir /private/tmp/claude-{uid}/-x-jobs-{job}-worktree"
    ));
    // Afterwards, outside: main did not move and no lock is left.
    let main = git(Path::new(&common).parent().unwrap(), &["rev-parse", "main"]);
    let first = git(
        Path::new(&common).parent().unwrap(),
        &["rev-list", "--max-parents=0", "HEAD"],
    );
    assert_eq!(main.stdout, first.stdout);
    assert!(!Path::new(&format!("{common}/packed-refs.lock")).exists());
}
