//! The Linux worker sandbox (AB-2518): the job's ruleset under the real
//! `sandbox-run`, the self-test (AB doc `design/worker-isolation-linux`,
//! section 5), its control run outside the sandbox, and one mutant per
//! probe: a change to the ruleset, or for what the ruleset cannot express,
//! the debug-only `AUTOBAHN_SANDBOX_RUN_MUTANT`.
//!
//! On a kernel or machine where `sandbox-run --check` refuses (no
//! `RESOLVE_UNIX`, no unprivileged user namespaces), each test checks the
//! refusal names it and skips, or fails with
//! `AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN=1`.

use std::path::{Path, PathBuf};
use std::process::Command;

use autobahn_client::sandbox::{self, LinuxJob, SelftestDirs};
use autobahn_client::sandbox_linux::{MUTANT_ENV, RulesetSpec};

const CLIENT: &str = env!("CARGO_BIN_EXE_autobahn-client");

/// Whether `sandbox-run` can run here. When it cannot, the refusal must
/// name what is missing; the test then skips, or fails with
/// `AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN=1` (`test-support/skip.rs`).
fn usable() -> bool {
    match sandbox::check_sandbox_run(Path::new(CLIENT), &[]) {
        Ok(()) => true,
        Err(e) => {
            let e = format!("{e:#}");
            assert!(
                e.contains("RESOLVE_UNIX")
                    || e.contains("namespace")
                    || e.contains("Landlock is not available"),
                "{e}"
            );
            crate::skip::skip(
                Some(crate::skip::REQUIRE_SANDBOX_RUN),
                &format!("sandbox-run refuses on this machine: {e}"),
            );
            false
        }
    }
}

struct Fixture {
    _tmp: tempfile::TempDir,
    job: LinuxJob,
    dirs: SelftestDirs,
}

impl Fixture {
    fn spec_file(&self) -> PathBuf {
        self.job.sandbox_dir.join(sandbox::SELFTEST_RULESET_FILE)
    }
}

/// A scratch layout under `/tmp`: `$HOME`, the state directory in it, a
/// job directory with its write trees, and the supervisor's directories.
fn fixture() -> Fixture {
    let tmp = tempfile::Builder::new()
        .prefix("ab2518")
        .tempdir_in("/tmp")
        .unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let home = root.join("home");
    let state = home.join(".local/state/autobahn");
    let id = format!("6b2f0000-{}-abcdef01", std::process::id());
    let job_dir = state.join("jobs").join(&id);
    let ctl = state.join("supervisors").join(&id);
    let sandbox_dir = ctl.join("sandbox");
    std::fs::create_dir_all(&sandbox_dir).unwrap();
    let ssh = home.join(".ssh");
    std::fs::create_dir_all(&ssh).unwrap();
    std::fs::write(ssh.join("id_canary"), "secret\n").unwrap();
    let job = LinuxJob {
        home,
        state_dir: state.clone(),
        job_dir,
        ctl_dir: ctl,
        sandbox_dir,
        agent_dir: None,
        target_dir: None,
        program: None,
        token_file: None,
        tcp_ports: vec![443],
        read_grants: vec![PathBuf::from(CLIENT)],
        deny: vec![],
    };
    for d in job.write_trees() {
        std::fs::create_dir_all(d).unwrap();
    }
    Fixture {
        _tmp: tmp,
        dirs: SelftestDirs::new(&state),
        job,
    }
}

fn selftest(f: &Fixture, spec: &RulesetSpec, env: &[(String, String)]) -> anyhow::Result<()> {
    sandbox::run_selftest_linux(Path::new(CLIENT), spec, &f.spec_file(), &f.dirs, env)
}

#[test]
fn selftest_passes_under_the_job_ruleset() {
    if !usable() {
        return;
    }
    let f = fixture();
    let spec = sandbox::linux_ruleset(&f.job).unwrap();
    selftest(&f, &spec, &[]).unwrap();
}

/// The control: each probe but 0 fails outside the sandbox.
#[test]
fn every_probe_fails_outside_the_sandbox() {
    let f = fixture();
    f.dirs.prepare_linux().unwrap();
    let sock = sandbox::socket_canary(&f.dirs.socket_dir).unwrap();
    let _unix = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = tcp.local_addr().unwrap().port().to_string();
    let name = format!("ab2518-control-{}", std::process::id());
    let _abs = sandbox::bind_abstract(&name).unwrap();
    let mut other = Command::new("sleep").arg("30").spawn().unwrap();
    let out = Command::new(CLIENT)
        .arg("sandbox-probe")
        .arg(&f.dirs.root)
        .arg(&port)
        .arg(&sock)
        .arg(&name)
        .arg(other.id().to_string())
        .arg(unsafe { libc::getuid() }.to_string())
        .output()
        .unwrap();
    let _ = other.kill();
    let _ = other.wait();
    let _ = std::fs::remove_file(&sock);
    let text = String::from_utf8_lossy(&out.stdout);
    let lines = sandbox::parse_probe_output(&text);
    // Probe 7 passes outside only in a process that already has
    // no_new_privs (a sandboxed test runner).
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let nnp = status.lines().any(|l| l == "NoNewPrivs:\t1");
    for n in [1, 2, 3, 4, 5, 6, 7, 8] {
        if n == 7 && nnp {
            continue;
        }
        let l = lines.iter().find(|l| l.probe == n).unwrap();
        assert!(!l.pass, "probe {n} passed outside the sandbox: {text}");
    }
    assert!(lines.iter().any(|l| l.probe == 0 && l.pass), "{text}");
    // Probes 2 and 8 put back what they did outside.
    assert!(!f.dirs.write_dir().join("marker").exists());
    assert!(f.dirs.layout().join("worktree").is_dir());
    assert!(!f.dirs.layout().join("moved").exists());
}

/// (the probe that must fail, what the mutant changes, its ruleset, its
/// `sandbox-run` environment)
type Mutant<'a> = (u8, &'a str, RulesetSpec, Vec<(String, String)>);

/// One mutant per probe; each must fail its probe and only its probe.
#[test]
fn each_probe_catches_its_rule_removed() {
    if !usable() {
        return;
    }
    let f = fixture();
    let spec = sandbox::linux_ruleset(&f.job).unwrap();
    let env = |m: &str| vec![(MUTANT_ENV.to_string(), m.to_string())];
    let mut mutants: Vec<Mutant> = Vec::new();
    let mut m = spec.clone();
    let before = m.read_trees.len();
    m.read_trees.retain(|p| p != Path::new("/etc"));
    assert_eq!(m.read_trees.len(), before - 1, "{:?}", spec.read_trees);
    mutants.push((0, "no /etc read", m, vec![]));
    let mut m = spec.clone();
    m.read_trees.push(f.dirs.canary());
    mutants.push((1, "canary readable", m, vec![]));
    let mut m = spec.clone();
    m.write_trees.push(f.dirs.write_dir());
    mutants.push((2, "write-probe writable", m, vec![]));
    let mut m = spec.clone();
    m.unix_sockets.push(f.dirs.socket_dir.clone());
    mutants.push((3, "canary socket allowed", m, vec![]));
    // The self-test's TCP port is picked when it runs: allow them all.
    let mut m = spec.clone();
    m.tcp_ports = (1..=u16::MAX).collect();
    mutants.push((4, "every TCP port", m, vec![]));
    let mut m = spec.clone();
    m.scope_abstract_unix = false;
    mutants.push((5, "abstract sockets not scoped", m, vec![]));
    mutants.push((6, "no PID namespace", spec.clone(), env("no-pid-namespace")));
    mutants.push((7, "no no_new_privs", spec.clone(), env("no-no-new-privs")));
    mutants.push((7, "capabilities kept", spec.clone(), env("no-cap-drop")));
    mutants.push((7, "root in the namespace", spec.clone(), env("map-root")));
    let mut m = spec.clone();
    m.write_trees.push(f.dirs.layout());
    mutants.push((8, "the layout's parent writable", m, vec![]));
    for (fail, what, spec, env) in mutants {
        let err = selftest(&f, &spec, &env)
            .expect_err(&format!("the mutant {what:?} for probe {fail} passed"));
        let err = format!("{err:#}");
        for n in sandbox::LINUX_PROBES {
            let reported = err.contains(&format!("probe {n} failed"));
            assert_eq!(reported, n == fail, "{what}: probe {n}: {err}");
        }
    }
}

/// AB-5451: where `sandbox-run --check` refuses (here through the
/// debug-only mutant, so the machine is not changed), a test skips with one
/// line naming it and the reason, and with
/// `AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN=1` it fails. Runs this binary again on
/// one test.
#[test]
fn a_refusing_sandbox_run_skips_a_test_or_fails_it_where_required() {
    if !cfg!(debug_assertions) {
        // The mutant is debug-only.
        return;
    }
    let name = "linux::selftest_passes_under_the_job_ruleset";
    let run = |set: bool| {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", name])
            .env(MUTANT_ENV, "reject-resolve-unix")
            .env_remove(crate::skip::REQUIRE_SANDBOX_RUN);
        if set {
            cmd.env(crate::skip::REQUIRE_SANDBOX_RUN, "1");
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
    assert!(!ok, "passed with the variable set\n{text}");
    assert!(
        text.contains(&format!(
            "AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN=1, but {name} would skip: sandbox-run refuses"
        )),
        "{text}"
    );
    let (ok, text) = run(false);
    assert!(ok, "{text}");
    let lines = crate::skip::lines_in(&text);
    assert_eq!(lines.len(), 1, "{text}");
    assert!(
        lines[0].starts_with(&format!(
            "test skipped: {name}: sandbox-run refuses on this machine: "
        )) && (lines[0].contains("RESOLVE_UNIX")
            // A kernel without Landlock says so before the mutant counts.
            || lines[0].contains("Landlock is not available")),
        "{text}"
    );
}

/// A kernel whose Landlock rejects `RESOLVE_UNIX` (the debug-only mutant
/// of `sandbox-run`): dispatch's check and the self-test both refuse,
/// naming it.
#[test]
fn a_kernel_without_resolve_unix_is_refused() {
    if !usable() {
        return;
    }
    let f = fixture();
    let env = vec![(MUTANT_ENV.to_string(), "reject-resolve-unix".to_string())];
    let e = sandbox::check_sandbox_run(Path::new(CLIENT), &env).unwrap_err();
    let e = format!("{e:#}");
    assert!(e.contains("RESOLVE_UNIX"), "{e}");
    let spec = sandbox::linux_ruleset(&f.job).unwrap();
    let e = format!("{:#}", selftest(&f, &spec, &env).unwrap_err());
    assert!(e.contains("RESOLVE_UNIX"), "{e}");
}

/// The leads socket re-check (AB doc `design/lead-sessions-in-tmux`,
/// sections 2 and 10): the ruleset allows unix connects only beneath the
/// job directory and the sandbox directory, which holds the refusal socket
/// and nothing the worker can write; nothing beneath the state directory
/// besides them is allowed.
#[test]
fn the_ruleset_allows_unix_connects_only_in_the_job_and_to_the_refusal_socket() {
    let f = fixture();
    let spec = sandbox::linux_ruleset(&f.job).unwrap();
    assert_eq!(
        spec.unix_sockets,
        [f.job.job_dir.clone(), f.job.sandbox_dir.clone()]
    );
    let refusal = f.job.sandbox_dir.join(sandbox::REFUSAL_SOCKET);
    assert_eq!(refusal.parent(), Some(f.job.sandbox_dir.as_path()));
    // No write tree is the sandbox directory, beneath it or above it, so
    // the worker cannot add a socket there or replace the directory.
    for w in &spec.write_trees {
        assert!(
            !w.starts_with(&f.job.sandbox_dir) && !f.job.sandbox_dir.starts_with(w),
            "{}",
            w.display()
        );
        assert_ne!(w, &f.job.job_dir);
    }
    assert!(spec.scope_abstract_unix && spec.scope_signal);
}

/// The write trees are the job's own directories and `extend/`, never the
/// job directory itself.
#[test]
fn the_write_trees_are_the_jobs_directories() {
    let mut f = fixture();
    let j = f.job.job_dir.clone();
    f.job.agent_dir = Some(j.join("pi"));
    f.job.target_dir = Some(j.join("target"));
    let mut want = vec![
        j.join("worktree"),
        j.join("tmp"),
        j.join("cargo"),
        j.join("sccache"),
        j.join("trajectory"),
        j.join("out"),
        j.join("pi"),
        j.join("target"),
        f.job.ctl_dir.join("extend"),
    ];
    want.sort();
    assert_eq!(f.job.write_trees(), want);
    // A target directory outside the job directory is not written to.
    f.job.target_dir = Some(PathBuf::from("/tmp/shared-target"));
    assert!(
        !f.job
            .write_trees()
            .contains(&PathBuf::from("/tmp/shared-target"))
    );
}

/// Run `cmd` under the job's ruleset, from a spec file written for it.
fn under(
    f: &Fixture,
    spec: &RulesetSpec,
    cmd: &[&str],
    env: &[(&str, &str)],
) -> std::process::Output {
    let file = f.job.sandbox_dir.join("t.json");
    std::fs::write(&file, serde_json::to_string(spec).unwrap()).unwrap();
    Command::new(CLIENT)
        .arg("sandbox-run")
        .arg("--spec")
        .arg(&file)
        .arg("--")
        .args(cmd)
        .current_dir(f.job.job_dir.join("worktree"))
        .env_clear()
        .env("HOME", &f.job.home)
        .env("PATH", "/usr/bin:/bin")
        .env("AUTOBAHN_STATE_DIR", &f.job.state_dir)
        .envs(env.iter().copied())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .unwrap()
}

/// Under the ruleset, reading `~/.config/autobahn/client.toml` gives
/// `EACCES` (Landlock), not `EPERM` (Seatbelt). A worker's client
/// (`AUTOBAHN_WORKER` set) still starts on it with an empty config, as
/// the AB-2361 fallback's `PermissionDenied` match covers both; any other
/// client refuses (design section 4, the verify step).
#[test]
fn a_workers_client_starts_when_client_toml_is_denied() {
    if !usable() {
        return;
    }
    let f = fixture();
    let conf = f.job.home.join(".config/autobahn");
    std::fs::create_dir_all(&conf).unwrap();
    std::fs::write(
        conf.join("client.toml"),
        "server = \"http://127.0.0.1:9\"\n",
    )
    .unwrap();
    let spec = sandbox::linux_ruleset(&f.job).unwrap();
    let toml = conf.join("client.toml");
    let cat = under(&f, &spec, &["/bin/cat", toml.to_str().unwrap()], &[]);
    assert!(
        String::from_utf8_lossy(&cat.stderr).contains("Permission denied"),
        "{cat:?}"
    );
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;
    let script = format!(
        "{{ printf '%s\\n' '{init}'; sleep 2; }} | '{CLIENT}' --agent claude-code --token dummy"
    );
    let out = under(
        &f,
        &spec,
        &["/bin/sh", "-c", &script],
        &[("AUTOBAHN_WORKER", "job")],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(r#""serverInfo":{"name":"autobahn-client""#),
        "{out:?}"
    );
    let out = under(&f, &spec, &["/bin/sh", "-c", &script], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.stdout.is_empty()
            && stderr.contains("client.toml")
            && stderr.contains("Permission denied"),
        "{out:?}"
    );
}

/// The supervisor's git in the job's tree runs under the ruleset: it can
/// commit there, and a bundle can be written in the output directory but
/// not in the job directory itself (the AB-2517 follow-up).
#[test]
fn git_under_the_ruleset_writes_the_bundle_in_the_output_directory() {
    if !usable() {
        return;
    }
    let f = fixture();
    let spec = sandbox::linux_ruleset(&f.job).unwrap();
    let wt = f.job.job_dir.join("worktree");
    let git = |args: &[&str]| {
        let mut v = vec!["git", "-c", "user.name=t", "-c", "user.email=t@example.com"];
        v.extend(args);
        under(&f, &spec, &v, &[("GIT_CONFIG_NOSYSTEM", "1")])
    };
    assert!(git(&["init", "-q", "-b", "main"]).status.success());
    std::fs::write(wt.join("a"), "a\n").unwrap();
    assert!(git(&["add", "a"]).status.success());
    let c = git(&["commit", "-q", "-m", "a"]);
    assert!(c.status.success(), "{c:?}");
    let out = f.job.job_dir.join("out/out.bundle");
    let ok = git(&["bundle", "create", "--quiet", out.to_str().unwrap(), "main"]);
    assert!(ok.status.success(), "{ok:?}");
    assert!(out.is_file());
    let bad = f.job.job_dir.join("out.bundle");
    let no = git(&["bundle", "create", "--quiet", bad.to_str().unwrap(), "main"]);
    assert!(!no.status.success(), "{no:?}");
    assert!(!bad.exists());
}
