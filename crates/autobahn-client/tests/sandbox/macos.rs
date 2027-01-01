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
    /// The shared repository the job's clone borrows objects from.
    repo: PathBuf,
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
    // The job's own clone, as the supervisor makes it (decision 7).
    let worktree = job_dir.join("worktree");
    let wt = worktree.to_str().unwrap();
    assert!(
        git(&repo, &["init", "-q", "--template=", wt])
            .status
            .success()
    );
    std::fs::create_dir_all(worktree.join(".git/objects/info")).unwrap();
    std::fs::write(
        worktree.join(".git/objects/info/alternates"),
        format!("{}\n", repo.join(".git/objects").display()),
    )
    .unwrap();
    let out = git(
        &worktree,
        &[
            "fetch",
            "-q",
            "--",
            repo.to_str().unwrap(),
            "+refs/heads/main:refs/remotes/origin/main",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    let out = git(
        &worktree,
        &["checkout", "-q", "-b", "task/ab-1", "origin/main"],
    );
    assert!(out.status.success(), "{out:?}");
    std::fs::create_dir_all(worktree.join(".git/hooks")).unwrap();
    // Dispatch makes the agent's config directory before the worker starts.
    std::fs::create_dir_all(job_dir.join("claude")).unwrap();
    let params = ProfileParams {
        home,
        state_dir: state.clone(),
        job_dir: job_dir.clone(),
        worktree,
        shared_git: repo.join(".git"),
        ctl_dir: ctl,
        sandbox_dir,
        claude_config: Some(job_dir.join("claude")),
        program: None,
        job_id: job.clone(),
        uid: unsafe { libc::getuid() },
        ports: vec![],
        read_grants: vec![],
        deny: vec![],
    };
    Fixture {
        _tmp: tmp,
        params,
        dirs: SelftestDirs::new(&state),
        other_job,
        repo,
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
            without(&profile, "(deny network-outbound (remote unix-socket))\n"),
        ),
        (
            vec![5],
            without(
                &profile,
                "(deny network-outbound (remote ip \"localhost:*\"))\n",
            ),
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
    let g = wt.join(".git").display().to_string();
    let common = f.repo.join(".git").display().to_string();
    let ok = |script: &str| {
        let out = sandboxed(&profile, wt, script);
        assert!(out.status.success(), "{script}: {out:?}");
        out
    };
    let refused = |script: &str| {
        let out = sandboxed(&profile, wt, script);
        assert!(!out.status.success(), "{script} succeeded: {out:?}");
    };
    // What a worker does, all in its own clone.
    ok("git commit -q --allow-empty -m one");
    ok("git branch other && git branch -D other");
    ok("git tag v1 && git tag -d v1");
    ok("git update-ref refs/remotes/origin/main HEAD");
    ok("git stash list");
    ok(
        "echo x > f && git add f && git stash -q && git stash pop -q && git checkout -q -- . 2>/dev/null; rm -f f; git reset -q",
    );
    ok("git switch -q -c side origin/main && git switch -q task/ab-1 && git branch -D side");
    ok("git cherry-pick --allow-empty HEAD >/dev/null 2>&1 || git cherry-pick --abort; true");
    let uid = p.uid;
    let own = format!("{}/tmp/{job}-x", p.job_dir.display());
    ok(&format!(
        "mkdir -p {}/tmp && git worktree add -q -b x {own} && git -C {own} commit -q --allow-empty -m w && git worktree remove {own} && git branch -D x",
        p.job_dir.display()
    ));
    ok("git gc -q --auto");
    // A name lookup, which goes to mDNSResponder's socket (decision 8), as
    // git's does before a fetch. This Mac's own `.local` name needs no
    // network, and only mDNSResponder answers it: `localhost` resolves
    // with every unix socket denied, so it would not test the allow.
    let local = Command::new("scutil")
        .args(["--get", "LocalHostName"])
        .output()
        .unwrap();
    assert!(local.status.success(), "{local:?}");
    let local = format!("{}.local", String::from_utf8_lossy(&local.stdout).trim());
    ok(&format!(
        r#"/usr/bin/perl -MSocket=getaddrinfo -e '($e) = getaddrinfo("{local}", "80"); die "$e\n" if $e'"#
    ));
    // What it may not: anything in the shared repository's git directory.
    refused(&format!(": >> {common}/config"));
    refused(&format!(": >> {common}/HEAD"));
    refused(&format!(": > {common}/refs/heads/evil"));
    refused(&format!(": > {common}/packed-refs.lock"));
    refused(&format!("mkdir {common}/objects/zz"));
    refused(&format!(": > {common}/info/attributes"));
    refused(&format!(
        "mkdir -p {common}/hooks && : > {common}/hooks/pre-commit"
    ));
    // In its own clone: the config, hooks and alternates the supervisor's
    // git reads, and a commondir that would move that git elsewhere.
    refused("git config core.fsmonitor /bin/echo");
    refused("git remote add evil /tmp/evil");
    refused(&format!(": >> {g}/config"));
    refused(&format!(": > {g}/config.worktree"));
    refused(&format!(": > {g}/commondir"));
    refused(&format!(": > {g}/hooks/pre-commit"));
    refused(&format!(": >> {g}/objects/info/alternates"));
    refused(&format!("rm {g}/objects/info/alternates"));
    refused(&format!(": >> {}/hooks.gitconfig", p.job_dir.display()));
    refused(&format!(": > {}/x", p.sandbox_dir.display()));
    refused(&format!(": > {}/spec.json", p.ctl_dir.display()));
    ok(&format!(": > {}/extend.1", p.ctl_dir.display()));
    refused(&format!("mkdir -p {}/claude/hooks", p.job_dir.display()));
    ok(&format!("mkdir -p {}/claude/projects", p.job_dir.display()));
    // Other sessions' scratch directories under /private/tmp/claude-<uid>,
    // and the directory itself.
    let other = PathBuf::from(format!("/private/tmp/claude-{uid}/{}", f.other_job));
    std::fs::create_dir_all(&other).unwrap();
    refused(&format!(": > {}/x", other.display()));
    refused(&format!(
        "mv /private/tmp/claude-{uid} /private/tmp/claude-{uid}-moved"
    ));
    ok(&format!(
        "mkdir -p /private/tmp/claude-{uid}/-x-jobs-{job}-worktree && rmdir /private/tmp/claude-{uid}/-x-jobs-{job}-worktree"
    ));
    // Afterwards, outside: the shared repository has one commit and no
    // ref the job made.
    let refs = git(&f.repo, &["for-each-ref", "--format=%(refname)"]);
    assert_eq!(
        String::from_utf8_lossy(&refs.stdout).trim(),
        "refs/heads/main"
    );
    let n = git(&f.repo, &["rev-list", "--count", "--all"]);
    assert_eq!(String::from_utf8_lossy(&n.stdout).trim(), "1");
}

/// Every directory from `denied`'s parent up to and including `top`.
fn ancestors(denied: &Path, top: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut d = denied.parent();
    while let Some(a) = d {
        out.push(a.to_path_buf());
        if a == top {
            break;
        }
        d = a.parent();
    }
    assert_eq!(
        out.last().map(PathBuf::as_path),
        Some(top),
        "{}",
        denied.display()
    );
    out
}

/// A denied file cannot be reached by renaming one of its ancestors away,
/// rewriting it and renaming the ancestor back: every ancestor inside an
/// allowed write area refuses the rename with EPERM.
#[test]
fn no_ancestor_of_a_denied_path_can_be_renamed() {
    let f = fixture();
    let p = &f.params;
    let profile = sandbox::render_profile(p).unwrap();
    let job = &p.job_dir;
    let g = p.worktree.join(".git");
    std::fs::create_dir_all(job.join("hooks")).unwrap();
    std::fs::create_dir_all(job.join("claude/hooks")).unwrap();
    std::fs::write(job.join("hooks.gitconfig"), "").unwrap();
    std::fs::write(job.join("claude/settings.json"), "{}").unwrap();
    let mut denied: Vec<PathBuf> = sandbox::GIT_DIR_DENIED_FILES
        .iter()
        .map(|f| g.join(f))
        .collect();
    denied.extend(
        sandbox::GIT_DIR_DENIED_DIRS
            .iter()
            .map(|d| g.join(d).join("x")),
    );
    denied.extend([
        job.join("hooks/pre-commit"),
        job.join("hooks.gitconfig"),
        job.join("claude/settings.json"),
        job.join("claude/hooks/x"),
    ]);
    let mut tried = std::collections::BTreeSet::new();
    for d in &denied {
        for a in ancestors(d, job) {
            if !tried.insert(a.clone()) {
                continue;
            }
            let to = job.join("moved");
            let out = sandboxed(
                &profile,
                job,
                &format!("/bin/mv '{}' '{}'", a.display(), to.display()),
            );
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                !out.status.success() && err.contains("Operation not permitted"),
                "renaming {} (an ancestor of {}): {out:?}",
                a.display(),
                d.display()
            );
            assert!(a.exists() && !to.exists());
        }
    }
    // Every ancestor of the clone's config and hooks was tried.
    for a in [
        job.clone(),
        p.worktree.clone(),
        g.clone(),
        g.join("objects/info"),
    ] {
        assert!(tried.contains(&a), "{}", a.display());
    }
}

/// Unix sockets are denied by default (decision 8): a socket outside the
/// job directory cannot be reached, one inside it can, and removing the
/// deny lets the first through.
#[test]
fn unix_sockets_outside_the_job_directory_are_denied() {
    let f = fixture();
    let p = &f.params;
    let profile = sandbox::render_profile(p).unwrap();
    // A socket this test owns, outside the job directory, as a tmux
    // server's or an agent's would be.
    let outside = f._tmp.path().canonicalize().unwrap().join("o.sock");
    let inside = p.job_dir.join("i.sock");
    let _a = std::os::unix::net::UnixListener::bind(&outside).unwrap();
    let _b = std::os::unix::net::UnixListener::bind(&inside).unwrap();
    let connect = |profile: &str, sock: &Path| {
        sandboxed(
            profile,
            &p.job_dir,
            &format!(
                "/usr/bin/python3 -I -c 'import socket,sys; socket.socket(socket.AF_UNIX).connect(sys.argv[1])' '{}'",
                sock.display()
            ),
        )
    };
    let out = connect(&profile, &outside);
    assert!(
        !out.status.success()
            && String::from_utf8_lossy(&out.stderr).contains("Operation not permitted"),
        "{out:?}"
    );
    assert!(connect(&profile, &inside).status.success());
    let mutant = without(&profile, "(deny network-outbound (remote unix-socket))\n");
    assert!(connect(&mutant, &outside).status.success());
}

/// The leads' tmux socket (design `design/lead-sessions-in-tmux`, section
/// 10, the macOS re-check): with a lead's tmux server running on
/// `<state_dir>/leads/tmux.sock`, a job under the profile cannot connect to
/// it, and `tmux -S <socket> ls` fails inside the job, while it works
/// outside. Skipped without tmux on PATH.
#[test]
fn the_leads_tmux_socket_is_unreachable_from_a_sandboxed_job() {
    let tmux = match Command::new("tmux").arg("-V").output() {
        Ok(o) if o.status.success() => "tmux",
        _ => {
            crate::skip::skip(None, "tmux is not installed");
            return;
        }
    };
    let f = fixture();
    let p = &f.params;
    let socket = autobahn_client::leads::state::socket(&p.state_dir);
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    assert!(autobahn_client::leads::tmux::socket_problem(&socket).is_none());
    let started = Command::new(tmux)
        .arg("-S")
        .arg(&socket)
        .args(["new-session", "-d", "-s", "lead-AB", "--", "sleep", "60"])
        .status()
        .unwrap();
    assert!(started.success());
    struct Kill<'a>(&'a str, &'a Path);
    impl Drop for Kill<'_> {
        fn drop(&mut self) {
            let _ = Command::new(self.0)
                .arg("-S")
                .arg(self.1)
                .arg("kill-server")
                .status();
        }
    }
    let _kill = Kill(tmux, &socket);
    let profile = sandbox::render_profile(p).unwrap();
    let ls = format!("{tmux} -S '{}' ls", socket.display());
    // Outside the sandbox the session is listed.
    let out = Command::new("/bin/sh").args(["-c", &ls]).output().unwrap();
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("lead-AB"),
        "{out:?}"
    );
    let inside = sandboxed(&profile, &p.job_dir, &ls);
    assert!(!inside.status.success(), "{inside:?}");
    let connect = |profile: &str| {
        sandboxed(
            profile,
            &p.job_dir,
            &format!(
                "/usr/bin/python3 -I -c 'import socket,sys; socket.socket(socket.AF_UNIX).connect(sys.argv[1])' '{}'",
                socket.display()
            ),
        )
    };
    let refused = connect(&profile);
    assert!(
        !refused.status.success()
            && String::from_utf8_lossy(&refused.stderr).contains("Operation not permitted"),
        "{refused:?}"
    );
    // The rule that refuses it: without it the job reaches the socket.
    let mutant = without(&profile, "(deny network-outbound (remote unix-socket))\n");
    let through = connect(&mutant);
    assert!(through.status.success(), "{through:?}");
}

/// Run `autobahn-client` under `profile` as a worker's MCP config starts it,
/// send it `initialize`, and return its output.
fn client_under(profile: &str, p: &ProfileParams, worker: bool) -> std::process::Output {
    use std::io::Write as _;
    let mut cmd = Command::new(sandbox::SANDBOX_EXEC);
    cmd.arg("-p")
        .arg(profile)
        .args([CLIENT, "--agent", "claude-code", "--token", "dummy"])
        .current_dir(&p.worktree)
        .env_clear()
        .env("HOME", &p.home)
        .env("PATH", "/usr/bin:/bin")
        .env("AUTOBAHN_STATE_DIR", &p.state_dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if worker {
        cmd.env("AUTOBAHN_WORKER", &p.job_id);
    }
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-06-18","capabilities":{{}},"clientInfo":{{"name":"t","version":"0"}}}}}}"#
    )
    .unwrap();
    // Closing stdin ends the server once it has answered.
    let reader = std::thread::spawn(move || child.wait_with_output().unwrap());
    std::thread::sleep(std::time::Duration::from_secs(2));
    drop(stdin);
    reader.join().unwrap()
}

/// The profile denies reading client.toml, which holds tokens. A worker's
/// client whose MCP config names that file still starts, with an empty
/// config; any other client still refuses an unreadable config (AB-2361).
#[test]
fn a_workers_client_starts_when_client_toml_is_denied() {
    let f = fixture();
    let p = &f.params;
    let profile = sandbox::render_profile(p).unwrap();
    let conf = p.home.join(".config/autobahn");
    std::fs::create_dir_all(&conf).unwrap();
    std::fs::write(
        conf.join("client.toml"),
        "server = \"http://127.0.0.1:9\"\n",
    )
    .unwrap();
    let out = client_under(&profile, p, true);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(r#""serverInfo":{"name":"autobahn-client""#),
        "{out:?}"
    );
    // Not a worker: the read is refused, which is what a worker's client
    // did before (exit 1 before any MCP reply).
    let out = client_under(&profile, p, false);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success()
            && out.stdout.is_empty()
            && stderr.contains("client.toml")
            && stderr.contains("Operation not permitted"),
        "{out:?}"
    );
}
