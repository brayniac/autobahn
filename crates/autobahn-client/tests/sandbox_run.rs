//! `sandbox-run` on Linux (AB-2516): each property under the real wrapper,
//! against a scratch layout under `/tmp` (never the real `$HOME`), and one
//! mutant per property that removes its rule from the spec, or, for what
//! the spec cannot express, the debug-only `AUTOBAHN_SANDBOX_RUN_MUTANT`.
//!
//! The probe is this test binary itself: `sandbox-run` execs it with
//! `--exact probe`, and the `probe` test does the operation named in
//! `AB2516_PROBE` and prints one `PROBE-RESULT` line.
//!
//! On a kernel or machine where `sandbox-run` refuses (no
//! `RESOLVE_UNIX`, no unprivileged user namespaces), each test checks the
//! refusal and skips, or fails with `AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN=1`.
#![cfg(target_os = "linux")]

#[path = "../../../test-support/skip.rs"]
mod skip;

use std::io::Read as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use autobahn_client::sandbox_linux::{self, JobRules, MUTANT_ENV, ReadWalk, RulesetSpec};

const CLIENT: &str = env!("CARGO_BIN_EXE_autobahn-client");

fn errno_of(e: &std::io::Error) -> String {
    format!("errno {}", e.raw_os_error().unwrap_or(-1))
}

fn res(r: std::io::Result<impl Sized>) -> String {
    match r {
        Ok(_) => "ok".into(),
        Err(e) => errno_of(&e),
    }
}

fn last_errno() -> String {
    errno_of(&std::io::Error::last_os_error())
}

/// The probe, run inside the sandbox. Passes trivially outside it.
#[test]
fn probe() {
    let Ok(op) = std::env::var("AB2516_PROBE") else {
        return;
    };
    let a1 = std::env::var("AB2516_ARG1").unwrap_or_default();
    let a2 = std::env::var("AB2516_ARG2").unwrap_or_default();
    let out = match op.as_str() {
        "read" => res(std::fs::read(&a1)),
        "stat" => res(std::fs::metadata(&a1)),
        "write" => res(std::fs::write(&a1, "w")),
        "rename" => res(std::fs::rename(&a1, &a2)),
        "link" => res(std::fs::hard_link(&a1, &a2)),
        "unix" => res(UnixStream::connect(&a1)),
        "abstract" => {
            use std::os::linux::net::SocketAddrExt;
            let addr = std::os::unix::net::SocketAddr::from_abstract_name(a1.as_bytes()).unwrap();
            res(UnixStream::connect_addr(&addr))
        }
        "tcp" => res(std::net::TcpStream::connect((
            "127.0.0.1",
            a1.parse().unwrap(),
        ))),
        "kill" => {
            let pid: i32 = a1.parse().unwrap();
            if unsafe { libc::kill(pid, 0) } == 0 {
                "ok".into()
            } else {
                last_errno()
            }
        }
        "proc" => {
            let mut pids: Vec<i32> = std::fs::read_dir("/proc")
                .unwrap()
                .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
                .collect();
            pids.sort();
            format!("{pids:?}")
        }
        "status" => {
            let s = std::fs::read_to_string("/proc/self/status").unwrap();
            s.lines()
                .filter(|l| l.starts_with("NoNewPrivs:") || l.starts_with("Cap"))
                .map(|l| l.split_whitespace().collect::<Vec<_>>().join("="))
                .collect::<Vec<_>>()
                .join(",")
        }
        "uid" => format!("{}", unsafe { libc::getuid() }),
        "keyring" => {
            // keyctl(KEYCTL_GET_KEYRING_ID, KEY_SPEC_SESSION_KEYRING, 0),
            // add_key("user", ...) to the process keyring, request_key.
            let mut v = Vec::new();
            let r = unsafe { libc::syscall(libc::SYS_keyctl, 0, -3, 0) };
            v.push(if r < 0 { last_errno() } else { "ok".into() });
            let r = unsafe {
                libc::syscall(
                    libc::SYS_add_key,
                    c"user".as_ptr(),
                    c"ab2516".as_ptr(),
                    c"x".as_ptr(),
                    1usize,
                    -2,
                )
            };
            v.push(if r < 0 { last_errno() } else { "ok".into() });
            let r = unsafe {
                libc::syscall(
                    libc::SYS_request_key,
                    c"user".as_ptr(),
                    c"ab2516-none".as_ptr(),
                    std::ptr::null::<libc::c_char>(),
                    0,
                )
            };
            v.push(if r < 0 { last_errno() } else { "ok".into() });
            v.join(",")
        }
        other => panic!("unknown probe {other}"),
    };
    println!("PROBE-RESULT {out}");
}

struct Fx {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    canary_dir: PathBuf,
    canary: PathBuf,
    job: PathBuf,
    worktree: PathBuf,
    outside: PathBuf,
    probe_exe: PathBuf,
}

fn fx() -> Fx {
    // Under /tmp, so the walk never goes beneath the real $HOME: /home is
    // denied whole when $HOME is not under it.
    let tmp = tempfile::Builder::new()
        .prefix("ab2516")
        .tempdir_in("/tmp")
        .unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let home = root.join("home");
    let canary_dir = root.join("state/sandbox-selftest/canary");
    let canary = canary_dir.join("c");
    let job = root.join("job");
    let worktree = job.join("worktree");
    let outside = root.join("outside");
    for d in [
        &home.join(".ssh"),
        &canary_dir,
        &worktree,
        &job.join("tmp"),
        &outside,
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(&canary, "canary\n").unwrap();
    std::fs::write(home.join(".ssh/id"), "key\n").unwrap();
    Fx {
        _tmp: tmp,
        root,
        home,
        canary_dir,
        canary,
        job,
        worktree,
        outside,
        probe_exe: std::env::current_exe().unwrap().canonicalize().unwrap(),
    }
}

impl Fx {
    fn rules(&self) -> JobRules {
        JobRules {
            walk: ReadWalk {
                root: PathBuf::from("/"),
                home: self.home.clone(),
                deny: vec![self.canary_dir.clone()],
                grants: vec![self.probe_exe.clone()],
            },
            write_trees: vec![self.worktree.clone(), self.job.join("tmp")],
            unix_sockets: vec![self.job.clone()],
            tcp_ports: vec![],
        }
    }

    fn spec(&self, edit: impl FnOnce(&mut JobRules, &mut Option<RulesetSpec>)) -> RulesetSpec {
        let mut r = self.rules();
        let mut over = None;
        edit(&mut r, &mut over);
        let mut spec = sandbox_linux::job_spec(&r).unwrap();
        if let Some(o) = over {
            spec = o;
        }
        spec
    }

    fn write_spec(&self, spec: &RulesetSpec) -> PathBuf {
        let p = self.root.join("spec.json");
        std::fs::write(&p, serde_json::to_string(spec).unwrap()).unwrap();
        p
    }

    fn run(
        &self,
        spec: &RulesetSpec,
        mutant: &str,
        program: &[&str],
        env: &[(&str, &str)],
    ) -> Output {
        let sp = self.write_spec(spec);
        let mut c = Command::new(CLIENT);
        c.arg("sandbox-run")
            .arg("--spec")
            .arg(&sp)
            .arg("--")
            .args(program);
        c.env(MUTANT_ENV, mutant);
        for (k, v) in env {
            c.env(k, v);
        }
        c.stdin(Stdio::null());
        c.output().unwrap()
    }

    /// Runs probe `op` under `spec` with `mutant` and returns its result.
    fn probe(&self, spec: &RulesetSpec, mutant: &str, op: &str, a1: &str, a2: &str) -> String {
        let exe = self.probe_exe.to_str().unwrap();
        let out = self.run(
            spec,
            mutant,
            &[
                exe,
                "--exact",
                "probe",
                "--nocapture",
                "--test-threads=1",
                "-q",
            ],
            &[
                ("AB2516_PROBE", op),
                ("AB2516_ARG1", a1),
                ("AB2516_ARG2", a2),
            ],
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        match stdout.lines().find_map(|l| l.strip_prefix("PROBE-RESULT ")) {
            Some(r) => r.to_string(),
            None => panic!(
                "probe {op} gave no result: status {:?}\nstdout {stdout}\nstderr {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            ),
        }
    }
}

/// Whether `sandbox-run` works here. If not, checks that it refused (exit
/// 125, a message) and skips the test, or fails it with
/// `AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN=1` (`test-support/skip.rs`).
fn supported(f: &Fx) -> bool {
    let out = f.run(&f.spec(|_, _| {}), "", &["/bin/true"], &[]);
    if out.status.success() {
        return true;
    }
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(125), "{err}");
    assert!(err.contains("refusing"), "{err}");
    skip::skip(
        Some(skip::REQUIRE_SANDBOX_RUN),
        &format!("sandbox-run refuses on this machine: {err}"),
    );
    false
}

const EACCES: &str = "errno 13";
const EPERM: &str = "errno 1";
const EXDEV: &str = "errno 18";

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

#[test]
fn canary_read_denied_stat_allowed() {
    let f = fx();
    if !supported(&f) {
        return;
    }
    let spec = f.spec(|_, _| {});
    assert_eq!(f.probe(&spec, "", "read", s(&f.canary), ""), EACCES);
    assert_eq!(f.probe(&spec, "", "stat", s(&f.canary), ""), "ok");
    // A denied path under the scratch $HOME too.
    assert_eq!(
        f.probe(&spec, "", "read", s(&f.home.join(".ssh/id")), ""),
        EACCES
    );
    // Control: an allowed file reads.
    assert_eq!(f.probe(&spec, "", "read", "/etc/hosts", ""), "ok");
    // Mutant: the canary not denied.
    let m = f.spec(|r, _| r.walk.deny.clear());
    assert_eq!(f.probe(&m, "", "read", s(&f.canary), ""), "ok");
}

#[test]
fn write_outside_write_trees_denied() {
    let f = fx();
    if !supported(&f) {
        return;
    }
    let target = f.outside.join("new");
    let spec = f.spec(|_, _| {});
    assert_eq!(f.probe(&spec, "", "write", s(&target), ""), EACCES);
    assert_eq!(
        f.probe(&spec, "", "write", s(&f.worktree.join("ok")), ""),
        "ok"
    );
    let m = f.spec(|r, _| r.write_trees.push(f.outside.clone()));
    assert_eq!(f.probe(&m, "", "write", s(&target), ""), "ok");
}

#[test]
fn write_tree_cannot_be_renamed() {
    let f = fx();
    if !supported(&f) {
        return;
    }
    let to = f.job.join("moved");
    let spec = f.spec(|_, _| {});
    assert_eq!(f.probe(&spec, "", "rename", s(&f.worktree), s(&to)), EACCES);
    // Mutant: a right on the job directory itself.
    let m = f.spec(|r, _| r.write_trees.push(f.job.clone()));
    assert_eq!(f.probe(&m, "", "rename", s(&f.worktree), s(&to)), "ok");
}

#[test]
fn canary_hard_link_refused() {
    let f = fx();
    if !supported(&f) {
        return;
    }
    let to = f.worktree.join("c-link");
    let spec = f.spec(|_, _| {});
    assert_eq!(f.probe(&spec, "", "link", s(&f.canary), s(&to)), EXDEV);
    // Mutant: the canary directory with the same rights as the worktree
    // (writable, and its sockets allowed like the job directory's), so a
    // link moves it to no more rights than it had.
    let m = f.spec(|r, _| {
        r.walk.deny.clear();
        r.write_trees.push(f.canary_dir.clone());
        r.unix_sockets.push(f.canary_dir.clone());
    });
    assert_eq!(f.probe(&m, "", "link", s(&f.canary), s(&to)), "ok");
}

#[test]
fn pathname_unix_socket_outside_denied() {
    let f = fx();
    if !supported(&f) {
        return;
    }
    let sock = f.outside.join("s.sock");
    let _l = UnixListener::bind(&sock).unwrap();
    let inside = f.job.join("in.sock");
    let _l2 = UnixListener::bind(&inside).unwrap();
    let spec = f.spec(|_, _| {});
    assert_eq!(f.probe(&spec, "", "unix", s(&sock), ""), EACCES);
    assert_eq!(f.probe(&spec, "", "unix", s(&inside), ""), "ok");
    let m = f.spec(|r, _| r.unix_sockets.push(sock.clone()));
    assert_eq!(f.probe(&m, "", "unix", s(&sock), ""), "ok");
}

#[test]
fn abstract_unix_socket_scoped() {
    use std::os::linux::net::SocketAddrExt;
    let f = fx();
    if !supported(&f) {
        return;
    }
    let name = format!("ab2516-{}-{}", std::process::id(), f.root.display());
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
    let _l = UnixListener::bind_addr(&addr).unwrap();
    let spec = f.spec(|_, _| {});
    assert_eq!(f.probe(&spec, "", "abstract", &name, ""), EPERM);
    let mut m = spec.clone();
    m.scope_abstract_unix = false;
    assert_eq!(f.probe(&m, "", "abstract", &name, ""), "ok");
}

#[test]
fn tcp_connect_only_to_allowed_ports() {
    let f = fx();
    if !supported(&f) {
        return;
    }
    let allowed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let ap = allowed.local_addr().unwrap().port();
    let op = other.local_addr().unwrap().port();
    let spec = f.spec(|r, _| r.tcp_ports.push(ap));
    assert_eq!(f.probe(&spec, "", "tcp", &op.to_string(), ""), EACCES);
    assert_eq!(f.probe(&spec, "", "tcp", &ap.to_string(), ""), "ok");
    // Mutants: the allowed port's rule removed; the other port's added.
    let m = f.spec(|_, _| {});
    assert_eq!(f.probe(&m, "", "tcp", &ap.to_string(), ""), EACCES);
    let m = f.spec(|r, _| r.tcp_ports.extend([ap, op]));
    assert_eq!(f.probe(&m, "", "tcp", &op.to_string(), ""), "ok");
}

#[test]
fn signals_outside_fail() {
    let f = fx();
    if !supported(&f) {
        return;
    }
    let me = std::process::id().to_string();
    let spec = f.spec(|_, _| {});
    // The test's pid: not in the namespace, and out of scope.
    assert_ne!(f.probe(&spec, "", "kill", &me, ""), "ok");
    // The namespace's init is outside the Landlock domain.
    assert_eq!(f.probe(&spec, "", "kill", "1", ""), EPERM);
    let mut m = spec.clone();
    m.scope_signal = false;
    assert_eq!(f.probe(&m, "", "kill", "1", ""), "ok");
    // Both layers removed: the test's pid is reachable.
    assert_eq!(f.probe(&m, "no-pid-namespace", "kill", &me, ""), "ok");
}

#[test]
fn proc_lists_only_namespace_pids() {
    let f = fx();
    if !supported(&f) {
        return;
    }
    let spec = f.spec(|_, _| {});
    // The init and the probe.
    assert_eq!(f.probe(&spec, "", "proc", "", ""), "[1, 2]");
    let m = f.probe(&spec, "no-pid-namespace", "proc", "", "");
    assert_ne!(m, "[1, 2]");
    assert!(m.contains(&std::process::id().to_string()), "{m}");
}

#[test]
fn no_new_privs_and_no_capabilities() {
    let f = fx();
    if !supported(&f) {
        return;
    }
    let spec = f.spec(|_, _| {});
    let st = f.probe(&spec, "", "status", "", "");
    assert!(st.contains("NoNewPrivs:=1"), "{st}");
    for cap in ["CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb"] {
        assert!(
            st.contains(&format!("{cap}:=0000000000000000")),
            "{cap}: {st}"
        );
    }
    let m = f.probe(&spec, "no-no-new-privs", "status", "", "");
    assert!(m.contains("NoNewPrivs:=0"), "{m}");
    let m = f.probe(&spec, "no-cap-drop", "status", "", "");
    assert!(!m.contains("CapBnd:=0000000000000000"), "{m}");
}

#[test]
fn uid_unchanged() {
    let f = fx();
    if !supported(&f) {
        return;
    }
    let uid = unsafe { libc::getuid() }.to_string();
    let spec = f.spec(|_, _| {});
    assert_eq!(f.probe(&spec, "", "uid", "", ""), uid);
    if uid != "0" {
        assert_eq!(f.probe(&spec, "map-root", "uid", "", ""), "0");
    }
}

#[test]
fn keyring_calls_denied() {
    let f = fx();
    if !supported(&f) {
        return;
    }
    let spec = f.spec(|_, _| {});
    assert_eq!(
        f.probe(&spec, "", "keyring", "", ""),
        format!("{EPERM},{EPERM},{EPERM}")
    );
    let m = f.probe(&spec, "no-seccomp", "keyring", "", "");
    assert!(m.split(',').all(|r| r != EPERM), "{m}");
}

/// Pids of processes whose command line holds `marker`.
fn pids_with(marker: &str) -> Vec<i32> {
    let mut v = Vec::new();
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let mut s = String::new();
        if let Ok(mut fh) = std::fs::File::open(e.path().join("cmdline")) {
            let _ = fh.read_to_string(&mut s);
        }
        if s.split('\0').any(|a| a == marker) {
            v.push(pid);
        }
    }
    v
}

#[test]
fn setsid_background_child_dies_with_the_namespace() {
    let f = fx();
    if !supported(&f) {
        return;
    }
    // A unique sleep length marks the child.
    let n = std::process::id() % 100_000;
    let marker = format!("600.{n:05}1");
    let script = format!("setsid sleep {marker} </dev/null >/dev/null 2>&1 &");
    let spec = f.spec(|_, _| {});
    let out = f.run(&spec, "", &["/bin/sh", "-c", &script], &[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(pids_with(&marker), Vec::<i32>::new());
    // Mutant: no PID namespace, and the child outlives sandbox-run.
    let marker = format!("600.{n:05}2");
    let script = format!("setsid sleep {marker} </dev/null >/dev/null 2>&1 &");
    let out = f.run(&spec, "no-pid-namespace", &["/bin/sh", "-c", &script], &[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut left = Vec::new();
    for _ in 0..50 {
        left = pids_with(&marker);
        if !left.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    for p in &left {
        unsafe { libc::kill(*p, libc::SIGKILL) };
    }
    assert!(!left.is_empty(), "the mutant's child did not survive");
}

#[test]
fn exit_status_and_signals_pass_through() {
    let f = fx();
    if !supported(&f) {
        return;
    }
    let spec = f.spec(|_, _| {});
    let out = f.run(&spec, "", &["/bin/sh", "-c", "exit 7"], &[]);
    assert_eq!(out.status.code(), Some(7));
    // SIGTERM to sandbox-run reaches the program through the init. The
    // program prints a line once its trap is set, and the signal goes only
    // then: a fixed wait lost the race on a loaded machine (AB-5479).
    let sp = f.write_spec(&spec);
    let mut child = Command::new(CLIENT)
        .arg("sandbox-run")
        .arg("--spec")
        .arg(&sp)
        .args([
            "--",
            "/bin/sh",
            "-c",
            "trap 'exit 9' TERM; echo trap-set; while :; do sleep 0.05; done",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let limit = std::time::Duration::from_secs(120);
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead as _;
        let mut line = String::new();
        let _ = stdout.read_line(&mut line);
        let _ = tx.send(line);
    });
    let line = rx.recv_timeout(limit);
    match line.as_deref().map(str::trim) {
        Ok("trap-set") => {}
        // The output ended before the line: the program, or sandbox-run,
        // has ended or is ending, so wait for it rather than kill it, and
        // name how it ended (AB-5504).
        Ok("") => {
            let st = wait_within(&mut child, limit);
            panic!("the program's output ended before its trap-set line: {st}");
        }
        _ => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("no trap-set line from the program within {limit:?}: {line:?}");
        }
    }
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let st = wait_within(&mut child, limit);
    assert_eq!(st.code(), Some(9));
}

/// Waits for `child` for up to `limit`; past it, kills it and panics.
fn wait_within(
    child: &mut std::process::Child,
    limit: std::time::Duration,
) -> std::process::ExitStatus {
    let start = std::time::Instant::now();
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            return st;
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the program did not exit within {limit:?} of the signal");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn refuses_without_resolve_unix() {
    let f = fx();
    let spec = f.spec(|_, _| {});
    let out = f.run(&spec, "reject-resolve-unix", &["/bin/true"], &[]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(125), "{err}");
    assert!(
        err.contains("RESOLVE_UNIX") || err.contains("not available"),
        "{err}"
    );
    assert!(err.contains("refusing"), "{err}");
}

#[test]
fn bad_arguments_refused() {
    let out = Command::new(CLIENT)
        .args(["sandbox-run", "--", "/bin/true"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let f = fx();
    let p = f.root.join("bad.json");
    std::fs::write(&p, r#"{"read_trees": "/"}"#).unwrap();
    let out = Command::new(CLIENT)
        .arg("sandbox-run")
        .arg("--spec")
        .arg(&p)
        .args(["--", "/bin/true"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125));
}
