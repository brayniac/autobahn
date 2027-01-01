//! Job supervisors (docs/design.md, "Job supervisors", subsection 8): jobs
//! that outlive the client that dispatched them, cancel from another
//! client, recovery of a dead supervisor, signals, and the queue. Each test
//! names its row in the design's table.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use autobahn_client::config::{
    Billing, Config, GatewayConfig, HostConfig, LeadsConfig, RoleConfig, SweepConfig, WorkerConfig,
};
use autobahn_client::dispatch::{DispatchHooks, Dispatcher, JobState, Options};
use autobahn_client::supervisor::Hooks;
use autobahn_client::tracker::Tracker;
use autobahn_server::api;
use autobahn_server::clock::Clock;
use autobahn_server::model::{Actor, TaskState};
use autobahn_server::service::{ActorSettings, NewTask, Service};
use serde_json::{Value, json};

#[path = "supervisor/bundle_push.rs"]
mod bundle_push;
#[path = "supervisor/gateway.rs"]
mod gateway;
#[path = "supervisor/groups.rs"]
mod groups;
#[path = "supervisor/roles.rs"]
mod roles;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = hygiene::git_command(dir, args).output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Setup {
    /// First, so the server stops before `tmp`, which holds its database,
    /// is removed.
    _server: ServerThread,
    svc: Service,
    admin: Actor,
    tmp: tempfile::TempDir,
    remote: PathBuf,
    repo: PathBuf,
    base: String,
    token: String,
    other_token: String,
}

/// The setup's server, on a thread and runtime of its own.
///
/// A job's supervisor or recovery process is not a child of the test, and
/// it can still be calling the server when the test returns: a test that
/// waits for the attempt on the server returns before the supervisor reads
/// the upload's response, and a recovery can still be finishing. A server
/// on the test's runtime stops when the test returns, and such a process
/// then retries its calls for `RetryPolicy::SUPERVISOR`'s 15 minutes and is
/// still running at the binary's hygiene check (AB-554). On its own thread
/// the server keeps answering while `Setup`'s `Drop` waits for those
/// processes, which blocks the test's runtime.
struct ServerThread {
    base: String,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ServerThread {
    fn start(app: axum::Router) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                tokio::select! {
                    r = axum::serve(listener, app) => r.unwrap(),
                    _ = stopped => {}
                }
            });
        });
        Self {
            base,
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for ServerThread {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// How long `Setup`'s `Drop` waits for the jobs' supervisors and recovery
/// processes to exit.
const OWNERS_EXIT_WAIT: Duration = Duration::from_secs(30);

impl Drop for Setup {
    /// Wait until no job's `supervisor.lock` is held, that is until every
    /// supervisor and recovery process of the test's jobs has exited, while
    /// the server still answers. A process still running after
    /// [`OWNERS_EXIT_WAIT`] is left to the hygiene check, which reports it.
    /// Skipped when the test failed, so a failure is not delayed.
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        let dir = self.tmp.path().join("state/supervisors");
        let t0 = std::time::Instant::now();
        while t0.elapsed() < OWNERS_EXIT_WAIT {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                return;
            };
            // `try_lock_existing` also returns `Ok(None)` for a missing file.
            let held = rd.flatten().any(|e| {
                let lock = e.path().join("supervisor.lock");
                lock.exists()
                    && matches!(autobahn_client::procs::try_lock_existing(&lock), Ok(None))
            });
            if !held {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

async fn setup() -> Setup {
    setup_with_clock(Clock::System).await
}

async fn setup_with_clock(clock: Clock) -> Setup {
    let tmp = tempfile::tempdir().unwrap();
    // A file database: these tests kill clients mid-request, and a dropped
    // query can close the pool's one in-memory connection, which takes the
    // database with it.
    let db = format!("sqlite://{}", tmp.path().join("db.sqlite").display());
    let svc = Service::open_with_clock(&db, clock).await.unwrap();
    let app = api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec![],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: vec![],
            researcher_url: None,
            researcher_token: None,
            web_auth: None,
        },
    );
    let server = ServerThread::start(app);
    let base = server.base.clone();
    let admin = svc.create_user("root", "Root", true).await.unwrap();
    svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&admin, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    for title in [
        "First", "Second", "Third", "Fourth", "Fifth", "Sixth", "Seventh",
    ] {
        svc.create_task(
            &admin,
            NewTask {
                project: "WEB".into(),
                title: title.into(),
                body: "Do it.".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let (_, token) = svc
        .create_token_with(
            "alice",
            Some("pi-local"),
            "",
            ActorSettings {
                can_accept: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let (_, other_token) = svc.create_token("alice", Some("other"), "").await.unwrap();
    let remote = tmp.path().join("remote.git");
    let repo = tmp.path().join("repo");
    git(
        tmp.path(),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            remote.to_str().unwrap(),
        ],
    );
    git(
        tmp.path(),
        &["init", "-q", "-b", "main", repo.to_str().unwrap()],
    );
    git(&repo, &["config", "user.name", "alice"]);
    git(&repo, &["config", "user.email", "alice@example.com"]);
    std::fs::write(repo.join("README.md"), "web\n").unwrap();
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&repo, &["push", "-q", "-u", "origin", "main"]);
    Setup {
        _server: server,
        svc,
        admin,
        tmp,
        remote,
        repo,
        base,
        token,
        other_token,
    }
}

fn script(s: &Setup, name: &str, body: &str) -> PathBuf {
    let p = s.tmp.path().join(name);
    write_exe::write_exe(&p, &format!("#!/bin/sh\n{body}\n"));
    p
}

fn worker(script: &Path) -> WorkerConfig {
    WorkerConfig {
        agent: "pi".into(),
        model: Some("qwen3-coder".into()),
        billing: Billing::Local,
        subscription: None,
        api_credit: None,
        headless: true,
        command: vec!["sh".into(), script.display().to_string(), "{prompt}".into()],
        token: None,
        token_env: Some("WORKER_TOKEN".into()),
        env: vec![],
        set_env: Default::default(),
        set_env_from_file: Default::default(),
        max_minutes: Some(5),
        idle_timeout_minutes: None,
        result_grace_seconds: None,
        max_jobs: None,
        gateway: false,
        needs_lease: false,
        notes: None,
        trajectory_format: None,
        trajectory_stdout: false,
        attribution: None,
        model_name: None,
        autobahn_mcp_servers: None,
    }
}

/// A process that sleeps 60 s when `AUTOBAHN_TEST_SLEEP` is set: this test
/// binary, running only [`sleeper`]. The tests use it in place of
/// `/bin/sleep` because on macOS the kernel does not return the environment
/// of an Apple platform binary, so a group kill cannot match one by
/// `AUTOBAHN_WORKER` or `AUTOBAHN_SUPERVISOR`. [`sleeper_sh`] sets
/// `HYGIENE_SKIP`, so the copy does not scrub `AUTOBAHN_*` or make a sandbox
/// of its own (test-support/hygiene.rs).
fn sleeper_argv() -> Vec<String> {
    vec![
        std::env::current_exe().unwrap().display().to_string(),
        "--exact".into(),
        "sleeper".into(),
        "--ignored".into(),
        "--quiet".into(),
    ]
}

/// The sleeper as a shell command line.
fn sleeper_sh() -> String {
    let argv: Vec<String> = sleeper_argv().iter().map(|a| format!("'{a}'")).collect();
    format!("AUTOBAHN_TEST_SLEEP=1 HYGIENE_SKIP=1 {}", argv.join(" "))
}

/// [`sleeper_sh`] with `exec`, so the shell becomes the sleeper.
fn sleeper_exec_sh() -> String {
    let argv: Vec<String> = sleeper_argv().iter().map(|a| format!("'{a}'")).collect();
    format!(
        "AUTOBAHN_TEST_SLEEP=1 HYGIENE_SKIP=1 exec {}",
        argv.join(" ")
    )
}

/// The body of [`sleeper_argv`]'s process.
#[test]
#[ignore]
fn sleeper() {
    // A session or a process group of its own (AB-186).
    if std::env::var_os("AUTOBAHN_TEST_SETSID").is_some() {
        // SAFETY: setsid has no memory-safety preconditions.
        assert_ne!(
            unsafe { libc::setsid() },
            -1,
            "setsid: {}",
            std::io::Error::last_os_error()
        );
    }
    // `sh <script>` in place of this process (AB-186).
    if let Some(script) = std::env::var_os("AUTOBAHN_TEST_EXEC_SH") {
        use std::os::unix::process::CommandExt;
        let e = Command::new("sh")
            .arg(script)
            .env_remove("AUTOBAHN_TEST_EXEC_SH")
            .env_remove("AUTOBAHN_TEST_SETSID")
            .env_remove("AUTOBAHN_TEST_SLEEP")
            .exec();
        panic!("exec sh: {e}");
    }
    // On Linux, the parent orphans in its subtree are reparented to
    // (AB-186).
    #[cfg(target_os = "linux")]
    if std::env::var_os("AUTOBAHN_TEST_SUBREAPER").is_some() {
        // SAFETY: `PR_SET_CHILD_SUBREAPER` takes one integer argument.
        unsafe {
            libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1_u64);
        }
    }
    // `/bin/sleep 60` as a child with an empty environment, in a session of
    // its own whose controlling terminal is a new pty, its pid written to
    // the named file (AB-186).
    if let Some(pidfile) = std::env::var_os("AUTOBAHN_TEST_PTY_CHILD") {
        use std::os::unix::process::CommandExt;
        let (mut master, mut slave) = (0, 0);
        // SAFETY: openpty writes the two descriptors; the other arguments
        // may be null.
        let r = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(r, 0, "openpty: {}", std::io::Error::last_os_error());
        let mut c = Command::new("/bin/sleep");
        c.arg("60").env_clear();
        // SAFETY: setsid and ioctl are async-signal-safe.
        unsafe {
            c.pre_exec(move || {
                if libc::setsid() < 0 || libc::ioctl(slave, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = c.spawn().unwrap();
        // SAFETY: closes this process's copy of the slave descriptor so only
        // the pty child holds it.
        unsafe {
            libc::close(slave);
        }
        std::fs::write(pidfile, child.id().to_string()).unwrap();
        // The pty's master stays open while the child runs, so the child
        // gets no hangup.
        std::thread::spawn(move || {
            let _ = child.wait();
            // SAFETY: closes a descriptor this thread owns.
            unsafe {
                libc::close(master);
            }
        });
    }
    // `sh <script>` as a child, then the sleep (AB-186).
    if let Some(script) = std::env::var_os("AUTOBAHN_TEST_CHILD_SH") {
        let mut child = Command::new("sh")
            .arg(script)
            .env_remove("AUTOBAHN_TEST_CHILD_SH")
            .env_remove("AUTOBAHN_TEST_SUBREAPER")
            .env_remove("AUTOBAHN_TEST_SETSID")
            .env_remove("AUTOBAHN_TEST_SLEEP")
            .spawn()
            .unwrap();
        std::thread::spawn(move || child.wait());
    }
    // A server (AB-80): a listening socket whose port is written to the
    // named file. With `AUTOBAHN_TEST_IGNORE_TERM`, SIGTERM does not stop it.
    let _listener = std::env::var_os("AUTOBAHN_TEST_LISTEN").map(|portfile| {
        if std::env::var_os("AUTOBAHN_TEST_IGNORE_TERM").is_some() {
            // SAFETY: setting a signal to be ignored has no preconditions.
            unsafe {
                libc::signal(libc::SIGTERM, libc::SIG_IGN);
            }
        }
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        std::fs::write(portfile, l.local_addr().unwrap().port().to_string()).unwrap();
        l
    });
    // Exit after a delay of a few milliseconds (AB-195): the process ends
    // by itself while a sweep is running, so one exiting between a scan's
    // read and the signal's re-read is common.
    if let Some(ms) = std::env::var_os("AUTOBAHN_TEST_EXIT_AFTER_MS") {
        let ms = ms.to_string_lossy().parse::<u64>().unwrap_or(0);
        std::thread::sleep(Duration::from_millis(ms));
        std::process::exit(0);
    }
    if std::env::var_os("AUTOBAHN_TEST_SLEEP").is_some() {
        // Longer than any test waits, for a helper a test expects something
        // else to end.
        let secs = match std::env::var_os("AUTOBAHN_TEST_LISTEN") {
            Some(_) => 300,
            None => 60,
        };
        std::thread::sleep(Duration::from_secs(secs));
    }
    // Until the path exists, at most 60 s (S3's re-exec'd worker). Not an
    // `AUTOBAHN_*` name: under `env -i` the harness strips those.
    if let Some(p) = std::env::var_os("SLEEPER_WAIT_FOR") {
        let t = std::time::Instant::now();
        while !Path::new(&p).exists() && t.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// The gated worker: `work.txt`, a sleeper child whose pid is in
/// `child.pid`, then `started`, then a wait for `go`, then the handoff.
const GATED: &str = r#"
echo work > work.txt
SLEEPER &
echo $! > "$AUTOBAHN_JOB_DIR/child.pid"
touch "$AUTOBAHN_JOB_DIR/started"
while [ ! -f "$AUTOBAHN_JOB_DIR/go" ]; do sleep 0.1; done
printf '## Goal\nx\n## Done\nwork\nUNPRINTED-LINE\n' > "$AUTOBAHN_HANDOFF_PATH"
echo gated worker done
"#;

/// A worker that writes its handoff and exits 0.
const QUICK: &str = r#"
echo quick > quick.txt
printf '## Goal\nq\n## Done\nquick\nUNPRINTED-LINE\n' > "$AUTOBAHN_HANDOFF_PATH"
echo quick worker done
"#;

struct D {
    hooks: Hooks,
    dhooks: DispatchHooks,
    workers: Vec<(String, WorkerConfig)>,
    state: Option<PathBuf>,
    /// Added to the parent environment the dispatcher is built with.
    extra_env: Vec<(String, String)>,
    profile: Option<String>,
    sweep: SweepConfig,
    roles: BTreeMap<String, RoleConfig>,
    own_token: Option<String>,
    gateway: GatewayConfig,
    host: HostConfig,
    leads: LeadsConfig,
}

impl D {
    fn new(w: WorkerConfig) -> Self {
        Self {
            // Supervisors die with this binary, even when a signal ends it.
            hooks: Hooks {
                owner_pid: Some(std::process::id() as i32),
                ..Hooks::default()
            },
            dhooks: DispatchHooks::default(),
            workers: vec![("pi-local".into(), w)],
            state: None,
            extra_env: Vec::new(),
            profile: None,
            sweep: SweepConfig::default(),
            roles: BTreeMap::new(),
            own_token: None,
            gateway: GatewayConfig::default(),
            host: HostConfig::default(),
            leads: LeadsConfig::default(),
        }
    }

    fn build(self, s: &Setup) -> Arc<Dispatcher> {
        let mut cfg = Config {
            sweep: self.sweep,
            roles: self.roles,
            gateway: self.gateway,
            host: self.host,
            leads: self.leads,
            ..Config::default()
        };
        for (n, w) in self.workers {
            cfg.workers.insert(n, w);
        }
        let mut env: Vec<(String, String)> = std::env::vars()
            .filter(|(k, _)| {
                // The session id of whoever runs the tests would become the
                // jobs' dispatching session, which `notices` tells first.
                // An unattended lead's own variables (AB-3126) would put
                // the tests' dispatchers under its scope.
                k != "AUTOBAHN_WORKER"
                    && k != "CLAUDE_CONFIG_DIR"
                    && k != "CLAUDE_CODE_SESSION_ID"
                    && !k.starts_with("AUTOBAHN_LEAD_")
            })
            .collect();
        env.push(("WORKER_TOKEN".into(), s.token.clone()));
        for (k, v) in self.extra_env {
            env.retain(|(e, _)| *e != k);
            env.push((k, v));
        }
        env.push((
            "CLAUDE_CONFIG_DIR".into(),
            self.profile.unwrap_or_else(|| profile_a(s)),
        ));
        Dispatcher::with_options(
            cfg,
            s.base.clone(),
            self.state.unwrap_or_else(|| s.tmp.path().join("state")),
            env,
            Some("box".into()),
            Options {
                retry_delays: Some(vec![Duration::from_millis(10); 2]),
                supervisor_program: Some(PathBuf::from(env!("CARGO_BIN_EXE_autobahn-client"))),
                hooks: self.hooks,
                dispatch_hooks: self.dhooks,
                config_path: None,
                server_pinned: false,
                own_token: self.own_token,
            },
        )
    }
}

/// The Claude Code profile the test dispatchers run in (AB-123).
fn profile_a(s: &Setup) -> String {
    s.tmp.path().join("profile-a").display().to_string()
}

fn gated_script() -> String {
    GATED.replace("SLEEPER", &sleeper_sh())
}

fn gated(s: &Setup) -> WorkerConfig {
    worker(&script(s, "gated.sh", &gated_script()))
}

fn quick(s: &Setup) -> WorkerConfig {
    worker(&script(s, "quick.sh", QUICK))
}

fn job_dir(s: &Setup, id: &str) -> PathBuf {
    s.tmp.path().join("state/jobs").join(id)
}

fn ctl(s: &Setup, id: &str) -> PathBuf {
    s.tmp.path().join("state/supervisors").join(id)
}

fn state(s: &Setup, id: &str) -> Value {
    serde_json::from_slice(&std::fs::read(ctl(s, id).join("state.json")).unwrap()).unwrap()
}

async fn wait_file(p: &Path, secs: u64) {
    let t = std::time::Instant::now();
    while !p.exists() {
        if t.elapsed() >= Duration::from_secs(secs) {
            // A job file, <state>/jobs/<id>/<name>: say where the job is.
            let report = match (p.parent(), p.ancestors().nth(3)) {
                (Some(dir), Some(state))
                    if p.ancestors().nth(2).is_some_and(|j| j.ends_with("jobs")) =>
                {
                    job_report(state, &dir.file_name().unwrap().to_string_lossy())
                }
                _ => String::new(),
            };
            panic!("{} did not appear in {secs} s{report}", p.display());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Call `d`'s finder for job `id` until the recovery it starts reaches a
/// pause point (`<tmp>/pause.paused`). One call is not enough: the finder
/// takes `supervisor.lock` with a non-blocking `flock` and starts nothing if
/// the lock is held at that instant, for example by a supervisor that a
/// test hook has not finished killing yet. A client's next `job_status` or
/// `wait` would find the job again; a test that waits for the pause must
/// do the same.
async fn find_until_paused(d: &Dispatcher, s: &Setup, id: &str, secs: u64) {
    let paused = s.tmp.path().join("pause.paused");
    let t = std::time::Instant::now();
    while !paused.exists() {
        if t.elapsed() >= Duration::from_secs(secs) {
            let report = job_report(&s.tmp.path().join("state"), id);
            panic!("{} did not appear in {secs} s{report}", paused.display());
        }
        let _ = d.job(id).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A job's phase and the end of its supervisor log, for a failure message.
fn job_report(state: &Path, id: &str) -> String {
    let ctl = state.join("supervisors").join(id);
    let st = std::fs::read(ctl.join("state.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let phase = st
        .as_ref()
        .map(|v| v["phase"].to_string())
        .unwrap_or_else(|| "unreadable".into());
    // A job that ended before its worker started says why here.
    let error = st
        .as_ref()
        .map(|v| v["job"]["error"].to_string())
        .unwrap_or_default();
    let log = std::fs::read_to_string(ctl.join("supervisor.log")).unwrap_or_default();
    let tail: String = log
        .chars()
        .skip(log.chars().count().saturating_sub(2000))
        .collect();
    let more = st
        .as_ref()
        .map(|v| {
            format!(
                "owner {}, recovering_from {}, warnings {}",
                v["owner"], v["recovering_from"], v["job"]["warnings"]
            )
        })
        .unwrap_or_default();
    format!("\njob {id}: phase {phase}, error {error}, {more}; supervisor.log ends:\n{tail}")
}

/// Whether `pid` is a running process. A zombie counts as gone: on Linux the
/// test binary is a child subreaper (test-support/hygiene.rs), so a killed
/// grandchild becomes this process's child and stays unreaped, and `kill -0`
/// still succeeds on it.
fn alive(pid: i32) -> bool {
    // SAFETY: kill with signal 0 only checks.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    let out = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let st = String::from_utf8_lossy(&out.stdout);
    !st.trim().is_empty() && !st.trim().starts_with('Z')
}

/// Whether `pid` is gone or a zombie.
fn gone(pid: i32) -> bool {
    !alive(pid)
}

async fn wait_gone(pid: i32, secs: u64) -> bool {
    let t = std::time::Instant::now();
    while t.elapsed() < Duration::from_secs(secs) {
        if gone(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// The pid in `p`, waiting up to 10 s for it. A writer creates the file
/// before it writes the pid (`std::fs::write`, the shell's `echo $! >`), so a
/// reader can find it empty.
fn read_pid(p: &Path) -> i32 {
    let t = std::time::Instant::now();
    loop {
        if let Ok(pid) = std::fs::read_to_string(p)
            .unwrap_or_default()
            .trim()
            .parse()
        {
            return pid;
        }
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "no pid in {}",
            p.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn kill(pid: i32, sig: i32) {
    // SAFETY: kill has no memory-safety preconditions.
    unsafe {
        libc::kill(pid, sig);
    }
}

fn owner_pid(s: &Setup, id: &str) -> i32 {
    state(s, id)["owner"]["pid"].as_i64().unwrap() as i32
}

/// SIGKILL a job's supervisor once its gated worker has started.
async fn kill_supervisor(s: &Setup, id: &str) -> i32 {
    wait_file(&job_dir(s, id).join("started"), 30).await;
    let pid = owner_pid(s, id);
    kill(pid, libc::SIGKILL);
    assert!(wait_gone(pid, 5).await, "supervisor {pid} survived SIGKILL");
    pid
}

/// SIGKILL a job's supervisor, then let its gated worker finish and wait
/// for it to exit, so the recovery that follows finds it already exited.
async fn kill_supervisor_and_finish(s: &Setup, id: &str) -> i32 {
    let pid = kill_supervisor(s, id).await;
    let wp = worker_pid(s, id);
    std::fs::write(job_dir(s, id).join("go"), "").unwrap();
    assert!(wait_gone(wp, 10).await, "the worker did not exit");
    pid
}

/// SIGKILL a job's supervisor and its worker's process group, so the
/// recovery that follows finds a worker that exited with no handoff file.
async fn kill_supervisor_and_worker(s: &Setup, id: &str) -> i32 {
    let pid = kill_supervisor(s, id).await;
    let wp = worker_pid(s, id);
    // SAFETY: killpg has no memory-safety preconditions.
    unsafe {
        libc::killpg(wp, libc::SIGKILL);
    }
    assert!(wait_gone(wp, 10).await, "the worker survived SIGKILL");
    pid
}

/// Wait until a job's phase is done. The supervisor writes `done` before
/// it exits, so its lock can still be held.
async fn wait_done(d: &Dispatcher, id: &str, secs: u64) -> autobahn_client::dispatch::Job {
    let j = d.wait(id, Duration::from_secs(secs)).await.unwrap();
    if j.phase.as_deref() != Some("done") {
        // `log` is <state>/jobs/<id>/worker.log.
        let state = j.log.ancestors().nth(3).unwrap();
        let log =
            std::fs::read_to_string(state.join("supervisors").join(id).join("supervisor.log"))
                .unwrap_or_default();
        let tail: String = log
            .chars()
            .skip(log.chars().count().saturating_sub(3000))
            .collect();
        eprintln!("supervisor.log ends:\n{tail}");
    }
    assert_eq!(j.phase.as_deref(), Some("done"), "{j:?}");
    j
}

/// Wait until a job's record reads `phase: done`, watching the record file
/// itself rather than delivering the done state through a `Dispatcher`.
/// AB-99: a dispatcher that returns a done failure to its caller records that
/// its profile received it, and `notices` then leaves it out for that
/// profile. A test that checks what `notices` reports must watch the record
/// without delivering the failure first.
async fn wait_done_record(s: &Setup, id: &str, secs: u64) -> Value {
    let t = std::time::Instant::now();
    loop {
        let st = state(s, id);
        if st["phase"] == json!("done") {
            return st;
        }
        assert!(
            t.elapsed() < Duration::from_secs(secs),
            "job {id} never reached done: {st}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn task(s: &Setup, t: &str) -> Value {
    let d = s.svc.get_task(&s.admin, t).await.unwrap();
    serde_json::to_value(d).unwrap()
}

/// Events after the job's claim (by `session_id`).
fn after_claim(task: &Value, id: &str) -> Vec<Value> {
    let h = task["history"].as_array().unwrap();
    let i = h
        .iter()
        .position(|e| e["kind"] == "task_claimed" && e["data"]["agent"]["session_id"] == id)
        .expect("the job's claim");
    h[i + 1..].to_vec()
}

fn worker_tracker(s: &Setup) -> Tracker {
    Tracker::new(&s.base, &s.token)
}

fn other_tracker(s: &Setup) -> Tracker {
    Tracker::new(&s.base, &s.other_token)
}

async fn expire_leases(s: &Setup) {
    sqlx_exec(
        s,
        "UPDATE tasks SET lease_expires_at = 1 WHERE lease_expires_at IS NOT NULL",
    )
    .await;
}

/// Make the live leases ones taken before the server recorded a lease's
/// session (its migration 0027). A dispatched job's lease refuses a claim or
/// release by the same actor that does not name the job; these do not, and
/// the client still has to handle what happens to them.
async fn leases_without_session(s: &Setup) {
    sqlx_exec(s, "UPDATE tasks SET lease_session_id = NULL").await;
}

async fn sqlx_exec(s: &Setup, q: &'static str) {
    use sqlx::Executor;
    s.svc.pool().execute(q).await.unwrap();
}

async fn attempts(s: &Setup, t: &str) -> Vec<autobahn_server::model::Attempt> {
    s.svc.list_attempts(&s.admin, t).await.unwrap()
}

fn remote_tip(s: &Setup, branch: &str) -> String {
    git(&s.remote, &["rev-parse", &format!("refs/heads/{branch}")])
}

// ---------------------------------------------------------------------------
// An MCP client process over stdio, for rows 1 and 2.

struct McpProc {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    next: u64,
}

impl McpProc {
    async fn start(s: &Setup, config: &Path) -> Self {
        Self::start_env(s, config, None).await
    }

    async fn start_env(s: &Setup, config: &Path, worker_job: Option<&str>) -> Self {
        let job: Vec<(&str, &str)> = worker_job
            .map(|j| ("AUTOBAHN_WORKER", j))
            .into_iter()
            .collect();
        Self::start_env_vars(s, config, &job).await
    }

    async fn start_env_vars(s: &Setup, config: &Path, vars: &[(&str, &str)]) -> Self {
        use tokio::io::AsyncBufReadExt;
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_autobahn-client"));
        cmd.args(["--agent", "test", "--token", &s.token])
            .args(["--server", &s.base])
            .arg("--config")
            .arg(config)
            .arg("--state-dir")
            .arg(s.tmp.path().join("state"))
            .arg("--repo")
            .arg(&s.repo)
            .env_remove("AUTOBAHN_WORKER")
            .env("WORKER_TOKEN", &s.token)
            .envs(vars.iter().copied())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .process_group(0);
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take();
        let stdout = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
        let mut p = Self {
            child,
            stdin,
            stdout,
            next: 1,
        };
        p.send(
            json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
            "protocolVersion":"2025-03-26","capabilities":{},
            "clientInfo":{"name":"test","version":"0"}}}),
        )
        .await;
        p.recv(0).await;
        p.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await;
        p
    }

    async fn send(&mut self, v: Value) {
        use tokio::io::AsyncWriteExt;
        let si = self.stdin.as_mut().unwrap();
        si.write_all(format!("{v}\n").as_bytes()).await.unwrap();
        si.flush().await.unwrap();
    }

    async fn recv(&mut self, id: u64) -> Value {
        loop {
            let line = self
                .stdout
                .next_line()
                .await
                .unwrap()
                .expect("client exited");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["id"] == id {
                return v["result"].clone();
            }
        }
    }

    /// Call a tool and return its raw result.
    async fn call_raw(&mut self, tool: &str, args: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":tool,"arguments":args}}))
            .await;
        self.recv(id).await
    }

    /// Call a tool and return its structured result.
    async fn call(&mut self, tool: &str, args: Value) -> Value {
        let r = self.call_raw(tool, args).await;
        assert_ne!(r["isError"], true, "{tool}: {r}");
        r["structuredContent"].clone()
    }
}

fn client_toml(s: &Setup) -> PathBuf {
    let p = s.tmp.path().join("client.toml");
    std::fs::write(
        &p,
        format!(
            "[workers.pi-local]\nagent = \"pi\"\nmodel = \"qwen3-coder\"\nbilling = \"local\"\n\
             headless = true\ncommand = [\"sh\", {:?}, \"{{prompt}}\"]\ntoken_env = \"WORKER_TOKEN\"\n",
            script(s, "gated.sh", &gated_script()).display().to_string()
        ),
    )
    .unwrap();
    p
}

/// Rows 1 and 2: the dispatching client ends; the job completes and a
/// second client process reports it.
async fn job_outlives_client(kill_group: bool) {
    let s = setup().await;
    let cfg = client_toml(&s);
    let mut first = McpProc::start(&s, &cfg).await;
    let job = first
        .call(
            "dispatch",
            json!({ "task": "WEB-1", "worker": "pi-local", "repo_path": s.repo }),
        )
        .await;
    let id = job["id"].as_str().unwrap().to_string();
    wait_file(&job_dir(&s, &id).join("started"), 30).await;
    if kill_group {
        let pg = first.child.id().unwrap() as i32;
        // SAFETY: killpg has no memory-safety preconditions.
        unsafe {
            libc::killpg(pg, libc::SIGKILL);
        }
    } else {
        first.stdin = None;
    }
    let _ = first.child.wait().await;
    std::fs::write(job_dir(&s, &id).join("go"), "").unwrap();
    let mut second = McpProc::start(&s, &cfg).await;
    let done = second
        .call("wait_job", json!({ "job": id, "timeout_seconds": 60 }))
        .await;
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(done["end"], "succeeded", "{done}");
    assert!(done["attempt"].is_string(), "{done}");
    let listed = second.call("job_status", json!({ "job": id })).await;
    assert_eq!(listed["items"][0]["end"], "succeeded");
    let commit = done["code"]["commit"].as_str().unwrap();
    assert_eq!(remote_tip(&s, "task/web-1"), commit);
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    assert!(
        t["latest_handoff"]["body"]
            .as_str()
            .unwrap()
            .contains("UNPRINTED-LINE")
    );
    assert_eq!(attempts(&s, "WEB-1").await.len(), 1);
    second.stdin = None;
    let _ = second.child.wait().await;
}

/// Row 1.
#[tokio::test]
async fn a_job_survives_its_client_being_killed() {
    job_outlives_client(true).await;
}

/// Row 2.
#[tokio::test]
async fn a_job_survives_its_client_exiting() {
    job_outlives_client(false).await;
}

/// Row 41: the supervisor is not a descendant of the dispatching process.
#[tokio::test]
async fn the_supervisor_is_not_a_child_of_the_dispatcher() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let pid = owner_pid(&s, &job.id);
    assert!(alive(pid));
    let out = Command::new("ps")
        .args(["-o", "ppid=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let ppid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(!ppid.is_empty());
    // On Linux the test binary is a child subreaper (test-support/hygiene.rs),
    // so the orphaned supervisor is re-parented to it; row 2 catches the
    // mutation there.
    #[cfg(not(target_os = "linux"))]
    assert_ne!(ppid, std::process::id().to_string());
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    wait_done(&d, &job.id, 60).await;
}

/// Row 7: cancel from another client.
#[tokio::test]
async fn cancel_from_another_client_stops_the_worker_group() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let d2 = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    let child = read_pid(&job_dir(&s, &job.id).join("child.pid"));
    let j = d2.cancel(&job.id).await.unwrap();
    assert_eq!(j.end.as_deref(), Some("canceled"), "{j:?}");
    assert!(wait_gone(child, 5).await, "the worker's child survived");
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "ready");
    assert!(t["latest_handoff"].is_object());
}

/// Row 7 across processes (the task's acceptance criteria): `cancel_job`
/// from a client process other than the one that dispatched stops the
/// worker and its process group.
#[tokio::test]
async fn cancel_from_another_client_process_stops_the_worker_group() {
    let s = setup().await;
    let cfg = client_toml(&s);
    let mut first = McpProc::start(&s, &cfg).await;
    let job = first
        .call(
            "dispatch",
            json!({ "task": "WEB-1", "worker": "pi-local", "repo_path": s.repo }),
        )
        .await;
    let id = job["id"].as_str().unwrap().to_string();
    wait_file(&job_dir(&s, &id).join("started"), 30).await;
    let worker = worker_pid(&s, &id);
    let child = read_pid(&job_dir(&s, &id).join("child.pid"));
    let mut second = McpProc::start(&s, &cfg).await;
    let done = second.call("cancel_job", json!({ "job": id })).await;
    assert_eq!(done["end"], "canceled", "{done}");
    assert!(wait_gone(worker, 5).await, "the worker survived");
    assert!(wait_gone(child, 5).await, "the worker's child survived");
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "ready");
    for mut p in [first, second] {
        p.stdin = None;
        let _ = p.child.wait().await;
    }
}

/// A dispatcher whose start-up config holds a token the server rejects and
/// whose client.toml, rewritten after the dispatcher was built, names the
/// valid one. Nothing refreshes it between the rewrite and the caller's
/// first call, as at client start and in `job_status`.
fn rotated_after_start(s: &Setup) -> Arc<Dispatcher> {
    let mut stale = gated(s);
    stale.token = Some("not-a-token".into());
    stale.token_env = None;
    let mut cfg = Config::default();
    cfg.workers.insert("pi-local".into(), stale);
    let path = s.tmp.path().join("client.toml");
    std::fs::write(&path, toml::to_string(&Config::default()).unwrap()).unwrap();
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| k != "AUTOBAHN_WORKER")
        .collect();
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    let d = Dispatcher::with_options(
        cfg,
        s.base.clone(),
        s.tmp.path().join("state"),
        env,
        Some("box".into()),
        Options {
            retry_delays: Some(vec![Duration::from_millis(10); 2]),
            supervisor_program: Some(PathBuf::from(env!("CARGO_BIN_EXE_autobahn-client"))),
            hooks: Hooks {
                owner_pid: Some(std::process::id() as i32),
                ..Hooks::default()
            },
            dispatch_hooks: DispatchHooks::default(),
            config_path: Some(path.clone()),
            server_pinned: false,
            own_token: None,
        },
    );
    let mut rotated = Config::default();
    rotated.workers.insert("pi-local".into(), gated(s));
    std::fs::write(&path, toml::to_string(&rotated).unwrap()).unwrap();
    d
}

/// Recovery (reached through `job_status`/`wait_job`'s `find`) takes the
/// worker's token from client.toml as it is now. The start-up config holds a
/// token the server rejects; the file has been rewritten to use the valid
/// one. With the start-up token, the release would fail and the task would
/// stay `in_progress`. The worker finished, so the task goes to `review`.
#[tokio::test]
async fn recovery_uses_a_token_rotated_after_start() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor_and_finish(&s, &job.id).await;

    let d2 = rotated_after_start(&s);

    d2.job(&job.id).await.unwrap();
    wait_done(&d2, &job.id, 60).await;
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
}

/// AB-122: recovery (`find`, reached through `job_status`) sends the
/// recovery supervisor to the `server` in client.toml as it is now, not the
/// one at client start. The second dispatcher started with a URL nothing
/// listens on; the file names the live server. With the start-up URL the
/// release would fail and the task would stay `in_progress`.
#[tokio::test]
async fn recovery_uses_a_server_changed_after_start() {
    let s = setup().await;
    // A dispatch that stops after its claim leaves a job in `dispatching`
    // with no spec.json, so recovery takes the URL from the finder.
    let mut first = D::new(gated(&s));
    first.dhooks.stop_after_claim = true;
    let d = first.build(&s);
    d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let ids: Vec<String> = std::fs::read_dir(s.tmp.path().join("state/supervisors"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(ids.len(), 1, "{ids:?}");
    let job_id = ids[0].clone();
    assert_eq!(state(&s, &job_id)["phase"], "dispatching");

    let path = s.tmp.path().join("client.toml");
    let mut cfg = Config::default();
    cfg.workers.insert("pi-local".into(), gated(&s));
    cfg.server = Some(s.base.clone());
    std::fs::write(&path, toml::to_string(&cfg).unwrap()).unwrap();
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| k != "AUTOBAHN_WORKER")
        .collect();
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    let d2 = Dispatcher::with_options(
        cfg,
        "http://127.0.0.1:1".into(),
        s.tmp.path().join("state"),
        env,
        Some("box".into()),
        Options {
            retry_delays: Some(vec![Duration::from_millis(10); 2]),
            supervisor_program: Some(PathBuf::from(env!("CARGO_BIN_EXE_autobahn-client"))),
            hooks: Hooks::default(),
            dispatch_hooks: DispatchHooks::default(),
            config_path: Some(path),
            server_pinned: false,
            own_token: None,
        },
    );
    d2.job(&job_id).await.unwrap();
    wait_done(&d2, &job_id, 60).await;
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "ready");
}

/// S1 (acceptance; stage-1 row 9): recovery lets a live worker finish. The
/// supervisor is SIGKILLed while the gated worker waits; recovery watches
/// the worker, and once it exits pushes its work, releases the task to
/// review with the worker's text and uploads one failed attempt.
#[tokio::test]
async fn recovery_lets_a_live_worker_finish() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let d2 = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(&s, &job.id).await;
    let worker_pid = worker_pid(&s, &job.id);
    let child = read_pid(&job_dir(&s, &job.id).join("child.pid"));
    d2.job(&job.id).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(alive(worker_pid), "recovery killed the worker");
    assert!(alive(child), "recovery killed the worker's child");
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    let j = wait_done(&d2, &job.id, 60).await;
    assert_eq!(j.state, JobState::Failed);
    assert_eq!(j.end.as_deref(), Some("supervisor_lost"), "{j:?}");
    let err = j.error.clone().unwrap_or_default();
    assert!(err.contains("phase running"), "{err}");
    let tip = remote_tip(&s, "task/web-1");
    assert_eq!(
        git(&s.remote, &["show", &format!("{tip}:work.txt")]),
        "work"
    );
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    let h = &t["latest_handoff"];
    assert_eq!(h["author"], "alice/pi-local");
    let body = h["body"].as_str().unwrap();
    assert!(
        body.starts_with(&format!(
            "The supervisor of job {} died in phase running",
            job.id
        )),
        "{body}"
    );
    assert!(body.contains("UNPRINTED-LINE"), "{body}");
    let a = attempts(&s, "WEB-1").await;
    assert_eq!(a.len(), 1, "{a:?}");
    let a = serde_json::to_value(&a[0]).unwrap();
    assert_eq!(a["outcome"], "failed", "{a}");
    assert!(a["exit_code"].is_null(), "{a}");
}

/// AB-123: the dispatcher's profile is written at dispatch and a recovery
/// of the job keeps it.
#[tokio::test]
async fn a_recovered_job_keeps_its_dispatchers_profile() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let d2 = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let want = profile_a(&s);
    assert_eq!(state(&s, &job.id)["dispatcher"]["profile"], want.as_str());
    kill_supervisor_and_finish(&s, &job.id).await;
    d2.job(&job.id).await.unwrap();
    // AB-99: waiting through a dispatcher delivers the failure to its caller
    // and records that this profile received it, so `notices` leaves it out.
    // Watch the record itself so the notice assertions below still see it.
    let rec = wait_done_record(&s, &job.id, 60).await;
    assert_eq!(rec["end"], json!("supervisor_lost"), "{rec}");
    assert_eq!(state(&s, &job.id)["dispatcher"]["profile"], want.as_str());
    // The recovered job is reported to its profile and to no other.
    let layout = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state"));
    let now = autobahn_client::jobfiles::now_ms();
    let scope = |p: &str| autobahn_client::notices::Scope::Profile(p.into());
    let a = autobahn_client::notices::collect(&layout, &scope(&want), now);
    assert_eq!(a.len(), 1, "{a:?}");
    let b = autobahn_client::notices::collect(&layout, &scope("/some/other/profile"), now);
    assert!(b.is_empty(), "{b:?}");
}

/// AB-99: a failure returned through `wait_job` or `job_status` is left out
/// of the reading profile's notices only. A read by another profile leaves the
/// dispatcher's notice in place.
#[tokio::test]
async fn a_failure_read_by_another_profile_is_still_reported_to_its_dispatcher() {
    let s = setup().await;
    let fail = || worker(&script(&s, "fail.sh", "exit 1"));
    let a = D::new(fail()).build(&s);
    let mut b = D::new(fail());
    let profile_b = s.tmp.path().join("profile-b").display().to_string();
    b.profile = Some(profile_b.clone());
    let b = b.build(&s);
    let layout = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state"));
    let told = |p: &str| -> Vec<String> {
        let scope = autobahn_client::notices::Scope::Profile(p.into());
        let now = autobahn_client::jobfiles::now_ms();
        autobahn_client::notices::collect(&layout, &scope, now)
            .into_iter()
            .map(|n| n.job)
            .collect()
    };

    for (task, path) in [("WEB-1", "wait"), ("WEB-2", "job"), ("WEB-3", "jobs")] {
        let id = a.dispatch(task, "pi-local", &s.repo).await.unwrap().id;
        let ended = wait_done_record(&s, &id, 60).await["ended_at_ms"].clone();
        for (d, reader, still_told) in [(&b, &profile_b, true), (&a, &profile_a(&s), false)] {
            let end = match path {
                "wait" => d.wait(&id, Duration::from_secs(5)).await.unwrap().end,
                "job" => d.job(&id).await.unwrap().end,
                _ => {
                    let jobs = d.jobs().await;
                    jobs.into_iter().find(|j| j.id == id).unwrap().end
                }
            };
            assert_eq!(end.as_deref(), Some("failed"), "{path}");
            let st = state(&s, &id);
            assert!(
                st["reported_profiles"]
                    .as_array()
                    .is_some_and(|p| p.contains(&json!(reader))),
                "{path}: {st}"
            );
            assert_eq!(st["ended_at_ms"], ended, "{path}: the mark moved the end");
            assert_eq!(
                told(&profile_a(&s)).contains(&id),
                still_told,
                "{path}: read by {reader}"
            );
        }
    }
}

/// Run `notices --hook claude` with a `Stop` input in the profile `profile`,
/// over the test's state directory, and return what it printed.
fn stop_hook(s: &Setup, profile: &str, session: &str) -> String {
    use std::io::Write;
    let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_autobahn-client"))
        .args(["notices", "--hook", "claude", "--state-dir"])
        .arg(s.tmp.path().join("state"))
        .env_remove("AUTOBAHN_WORKER")
        .env_remove("AUTOBAHN_SESSION")
        .env("CLAUDE_CONFIG_DIR", profile)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let input = format!(
        r#"{{"session_id":"{session}","hook_event_name":"Stop","stop_hook_active":false}}"#
    );
    c.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = c.wait_with_output().unwrap();
    assert!(out.status.success(), "{:?}", out.status);
    String::from_utf8(out.stdout).unwrap()
}

/// AB-99: the `Stop` hook does not block for a failure `wait_job` returned,
/// and still blocks once for a job nobody waited on.
#[tokio::test]
async fn a_failure_returned_by_wait_does_not_block_stop() {
    let s = setup().await;
    let d = D::new(worker(&script(&s, "fail.sh", "exit 1"))).build(&s);
    let waited = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap().id;
    let j = wait_done(&d, &waited, 60).await;
    assert_eq!(j.end.as_deref(), Some("failed"), "{j:?}");
    assert_eq!(stop_hook(&s, &profile_a(&s), "s1"), "");

    let unread = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap().id;
    wait_done_record(&s, &unread, 60).await;
    let out = stop_hook(&s, &profile_a(&s), "s1");
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["decision"], "block", "{out}");
    let reason = v["reason"].as_str().unwrap();
    assert!(reason.contains(&unread), "{reason}");
    assert!(!reason.contains(&waited), "{reason}");
    assert_eq!(stop_hook(&s, &profile_a(&s), "s1"), "", "blocked twice");
}

/// AB-99: a dispatched worker's own client marks nothing, so what it reads is
/// still reported to the lead of the same profile.
#[tokio::test]
async fn a_read_by_a_workers_own_client_does_not_mark_the_failure() {
    let s = setup().await;
    let fail = || worker(&script(&s, "fail.sh", "exit 1"));
    let lead = D::new(fail()).build(&s);
    let mut w = D::new(fail());
    w.extra_env = vec![("AUTOBAHN_WORKER".into(), "x".into())];
    let w = w.build(&s);
    let id = lead
        .dispatch("WEB-1", "pi-local", &s.repo)
        .await
        .unwrap()
        .id;
    wait_done_record(&s, &id, 60).await;

    let j = w.wait(&id, Duration::from_secs(5)).await.unwrap();
    assert_eq!(j.end.as_deref(), Some("failed"), "{j:?}");
    assert_eq!(w.job(&id).await.unwrap().end.as_deref(), Some("failed"));
    assert!(w.jobs().await.iter().any(|j| j.id == id));

    let st = state(&s, &id);
    assert!(st.get("reported_profiles").is_none(), "{st}");
    let layout = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state"));
    let scope = autobahn_client::notices::Scope::Profile(profile_a(&s));
    let now = autobahn_client::jobfiles::now_ms();
    let told = autobahn_client::notices::collect(&layout, &scope, now);
    assert!(told.iter().any(|n| n.job == id), "{told:?}");
}

/// AB-99: the 24-hour window of `notices` and of the job listing runs from
/// the job's end, so marking an old failure as delivered does not renew it.
#[tokio::test]
async fn marking_an_old_failure_does_not_renew_its_window() {
    let s = setup().await;
    let fail = || worker(&script(&s, "fail.sh", "exit 1"));
    let a = D::new(fail()).build(&s);
    let mut b = D::new(fail());
    b.profile = Some(s.tmp.path().join("profile-b").display().to_string());
    let b = b.build(&s);
    let id = a.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap().id;
    wait_done_record(&s, &id, 60).await;
    // Move the end 25 hours back. The supervisor has written `done` and
    // makes no later write that sets this field.
    let ctl = ctl(&s, &id);
    let lock = loop {
        if let Some(l) =
            autobahn_client::procs::try_lock_existing(&ctl.join("supervisor.lock")).unwrap()
        {
            break l;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let mut st = autobahn_client::jobfiles::read_state(&ctl).unwrap();
    st.ended_at_ms = Some(autobahn_client::jobfiles::now_ms() - 25 * 3600 * 1000);
    autobahn_client::jobfiles::write_state(&ctl, &mut st, false).unwrap();
    drop(lock);

    // A read by another profile writes the mark, which moves `updated_at_ms`.
    b.job(&id).await.unwrap();
    assert!(state(&s, &id)["reported_profiles"].is_array());

    assert_eq!(stop_hook(&s, &profile_a(&s), "s1"), "");
    assert!(!a.jobs().await.iter().any(|j| j.id == id), "still listed");
}

/// AB-178: a dispatch writes the dispatching Claude Code session and its
/// messaging socket into the job's dispatcher record (`DispatcherId`), where
/// `notices` uses them to tell the dispatching session first. An empty value is
/// dropped, as an unset one is.
#[tokio::test]
async fn a_dispatch_records_the_dispatchers_session_and_socket() {
    let s = setup().await;
    let mut b = D::new(quick(&s));
    b.extra_env = vec![
        ("CLAUDE_CODE_SESSION_ID".into(), "sess-test".into()),
        (
            "CLAUDE_CODE_MESSAGING_SOCKET".into(),
            "/tmp/sock-test".into(),
        ),
    ];
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let st = state(&s, &job.id);
    assert_eq!(st["dispatcher"]["session"], json!("sess-test"), "{st}");
    assert_eq!(st["dispatcher"]["socket"], json!("/tmp/sock-test"), "{st}");
    wait_done(&d, &job.id, 60).await;

    // AB-183: with `no_session` (a resumed experiment task) the same client
    // records its profile only, so every session of the profile hears at once.
    let job3 = d
        .dispatch_opts(
            "WEB-3",
            "pi-local",
            &s.repo,
            autobahn_client::dispatch::JobOptions {
                no_session: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let st3 = state(&s, &job3.id);
    assert_eq!(st3["dispatcher"]["session"], Value::Null, "{st3}");
    assert_eq!(st3["dispatcher"]["socket"], Value::Null, "{st3}");
    assert_eq!(st3["dispatcher"]["profile"], st["dispatcher"]["profile"]);
    wait_done(&d, &job3.id, 60).await;

    // The same two variables set to empty: nothing is recorded.
    let empty = s.tmp.path().join("state-empty");
    let mut b2 = D::new(quick(&s));
    b2.extra_env = vec![
        ("CLAUDE_CODE_SESSION_ID".into(), String::new()),
        ("CLAUDE_CODE_MESSAGING_SOCKET".into(), String::new()),
    ];
    b2.state = Some(empty.clone());
    let d2 = b2.build(&s);
    let job2 = d2.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    let p = empty.join("supervisors").join(&job2.id).join("state.json");
    let st2: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    assert_eq!(st2["dispatcher"]["session"], Value::Null, "{st2}");
    assert_eq!(st2["dispatcher"]["socket"], Value::Null, "{st2}");
    // The profile, which is not optional, is still there.
    assert_eq!(
        st2["dispatcher"]["profile"],
        profile_a(&s).as_str(),
        "{st2}"
    );
    wait_done(&d2, &job2.id, 60).await;
}

/// AB-123: a dispatcher whose `CLAUDE_CONFIG_DIR` is a symlink to an existing
/// profile directory records the target, and `notices --hook claude` run in
/// the target's profile reports the job, one run through the link does too,
/// and another profile does not hear of it.
#[tokio::test]
async fn a_job_dispatched_through_a_symlinked_profile_is_reported_to_that_profile() {
    let s = setup().await;
    let real = s.tmp.path().join("real-profile");
    std::fs::create_dir(&real).unwrap();
    let real = std::fs::canonicalize(&real).unwrap();
    let link = s.tmp.path().join("link-profile");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let mut b = D::new(gated(&s));
    b.profile = Some(link.display().to_string());
    let d = b.build(&s);
    let mut b2 = D::new(gated(&s));
    b2.profile = Some(link.display().to_string());
    let d2 = b2.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    assert_eq!(
        state(&s, &job.id)["dispatcher"]["profile"],
        real.display().to_string().as_str()
    );
    kill_supervisor_and_finish(&s, &job.id).await;
    // AB-99: as in `a_recovered_job_keeps_its_dispatchers_profile`, watch
    // the record rather than delivering the failure through a dispatcher, so
    // the `notices` runs below still report it. The `job` call starts the
    // recovery that ends the job.
    d2.job(&job.id).await.unwrap();
    let rec = wait_done_record(&s, &job.id, 60).await;
    assert_eq!(rec["end"], json!("supervisor_lost"), "{rec}");
    let st = s.tmp.path().join("state");
    let hook = |profile: &Path, session: &str| {
        use std::io::Write;
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_autobahn-client"))
            .args(["notices", "--hook", "claude", "--state-dir"])
            .arg(&st)
            .env_remove("AUTOBAHN_WORKER")
            .env_remove("AUTOBAHN_SESSION")
            .env("CLAUDE_CONFIG_DIR", profile)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin
            .take()
            .unwrap()
            .write_all(
                format!(
                    r#"{{"session_id":"{session}","hook_event_name":"UserPromptSubmit","prompt":"p"}}"#
                )
                .as_bytes(),
            )
            .unwrap();
        String::from_utf8_lossy(&c.wait_with_output().unwrap().stdout).into_owned()
    };
    let other = s.tmp.path().join("other-profile");
    assert_eq!(hook(&other, "s1"), "", "another profile must hear nothing");
    let out = hook(&real, "s2");
    assert!(out.contains("WEB-1"), "the target profile: {out:?}");
    let out = hook(&link, "s3");
    assert!(out.contains("WEB-1"), "the link profile: {out:?}");
}

/// Recovery releases a lost job's task into `review` or `blocked` when it
/// was dispatched from that state, and a task dispatched from `backlog` into
/// `ready`, as the lease sweeper would (AB-50).
#[tokio::test]
async fn recovery_releases_into_review_or_blocked_when_dispatched_from_it() {
    for (prior, ts, end) in [
        ("review", TaskState::Review, "review"),
        ("blocked", TaskState::Blocked, "blocked"),
        ("backlog", TaskState::Backlog, "ready"),
    ] {
        let s = setup().await;
        s.svc
            .update_task(
                &s.admin,
                "WEB-1",
                autobahn_server::service::TaskPatch {
                    state: Some(ts),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let d = D::new(gated(&s)).build(&s);
        let d2 = D::new(gated(&s)).build(&s);
        let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
        kill_supervisor_and_worker(&s, &job.id).await;
        let j = wait_done(&d2, &job.id, 60).await;
        assert_eq!(j.end.as_deref(), Some("supervisor_lost"), "{j:?}");
        let t = task(&s, "WEB-1").await;
        assert_eq!(t["task"]["state"], end, "dispatched from {prior}");
        assert!(t["task"]["lease_holder"].is_null());
        assert_eq!(t["latest_handoff"]["author"], "alice/pi-local");
    }
}

/// A job that fails, times out or is canceled releases its task into the
/// state it was dispatched from, by the rule recovery uses: `review` into
/// `review`, `blocked` into `blocked`, anything else into `ready` (AB-85).
#[tokio::test]
async fn a_failed_timed_out_or_canceled_job_releases_into_the_dispatched_from_state() {
    for (prior, ts, end) in [
        ("review", TaskState::Review, "review"),
        ("blocked", TaskState::Blocked, "blocked"),
        ("ready", TaskState::Ready, "ready"),
    ] {
        for how in ["failed", "timed_out", "canceled"] {
            let s = setup().await;
            s.svc
                .update_task(
                    &s.admin,
                    "WEB-1",
                    autobahn_server::service::TaskPatch {
                        state: Some(ts),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let w = match how {
                "failed" => worker(&script(&s, "bad.sh", "echo boom\nexit 3")),
                _ => gated(&s),
            };
            let mut b = D::new(w);
            if how == "timed_out" {
                b.hooks.timeout_ms = Some(1000);
            }
            let d = b.build(&s);
            let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
            if how == "canceled" {
                wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
                d.cancel(&job.id).await.unwrap();
            }
            let j = wait_done(&d, &job.id, 60).await;
            let want = if how == "failed" { "failed" } else { how };
            assert_eq!(j.end.as_deref().unwrap_or("failed"), want, "{how}: {j:?}");
            let t = task(&s, "WEB-1").await;
            assert_eq!(t["task"]["state"], end, "{how}, dispatched from {prior}");
            assert!(t["task"]["lease_holder"].is_null());
            assert!(t["latest_handoff"].is_object(), "{how}");
        }
    }
}

/// SIGTERM to the supervisor while the worker runs releases a task
/// dispatched from `review` into `review`, as recovery of a lost job does.
#[tokio::test]
async fn a_sigterm_releases_into_review_when_dispatched_from_it() {
    let s = setup().await;
    s.svc
        .update_task(
            &s.admin,
            "WEB-1",
            autobahn_server::service::TaskPatch {
                state: Some(TaskState::Review),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    kill(owner_pid(&s, &job.id), libc::SIGTERM);
    let j = wait_done(&d, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("terminated"), "{j:?}");
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    assert_eq!(t["latest_handoff"]["author"], "alice/pi-local");
}

/// SIGTERM to the supervisor while the worker has a FIFO at `info/exclude`:
/// the stop path runs no git command (AB-134 item 1), so the job ends within
/// a bound instead of waiting out several 300 s git timeouts, and its error
/// says git was skipped. The worktree and the FIFO are left as they are.
#[test]
fn a_sigterm_with_a_fifo_at_git_info_runs_no_git() {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let s = setup().await;
            let body = r#"
echo work > work.txt
f="$(git rev-parse --git-common-dir)/info/exclude"
rm -f "$f"; mkfifo "$f"
touch "$AUTOBAHN_JOB_DIR/started"
while :; do sleep 0.1; done
"#;
            let d = D::new(worker(&script(&s, "stopfifo.sh", body))).build(&s);
            let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
            wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
            kill(owner_pid(&s, &job.id), libc::SIGTERM);
            let j = wait_done(&d, &job.id, 55).await;
            let fifo = s.repo.join(".git/info/exclude");
            let is_fifo = {
                use std::os::unix::fs::FileTypeExt;
                std::fs::symlink_metadata(&fifo).is_ok_and(|m| m.file_type().is_fifo())
            };
            let t = task(&s, "WEB-1").await;
            let handoff = t["latest_handoff"]["body"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let _ = tx.send((
                j,
                job_dir(&s, &job.id).join("worktree").exists(),
                is_fifo,
                handoff,
            ));
        });
    });
    let (j, kept, is_fifo, handoff) = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the job did not end within 60 s: the stop path ran git");
    assert_eq!(j.end.as_deref(), Some("terminated"), "{j:?}");
    let e = j.error.as_deref().unwrap_or_default();
    assert!(e.contains("no git command was run"), "{e}");
    assert!(e.contains("info/exclude"), "{e}");
    assert!(kept, "the worktree must be kept");
    assert!(is_fifo, "the FIFO must be left untouched");
    assert!(
        handoff.contains("No git command was run"),
        "the release handoff must say no git ran: {handoff}"
    );
    assert!(!handoff.contains("is being pushed"), "{handoff}");
}

/// Row 43: recovery kills a dead worker's leftover group. Row 60: and
/// keeps the worker's handoff text.
#[tokio::test]
async fn recovery_kills_a_dead_workers_leftover_group() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let d2 = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(&s, &job.id).await;
    let worker_pid = state(&s, &job.id)["worker"]["pid"].as_i64().unwrap() as i32;
    let child = read_pid(&job_dir(&s, &job.id).join("child.pid"));
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    assert!(wait_gone(worker_pid, 10).await);
    assert!(alive(child));
    d2.job(&job.id).await.unwrap();
    assert!(wait_gone(child, 2).await, "the leftover child survived");
    let j = wait_done(&d2, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("supervisor_lost"));
    // Stage 2: the worker exited on its own, so recovery kills its leftover
    // group without a kill reason and finishes the job with its handoff.
    assert!(state(&s, &job.id)["kill_reason"].is_null());
    // The leftover kill is named in the job's warnings.
    let killed = j
        .warnings
        .iter()
        .find(|w| w.contains("recovery killed processes the worker left"))
        .unwrap_or_else(|| panic!("no leftover-kill warning: {:?}", j.warnings));
    assert!(killed.contains(&format!("pid {child}")), "{killed}");
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    let body = t["latest_handoff"]["body"].as_str().unwrap();
    // Row 60.
    assert!(body.contains("UNPRINTED-LINE"), "{body}");
}

/// Row 3: a fast worker that is already finishing when dispatch first
/// polls.
#[tokio::test]
async fn dispatch_returns_a_job_already_finishing() {
    let s = setup().await;
    let p = s.tmp.path().join("pause");
    let mut b = D::new(quick(&s));
    b.hooks.pause = Some(("in_finishing".into(), p.clone()));
    b.dhooks.dispatch_first_poll_after = Some(s.tmp.path().join("pause.paused"));
    b.dhooks.dispatch_wait_ms = Some(2000);
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    assert_eq!(job.phase.as_deref(), Some("finishing"));
    std::fs::write(&p, "").unwrap();
    let j = wait_done(&d, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
}

/// Row 4: the supervisor dies after the gate byte.
#[tokio::test]
async fn a_supervisor_dead_after_the_gate_byte_is_recovered_by_dispatch() {
    let s = setup().await;
    let mut b = D::new(gated(&s));
    b.hooks.exit_after = Some("after_gate".into());
    let d = b.build(&s);
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("wait_job"), "{msg}");
    let id = only_job(&s);
    assert!(msg.contains(&id), "{msg}");
    let phase = state(&s, &id)["phase"].as_str().unwrap().to_string();
    assert!(phase == "recovering" || phase == "done", "{phase}");
    // Stage 2: the worker was executed, so recovery watches it until it
    // exits.
    wait_file(&job_dir(&s, &id).join("started"), 30).await;
    std::fs::write(job_dir(&s, &id).join("go"), "").unwrap();
    let j = wait_done(&d, &id, 60).await;
    assert_eq!(j.end.as_deref(), Some("supervisor_lost"));
    let cp = job_dir(&s, &id).join("child.pid");
    if cp.exists() {
        assert!(wait_gone(read_pid(&cp), 5).await);
    }
}

/// Row 6: an unexecutable worker program writes the gate's line to the log.
#[tokio::test]
async fn an_unexecutable_program_is_named_in_the_log() {
    let s = setup().await;
    let mut w = gated(&s);
    w.command = vec!["/nonexistent/program".into()];
    let d = D::new(w).build(&s);
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("starting worker pi-local (/nonexistent/program): "),
        "{msg}"
    );
    let logs: Vec<String> = std::fs::read_dir(s.tmp.path().join("state/jobs"))
        .unwrap()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path().join("worker.log")).ok())
        .collect();
    assert!(
        logs.iter()
            .any(|l| l.contains("exec /nonexistent/program: ")),
        "{logs:?}"
    );
}

/// Row 8: cancel before the gate.
#[tokio::test]
async fn cancel_before_the_gate_starts_no_worker() {
    let s = setup().await;
    let p = s.tmp.path().join("pause");
    let mut b = D::new(gated(&s));
    b.hooks.pause = Some(("before_gate".into(), p.clone()));
    let d = b.build(&s);
    let d2 = D::new(gated(&s)).build(&s);
    let dd = d.clone();
    let repo = s.repo.clone();
    let h = tokio::spawn(async move { dd.dispatch("WEB-1", "pi-local", &repo).await });
    wait_file(&s.tmp.path().join("pause.paused"), 30).await;
    let id = std::fs::read_dir(s.tmp.path().join("state/supervisors"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .find(|n| !n.starts_with('.'))
        .unwrap();
    let c = tokio::spawn(async move { d2.cancel(&id).await });
    let ids: Vec<_> = std::fs::read_dir(s.tmp.path().join("state/supervisors"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    wait_file(&ids[0].join("cancel"), 10).await;
    std::fs::write(&p, "").unwrap();
    let job = h.await.unwrap().unwrap();
    let _ = c.await;
    assert_eq!(job.end.as_deref(), Some("canceled"), "{job:?}");
    let st = state(&s, &job.id);
    assert!(st["worker"].is_null());
    assert!(!job_dir(&s, &job.id).join("started").exists());
    assert!(!job.worktree.exists());
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "ready");
}

/// Row 12: the worker's actor renewed the lease from another session.
#[tokio::test]
async fn a_lease_renewed_by_the_same_actor_is_not_released() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor_and_finish(&s, &job.id).await;
    leases_without_session(&s).await;
    let _: Value = worker_tracker(&s)
        .call("claim_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap();
    let d2 = D::new(gated(&s)).build(&s);
    let j = {
        d2.job(&job.id).await.unwrap();
        wait_done(&d2, &job.id, 60).await
    };
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "in_progress");
    assert_eq!(t["task"]["lease_holder"], "alice/pi-local");
    assert!(
        !after_claim(&t, &job.id)
            .iter()
            .any(|e| e["kind"] == "task_released")
    );
    assert!(
        j.error.as_deref().unwrap_or("").contains("lease_renewed"),
        "{:?}",
        j.error
    );
}

/// Row 13: the worker's actor re-claimed after the job's lease expired.
#[tokio::test]
async fn a_lease_reclaimed_by_the_same_actor_is_not_released() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor_and_finish(&s, &job.id).await;
    expire_leases(&s).await;
    let _: Value = worker_tracker(&s)
        .call("claim_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap();
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&job.id).await.unwrap();
    let j = wait_done(&d2, &job.id, 60).await;
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "in_progress");
    assert_eq!(t["task"]["lease_holder"], "alice/pi-local");
    assert!(
        j.error.as_deref().unwrap_or("").contains("task_claimed"),
        "{:?}",
        j.error
    );
}

/// Row 14: another actor released with force and claimed.
#[tokio::test]
async fn a_task_taken_by_another_actor_names_the_release() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor_and_finish(&s, &job.id).await;
    let o = other_tracker(&s);
    let _: Value = o
        .call("release_task", json!({ "task": "WEB-1", "force": true }))
        .await
        .unwrap();
    let _: Value = o
        .call("claim_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap();
    let rel_id = after_claim(&task(&s, "WEB-1").await, &job.id)
        .iter()
        .find(|e| e["kind"] == "task_released")
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&job.id).await.unwrap();
    let j = wait_done(&d2, &job.id, 60).await;
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["lease_holder"], "alice/other");
    let err = j.error.unwrap_or_default();
    assert!(
        err.contains(&format!("event {rel_id} (task_released")),
        "{err}"
    );
    let after: Vec<Value> = after_claim(&t, &job.id);
    let other_claim = after
        .iter()
        .position(|e| e["kind"] == "task_claimed")
        .unwrap();
    assert!(
        !after[other_claim..]
            .iter()
            .any(|e| e["kind"] == "handoff_written")
    );
}

/// AB-3841: another actor's writes on the claimed task while the worker
/// runs — a `log_progress` note, an applied owner answer — are not a
/// lease loss. A worker that then fails for its own reason is
/// reported with that failure alone: no `lease_lost`, no side branch, the
/// normal release, and a needs-attention line that names only the worker's
/// exit.
#[tokio::test]
async fn anothers_progress_and_answers_on_the_claimed_task_are_not_a_lease_loss() {
    use autobahn_server::service::questions::{NewAnswer, NewQuestion, QuestionOption};
    let s = setup().await;
    // A gated worker that fails for a reason of its own.
    let fail = r#"
echo work > work.txt
touch "$AUTOBAHN_JOB_DIR/started"
while [ ! -f "$AUTOBAHN_JOB_DIR/go" ]; do sleep 0.1; done
exit 3
"#;
    let d = D::new(worker(&script(&s, "gated-fail.sh", fail))).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    // The shapes from the first unattended fleet night: an attended lead's
    // progress note and a dispatching lead's applied owner answer, both
    // while the job's worker holds the lease. A label edit is covered by
    // `a_label_edit_on_the_claimed_task_is_not_a_lease_loss`.
    let _: Value = other_tracker(&s)
        .call(
            "log_progress",
            json!({ "task": "WEB-1", "note": "lead: looked at it" }),
        )
        .await
        .unwrap();
    let q = s
        .svc
        .ask_owner(
            &s.admin,
            "WEB-1",
            &NewQuestion {
                question: "Which way?".into(),
                options: vec![
                    QuestionOption {
                        id: "a".into(),
                        label: "A".into(),
                        detail: None,
                    },
                    QuestionOption {
                        id: "b".into(),
                        label: "B".into(),
                        detail: None,
                    },
                ],
                recommendation: "a".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    s.svc
        .answer_question(
            &s.admin,
            &q.question.id,
            &NewAnswer {
                answer: "a".into(),
                note: None,
            },
        )
        .await
        .unwrap();
    s.svc
        .apply_answer(&s.admin, &q.question.id, "told the worker", None)
        .await
        .unwrap();
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    // Watch the record, not the dispatcher, so the notice below is still
    // reported to this profile (AB-99).
    let rec = wait_done_record(&s, &job.id, 60).await;
    assert_eq!(rec["end"], json!("failed"), "{rec}");
    assert!(rec["lease_lost"].is_null(), "{}", rec["lease_lost"]);
    assert!(rec["side_branch"].is_null(), "{}", rec["side_branch"]);
    let err = rec["job"]["error"].as_str().unwrap();
    assert!(err.contains("worker exited with"), "{err}");
    assert!(!err.to_lowercase().contains("lease"), "{err}");
    // The job still owned the lease, so it released the task normally.
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "ready");
    assert!(t["task"]["lease_holder"].is_null());
    assert!(
        after_claim(&t, &job.id).iter().any(|e| {
            e["kind"] == "task_released"
                && e["data"]["note"]
                    .as_str()
                    .is_some_and(|n| n.starts_with(&format!("autobahn job {}", job.id)))
        }),
        "{t}"
    );
    // The needs-attention text names only the real failure.
    let layout = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state"));
    let scope = autobahn_client::notices::Scope::Profile(profile_a(&s));
    let notices =
        autobahn_client::notices::collect(&layout, &scope, autobahn_client::jobfiles::now_ms());
    assert_eq!(notices.len(), 1, "{notices:?}");
    let text = autobahn_client::notices::render(&notices);
    let line = text
        .lines()
        .find(|l| l.contains(&job.id))
        .unwrap_or_else(|| panic!("no line for the job: {text}"));
    assert!(
        line.contains("worker pi-local failed: worker exited with"),
        "{line}"
    );
    assert!(!line.to_lowercase().contains("lease"), "{line}");
}

/// AB-3841: a labels-only `update_task` on the claimed task mid-run — by
/// another session of the worker's own actor without `force`, and by
/// another actor with `force` — takes neither the lease nor the task, so the
/// job succeeds with no lease loss and no side branch.
#[tokio::test]
async fn a_label_edit_on_the_claimed_task_is_not_a_lease_loss() {
    for (who, force) in [("own actor", false), ("other actor", true)] {
        let s = setup().await;
        let d = D::new(gated(&s)).build(&s);
        let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
        wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
        let tracker = if force {
            other_tracker(&s)
        } else {
            worker_tracker(&s)
        };
        let mut args = json!({ "task": "WEB-1", "labels": ["triaged"] });
        if force {
            args["force"] = json!(true);
        }
        let _: Value = tracker.call("update_task", args).await.unwrap();
        let t = task(&s, "WEB-1").await;
        assert!(
            after_claim(&t, &job.id)
                .iter()
                .any(|e| { e["kind"] == "task_updated" && !e["data"]["labels"].is_null() }),
            "{who}: {t}"
        );
        std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
        let rec = wait_done_record(&s, &job.id, 60).await;
        assert_eq!(rec["end"], json!("succeeded"), "{who}: {rec}");
        assert!(rec["lease_lost"].is_null(), "{who}: {}", rec["lease_lost"]);
        assert!(
            rec["side_branch"].is_null(),
            "{who}: {}",
            rec["side_branch"]
        );
        assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review", "{who}");
    }
}

/// AB-3841 kept what AB-3660 needs: a lease that expired and was claimed
/// by another session of the same actor is a genuine loss, and the live
/// supervisor reports it.
#[tokio::test]
async fn a_lease_reclaimed_by_another_session_is_still_a_loss() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    expire_leases(&s).await;
    // The same actor claims from another session (no job session id).
    let _: Value = worker_tracker(&s)
        .call("claim_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap();
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    let j = wait_done(&d, &job.id, 60).await;
    assert!(!state(&s, &job.id)["lease_lost"].is_null());
    let err = j.error.unwrap_or_default();
    assert!(err.contains("the job's lease was lost"), "{err}");
    assert!(err.contains("task_claimed"), "{err}");
    // Nothing was released: the other session keeps the lease.
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["lease_holder"], "alice/pi-local");
    assert_eq!(t["task"]["state"], "in_progress");
    assert!(
        !after_claim(&t, &job.id)
            .iter()
            .any(|e| e["kind"] == "task_released"),
        "{t}"
    );
}

/// Row 15: dispatch stops after its claim.
#[tokio::test]
async fn a_dispatch_that_stopped_after_its_claim_is_released() {
    let s = setup().await;
    let mut b = D::new(gated(&s));
    b.dhooks.stop_after_claim = true;
    let d = b.build(&s);
    d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let id = d.jobs().await.first().map(|j| j.id.clone());
    // The first `jobs` call above is itself a finder.
    let id = id.unwrap_or_else(|| {
        std::fs::read_dir(s.tmp.path().join("state/supervisors"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .find(|n| !n.starts_with('.'))
            .unwrap()
    });
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&id).await.unwrap();
    wait_done(&d2, &id, 60).await;
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "ready");
    assert!(!job_dir(&s, &id).exists());
}

/// Row 16: dispatch stops before its claim; the worker's actor claims.
#[tokio::test]
async fn a_dispatch_that_stopped_before_its_claim_releases_nothing() {
    let s = setup().await;
    let mut b = D::new(gated(&s));
    b.dhooks.stop_before_claim = true;
    let d = b.build(&s);
    d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let id = std::fs::read_dir(s.tmp.path().join("state/supervisors"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .find(|n| !n.starts_with('.'))
        .unwrap();
    let _: Value = worker_tracker(&s)
        .call("claim_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap();
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&id).await.unwrap();
    wait_done(&d2, &id, 60).await;
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "in_progress");
    assert_eq!(t["task"]["lease_holder"], "alice/pi-local");
    assert!(!job_dir(&s, &id).exists());
    assert!(
        !t["history"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "task_released")
    );
}

/// Row 17: dying between the spawn and the `running` write.
#[tokio::test]
async fn a_supervisor_dead_before_running_starts_no_worker() {
    let s = setup().await;
    let mut b = D::new(gated(&s));
    b.hooks.exit_after = Some("after_spawn".into());
    let d = b.build(&s);
    d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let id = only_job(&s);
    let j = wait_done(&d, &id, 60).await;
    assert!(!j.worktree.exists());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!job_dir(&s, &id).join("started").exists());
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "ready");
}

/// Row 18: dying after the `running` write, before the gate byte.
#[tokio::test]
async fn a_supervisor_dead_before_the_byte_starts_no_worker() {
    let s = setup().await;
    let mut b = D::new(gated(&s));
    b.hooks.exit_after = Some("after_running".into());
    // No short dispatch wait: one that expires before the supervisor reaches
    // `after_running` (a busy machine) writes the cancel file, and the job
    // ends `canceled`.
    let d = b.build(&s);
    let _ = d.dispatch("WEB-1", "pi-local", &s.repo).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let id = std::fs::read_dir(s.tmp.path().join("state/supervisors"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .find(|n| !n.starts_with('.'))
        .unwrap();
    let j = {
        d.job(&id).await.unwrap();
        wait_done(&d, &id, 60).await
    };
    assert!(!job_dir(&s, &id).join("started").exists());
    assert_eq!(j.end.as_deref(), Some("supervisor_lost"));
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "ready");
}

/// Row 19: the dead owner's processes are killed.
#[tokio::test]
async fn recovery_kills_the_dead_owners_git_in_flight() {
    let s = setup().await;
    let mut b = D::new(quick(&s));
    b.hooks.exit_after = Some("in_finishing_git".into());
    b.hooks.sleep_command = Some(vec![
        "/bin/sh".into(),
        "-c".into(),
        // `exec VAR=value cmd` makes sh look for a program named
        // `VAR=value`; the assignment goes before `exec`.
        sleeper_exec_sh(),
    ]);
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await;
    let id = match job {
        Ok(j) => j.id,
        Err(_) => only_job(&s),
    };
    let pidf = ctl(&s, &id).join("hook-sleep.pid");
    wait_file(&pidf, 30).await;
    let sleep_pid = read_pid(&pidf);
    // The sleeper sleeps 60 s, so it is gone below only if recovery killed
    // it. Dispatch's own wait may already have started that recovery.
    d.job(&id).await.unwrap();
    wait_done(&d, &id, 60).await;
    assert!(
        wait_gone(sleep_pid, 5).await,
        "the dead owner's sleep survived"
    );
    // S19: recovery removed the dead owner's index.lock, so finish's commit
    // and push went through.
    let tip = remote_tip(&s, "task/web-1");
    assert_eq!(
        git(&s.remote, &["show", &format!("{tip}:quick.txt")]),
        "quick"
    );
}

/// S9 with a job tree the worker rewrote, by `rewrite` (a shell snippet run
/// in the tree with `$decoy` and `$job` set), to reach a decoy repository
/// outside the job (AB-2546): the dead owner's git left `index.lock` in the
/// decoy, and recovery, which finds the git directory from the files and
/// checks it, not by git in the tree, leaves it there and says why.
async fn recovery_leaves_the_index_lock_a_rewritten_tree_reaches(rewrite: &str) {
    let s = setup().await;
    let decoy = s.tmp.path().join("decoy");
    let body = format!(
        "{QUICK}\ndecoy={d}\njob=\"$(cd .. && pwd -P)\"\ngit init --quiet \"$decoy\"\n{rewrite}\n",
        d = decoy.display()
    );
    let mut b = D::new(worker(&script(&s, "redirect.sh", &body)));
    b.hooks.exit_after = Some("in_finishing_git".into());
    let d = b.build(&s);
    let id = match d.dispatch("WEB-1", "pi-local", &s.repo).await {
        Ok(j) => j.id,
        Err(_) => only_job(&s),
    };
    let lock = decoy.join(".git/index.lock");
    wait_file(&lock, 30).await;
    d.job(&id).await.unwrap();
    let j = wait_done(&d, &id, 60).await;
    assert!(lock.exists(), "recovery removed {}: {j:?}", lock.display());
    assert!(
        j.warnings
            .iter()
            .any(|w| w.contains("did not look for a leftover index.lock")),
        "{:?}",
        j.warnings
    );
}

#[tokio::test]
async fn recovery_removes_no_index_lock_a_redirected_git_file_names() {
    recovery_leaves_the_index_lock_a_rewritten_tree_reaches(
        "printf 'gitdir: %s/.git\\n' \"$decoy\" > .git",
    )
    .await;
}

/// `gitdir: <job>/l ` with a trailing space, where `l` links to the
/// registered directory and `l ` to the decoy's.
#[tokio::test]
async fn recovery_removes_no_index_lock_through_a_gitdir_with_a_trailing_space() {
    recovery_leaves_the_index_lock_a_rewritten_tree_reaches(
        "reg=$(sed -n 's/^gitdir: //p' .git)\n\
         ln -s \"$reg\" \"$job/l\"\n\
         ln -s \"$decoy/.git\" \"$job/l \"\n\
         printf 'gitdir: %s/l \\n' \"$job\" > .git",
    )
    .await;
}

/// A `gitdir:` line followed by a second line, which git reads as part of
/// the path.
#[tokio::test]
async fn recovery_removes_no_index_lock_through_a_two_line_git_file() {
    recovery_leaves_the_index_lock_a_rewritten_tree_reaches(
        "reg=$(sed -n 's/^gitdir: //p' .git)\n\
         ln -s \"$reg\" \"$job/l\"\n\
         ln -s \"$decoy/.git\" \"$job/l\nx\"\n\
         printf 'gitdir: %s/l\\nx\\n' \"$job\" > .git",
    )
    .await;
}

/// The worktree path itself replaced by a symlink to the decoy.
#[tokio::test]
async fn recovery_removes_no_index_lock_through_a_symlinked_worktree() {
    recovery_leaves_the_index_lock_a_rewritten_tree_reaches(
        "mv \"$job/worktree\" \"$job/moved\"\nln -s \"$decoy\" \"$job/worktree\"",
    )
    .await;
}

/// Row 20 and row 49: dying after `released`; recovery completes the
/// upload and removes the pushed job's worktree.
#[tokio::test]
async fn a_supervisor_dead_after_released_is_completed() {
    let s = setup().await;
    let mut b = D::new(quick(&s));
    b.hooks.exit_after = Some("after_released".into());
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await;
    let id = match job {
        Ok(j) => j.id,
        Err(_) => only_job(&s),
    };
    let handoffs_before = |t: &Value| {
        t["history"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "handoff_written")
            .count()
    };
    let j = wait_done(&d, &id, 60).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    assert_eq!(j.end.as_deref(), Some("succeeded"));
    assert!(
        j.warnings
            .iter()
            .any(|w| w.contains("died after the worker finished")),
        "{:?}",
        j.warnings
    );
    let a = attempts(&s, "WEB-1").await;
    assert_eq!(a.len(), 1);
    assert_eq!(
        a[0].outcome,
        autobahn_server::model::AttemptOutcome::Succeeded
    );
    assert_eq!(
        a[0].handoff_id.as_deref(),
        j.handoff.as_ref().map(|h| h.id.as_str())
    );
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    assert_eq!(handoffs_before(&t), 1);
    // Row 49.
    assert!(!j.worktree.exists());
    assert!(j.cleaned_up);
    assert_eq!(git(&s.repo, &["branch", "--list", &j.branch]), "");
}

/// Row 21: dying after the upload; the server has one attempt.
#[tokio::test]
async fn a_supervisor_dead_after_the_upload_does_not_upload_twice() {
    let s = setup().await;
    let mut b = D::new(quick(&s));
    b.hooks.exit_after = Some("after_upload".into());
    let d = b.build(&s);
    let id = match d.dispatch("WEB-1", "pi-local", &s.repo).await {
        Ok(j) => j.id,
        Err(_) => only_job(&s),
    };
    let j = wait_done(&d, &id, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    assert_eq!(attempts(&s, "WEB-1").await.len(), 1);
}

/// Row 46: dying after the pending file is removed.
#[tokio::test]
async fn a_supervisor_dead_after_the_pending_file_is_removed_builds_no_attempt() {
    let s = setup().await;
    let mut b = D::new(quick(&s));
    b.hooks.exit_after = Some("after_pending_removed".into());
    let d = b.build(&s);
    let id = match d.dispatch("WEB-1", "pi-local", &s.repo).await {
        Ok(j) => j.id,
        Err(_) => only_job(&s),
    };
    let j = wait_done(&d, &id, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    assert_eq!(j.attempt, None);
    assert!(
        j.warnings
            .iter()
            .any(|w| w.contains("no attempt.pending.json was left in uploading")),
        "{:?}",
        j.warnings
    );
    assert_eq!(attempts(&s, "WEB-1").await.len(), 1);
}

/// Send `sig` to the job's supervisor from a child process with a known
/// PID; the job's error and `state.json` name that PID and this uid.
async fn signal_sender_is_recorded(sig: i32, name: &str) {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    let target = owner_pid(&s, &job.id);
    // The shell's `kill` builtin sends from the shell, which stays alive
    // afterwards so its executable path can be read. The trailing `:` keeps
    // `sleep` from being the last command, which dash would exec in place of
    // itself.
    let mut sender = Command::new("sh")
        .args(["-c", &format!("kill -{sig} {target}; sleep 20; :")])
        .spawn()
        .unwrap();
    let sender_pid = sender.id() as i32;
    let j = wait_done(&d, &job.id, 60).await;
    let _ = sender.kill();
    let _ = sender.wait();
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    let want = format!("stopped by {name} from pid {sender_pid} (uid {uid}");
    let error = j.error.clone().unwrap_or_default();
    assert!(error.contains(&want), "{error}");
    let st = state(&s, &job.id);
    assert_eq!(st["stopped_by"], name);
    assert_eq!(st["stopped_by_sender"]["pid"], sender_pid, "{st}");
    assert_eq!(st["stopped_by_sender"]["uid"], uid, "{st}");
    // The sender's executable, not its arguments.
    let exe = st["stopped_by_sender"]["exe"].as_str().unwrap_or_default();
    // `sh` is bash on macOS and dash or bash on Linux.
    assert!(
        ["/sh", "/bash", "/dash"].iter().any(|n| exe.ends_with(n)),
        "{st}"
    );
    assert!(
        !exe.contains("sleep 20") && !error.contains("sleep 20"),
        "{st}"
    );
}

#[tokio::test]
async fn sigterm_sender_pid_and_uid_are_recorded() {
    signal_sender_is_recorded(libc::SIGTERM, "SIGTERM").await;
}

#[tokio::test]
async fn sigint_sender_pid_and_uid_are_recorded() {
    signal_sender_is_recorded(libc::SIGINT, "SIGINT").await;
}

/// Row 22 and row 23: SIGTERM to a running supervisor.
#[tokio::test]
async fn sigterm_stops_the_job_and_pushes_a_side_branch() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    let worker_pid = state(&s, &job.id)["worker"]["pid"].as_i64().unwrap() as i32;
    let child = read_pid(&job_dir(&s, &job.id).join("child.pid"));
    kill(owner_pid(&s, &job.id), libc::SIGTERM);
    assert!(wait_gone(worker_pid, 2).await);
    assert!(wait_gone(child, 2).await);
    let j = wait_done(&d, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("terminated"), "{j:?}");
    assert_eq!(state(&s, &job.id)["stopped_by"], "SIGTERM");
    let side = format!("task/web-1-{}", job.id);
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "ready");
    let body = t["latest_handoff"]["body"].as_str().unwrap();
    assert!(body.contains(&side), "{body}");
    let files = git(
        &s.remote,
        &["ls-tree", "--name-only", &format!("refs/heads/{side}")],
    );
    assert!(files.contains("work.txt"), "{files}");
    let a = attempts(&s, "WEB-1").await;
    assert_eq!(a.len(), 1);
    assert_eq!(
        a[0].code.as_ref().and_then(|c| c.branch.as_deref()),
        Some(side.as_str())
    );
    // Row 23.
    assert_eq!(
        git(&s.repo, &["config", &format!("branch.{}.merge", j.branch)]),
        "refs/heads/task/web-1"
    );
}

/// SIGTERM to the supervisor of an unsandboxed job whose worker pointed its
/// tree's `.git` at another clone of the same remote, on the job's branch
/// (AB-4850): the side-branch commit checks the tree first, so nothing is
/// committed in that clone or pushed, the job's warning says why and that
/// the worker's files are kept, and they are.
#[tokio::test]
async fn sigterm_commits_no_side_branch_in_a_clone_the_trees_git_names() {
    let s = setup().await;
    let decoy = s.tmp.path().join("decoy");
    let body = format!(
        "echo work > work.txt\n\
         b=$(git symbolic-ref --short HEAD)\n\
         git clone --quiet \"$(git remote get-url origin)\" {d}\n\
         git -C {d} checkout --quiet -b \"$b\"\n\
         echo DECOY-ONLY > {d}/decoy.txt\n\
         printf 'gitdir: %s/.git\\n' {d} > .git\n\
         touch \"$AUTOBAHN_JOB_DIR/started\"\n\
         while :; do sleep 0.1; done",
        d = decoy.display()
    );
    let d = D::new(worker(&script(&s, "redirect.sh", &body))).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    kill(owner_pid(&s, &job.id), libc::SIGTERM);
    let j = wait_done(&d, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("terminated"), "{j:?}");
    assert!(
        j.warnings
            .iter()
            .any(|w| w.contains("side branch push refused")
                && w.contains("failed its check")
                && w.contains("the worker's files are kept")),
        "{:?}",
        j.warnings
    );
    assert_eq!(
        git(&decoy, &["rev-parse", "HEAD"]),
        git(&decoy, &["rev-parse", "origin/main"])
    );
    let st = git(&decoy, &["status", "--porcelain"]);
    assert!(st.contains("?? decoy.txt"), "{st}");
    let subjects = git(&s.remote, &["log", "--all", "--format=%s"]);
    assert!(!subjects.contains("worker output"), "{subjects}");
    assert!(j.worktree.join("work.txt").exists());
}

/// SIGTERM to the supervisor of a `no_push` job (a maintainer sweep's
/// triage, AB-147): no side branch is pushed.
#[tokio::test]
async fn sigterm_on_a_no_push_job_pushes_no_side_branch() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let before = git(&s.remote, &["for-each-ref", "--format=%(refname)"]);
    let job = d
        .dispatch_opts(
            "WEB-1",
            "pi-local",
            &s.repo,
            autobahn_client::dispatch::JobOptions {
                no_push: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    kill(owner_pid(&s, &job.id), libc::SIGTERM);
    let j = wait_done(&d, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("terminated"), "{j:?}");
    assert!(state(&s, &job.id)["side_branch"].is_null());
    assert_eq!(
        git(&s.remote, &["for-each-ref", "--format=%(refname)"]),
        before,
        "a ref was pushed"
    );
}

/// Row 26 is a unit test in procs (descriptor passing).
#[test]
fn a_lock_passed_at_its_own_number_stays_held_in_the_child() {
    use autobahn_client::procs::{FdPlacement, try_lock};
    use std::os::fd::AsRawFd;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.lock");
    let lock = try_lock(&path).unwrap().unwrap();
    let fd = lock.as_raw_fd();
    let placement = FdPlacement::new(&[(fd, fd)]).unwrap();
    let mut cmd = std::process::Command::new("sleep");
    cmd.arg("2");
    use std::os::unix::process::CommandExt;
    // SAFETY: the closure only calls dup2.
    unsafe {
        cmd.pre_exec(placement.pre_exec());
    }
    let mut child = cmd.spawn().unwrap();
    drop(placement);
    drop(lock);
    assert!(
        try_lock(&path).unwrap().is_none(),
        "the child's copy closed at exec"
    );
    let _ = child.kill();
    let _ = child.wait();
}

/// Row 27: one job per task.
#[tokio::test]
async fn a_second_dispatch_of_a_task_waits_for_the_task_lock() {
    let s = setup().await;
    let p = s.tmp.path().join("pause");
    let mut b = D::new(gated(&s));
    b.dhooks.pause_before_claim = Some(p.clone());
    let d = b.build(&s);
    let d2 = D::new(gated(&s)).build(&s);
    let dd = d.clone();
    let repo = s.repo.clone();
    let h = tokio::spawn(async move { dd.dispatch("WEB-1", "pi-local", &repo).await });
    wait_file(&s.tmp.path().join("pause.paused"), 30).await;
    let err = d2.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("already has a dispatch in progress"),
        "{err:#}"
    );
    let n = |p: &str| {
        std::fs::read_dir(s.tmp.path().join(p))
            .map(|d| d.count())
            .unwrap_or(0)
    };
    assert_eq!(n("state/supervisors"), 0);
    assert_eq!(n("state/jobs"), 0);
    std::fs::write(&p, "").unwrap();
    let job = h.await.unwrap().unwrap();
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    wait_done(&d, &job.id, 60).await;
}

/// After a project rename (WEB to SITE), a dispatch by the former key takes
/// the same task lock as one by the current key, so it is refused while the
/// first is between its lock and its claim.
#[tokio::test]
async fn two_spellings_of_a_task_take_the_same_task_lock() {
    let s = setup().await;
    s.svc.rename_project("WEB", "SITE", false).await.unwrap();
    let p = s.tmp.path().join("pause");
    let mut b = D::new(gated(&s));
    b.dhooks.pause_before_claim = Some(p.clone());
    let d = b.build(&s);
    let d2 = D::new(gated(&s)).build(&s);
    let dd = d.clone();
    let repo = s.repo.clone();
    let h = tokio::spawn(async move { dd.dispatch("SITE-1", "pi-local", &repo).await });
    wait_file(&s.tmp.path().join("pause.paused"), 30).await;
    let err = d2.dispatch("web-1", "pi-local", &s.repo).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("SITE-1 already has a dispatch in progress"),
        "{err:#}"
    );
    std::fs::write(&p, "").unwrap();
    let job = h.await.unwrap().unwrap();
    assert_eq!(job.task, "SITE-1");
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    wait_done(&d, &job.id, 60).await;
}

/// Row 28: `max_jobs = 1` queues the second job.
#[tokio::test]
async fn max_jobs_queues_a_second_job() {
    let s = setup().await;
    let mut w = gated(&s);
    w.max_jobs = Some(1);
    let d = D::new(w).build(&s);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &a.id).join("started"), 30).await;
    let b = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    assert_eq!(b.phase.as_deref(), Some("queued"), "{b:?}");
    assert_eq!(task(&s, "WEB-2").await["task"]["state"], "in_progress");
    let v = d.job(&b.id).await.unwrap();
    let q = v.queue.unwrap();
    assert_eq!(q.position, 1);
    assert_eq!(q.running, vec![a.id.clone()]);
    std::fs::write(job_dir(&s, &a.id).join("go"), "").unwrap();
    wait_file(&job_dir(&s, &b.id).join("started"), 30).await;
    std::fs::write(job_dir(&s, &b.id).join("go"), "").unwrap();
    wait_done(&d, &b.id, 60).await;
    // Cancelling a queued job.
    let c1 = d.dispatch("WEB-3", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &c1.id).join("started"), 30).await;
    let c2 = d.dispatch("WEB-4", "pi-local", &s.repo).await.unwrap();
    assert_eq!(c2.phase.as_deref(), Some("queued"));
    let j = d.cancel(&c2.id).await.unwrap();
    assert_eq!(j.end.as_deref(), Some("canceled"), "{j:?}");
    assert_eq!(task(&s, "WEB-4").await["task"]["state"], "ready");
    assert!(!c2.worktree.exists());
    std::fs::write(job_dir(&s, &c1.id).join("go"), "").unwrap();
    wait_done(&d, &c1.id, 60).await;
}

/// Row 29 and row 30: slots and the queue view are per worker.
#[tokio::test]
async fn slots_are_per_worker() {
    let s = setup().await;
    let mut wa = gated(&s);
    wa.max_jobs = Some(1);
    let wb = wa.clone();
    let mut b = D::new(wa);
    b.workers.push(("pi-b".into(), wb));
    let d = b.build(&s);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &a.id).join("started"), 30).await;
    let bj = d.dispatch("WEB-2", "pi-b", &s.repo).await.unwrap();
    // A's job holds its slot until `go` is written, so B's job starting at
    // all shows the slots are per worker; the limit only allows for load.
    wait_file(&job_dir(&s, &bj.id).join("started"), 30).await;
    // Row 30.
    let q = d.dispatch("WEB-3", "pi-local", &s.repo).await.unwrap();
    let v = d.job(&q.id).await.unwrap();
    assert_eq!(v.queue.unwrap().running, vec![a.id.clone()]);
    for id in [&a.id, &bj.id] {
        std::fs::write(job_dir(&s, id).join("go"), "").unwrap();
    }
    wait_file(&job_dir(&s, &q.id).join("started"), 30).await;
    std::fs::write(job_dir(&s, &q.id).join("go"), "").unwrap();
    wait_done(&d, &q.id, 60).await;
}

/// Row 31: the queue is first in, first out.
#[tokio::test]
async fn the_queue_is_fifo() {
    let s = setup().await;
    let mut w = gated(&s);
    w.max_jobs = Some(1);
    let first = D::new(w.clone()).build(&s);
    let a = first.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &a.id).join("started"), 30).await;
    let mut ids = Vec::new();
    for (i, t) in ["WEB-2", "WEB-3", "WEB-4", "WEB-5", "WEB-6"]
        .iter()
        .enumerate()
    {
        let mut b = D::new(w.clone());
        // Later tickets poll first.
        b.hooks.queue_poll_offset_ms = Some(500 - 100 * i as u64);
        let d = b.build(&s);
        ids.push(d.dispatch(t, "pi-local", &s.repo).await.unwrap().id);
    }
    std::fs::write(job_dir(&s, &a.id).join("go"), "").unwrap();
    let mut order = Vec::new();
    for _ in 0..ids.len() {
        let t = std::time::Instant::now();
        let next = loop {
            if let Some(id) = ids
                .iter()
                .find(|id| !order.contains(*id) && job_dir(&s, id).join("started").exists())
            {
                break id.clone();
            }
            if t.elapsed() >= Duration::from_secs(60) {
                let state = s.tmp.path().join("state");
                let last = order.last().unwrap_or(&a.id);
                let reports: String = std::iter::once(last)
                    .chain(ids.iter().filter(|id| !order.contains(*id)))
                    .map(|id| job_report(&state, id))
                    .collect();
                panic!(
                    "no queued job started within 60 s of job {last} getting go; started so \
                     far: {order:?}{reports}"
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        order.push(next.clone());
        std::fs::write(job_dir(&s, &next).join("go"), "").unwrap();
    }
    assert_eq!(order, ids);
    for id in &ids {
        wait_done(&first, id, 60).await;
    }
}

/// Row 33: a worker's own client reads but does not recover or cancel.
#[tokio::test]
async fn a_workers_own_client_does_not_recover_or_cancel() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor_and_finish(&s, &job.id).await;
    let cfg = client_toml(&s);
    let mut w = McpProc::start_env(&s, &cfg, Some("other-job")).await;
    let st = w.call("job_status", json!({ "job": job.id })).await;
    assert_eq!(st["items"][0]["phase"], "running", "{st}");
    // Give a startup recovery task time to run, if one were started.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let free = autobahn_client::procs::try_lock_existing(&ctl(&s, &job.id).join("supervisor.lock"))
        .unwrap();
    assert!(free.is_some(), "a finder holds the lock");
    drop(free);
    assert_eq!(state(&s, &job.id)["phase"], "running");
    let r = w.call_raw("cancel_job", json!({ "job": job.id })).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("started by dispatch"), "{r}");
    assert!(!ctl(&s, &job.id).join("cancel").exists());
    w.stdin = None;
    let _ = w.child.wait().await;
    // Clean up: recover from a normal client.
    d.job(&job.id).await.unwrap();
    wait_done(&d, &job.id, 60).await;
}

/// Row 34: the worker starts with SIGPIPE at its default action.
#[tokio::test]
async fn the_worker_starts_with_sigpipe_at_default() {
    let s = setup().await;
    let mut w = gated(&s);
    w.command = vec![
        "/bin/sh".into(),
        "-c".into(),
        "kill -PIPE $$; touch \"$AUTOBAHN_JOB_DIR/trajectory/survived\"".into(),
    ];
    let d = D::new(w).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_done(&d, &job.id, 60).await;
    // In trajectory/, which the job's end keeps.
    assert!(!job_dir(&s, &job.id).join("trajectory/survived").exists());
}

/// Row 36: the worker-group kill rule.
#[test]
fn the_worker_group_kill_takes_only_the_jobs_processes() {
    use autobahn_client::procs::{ProcRead, group_members, kill_worker_group, start_time};
    use std::os::unix::process::CommandExt;
    let id = "6b0dd479-1-0-0badcafe";
    let dir = tempfile::tempdir().unwrap();
    let pids = dir.path().join("pids");
    let sl = sleeper_sh();
    // The leader starts with the variable and execs without it; a second
    // member has it; a third has neither.
    let leader = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!(
            "{sl} & echo $! > {p}.with; env -u AUTOBAHN_WORKER {sl} & echo $! > {p}.without; \
             exec env -u AUTOBAHN_WORKER {sl}",
            p = pids.display()
        ))
        .env("AUTOBAHN_WORKER", id)
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = leader.id() as i32;
    let t = std::time::Instant::now();
    while group_members(pgid).unwrap().len() < 3 || !dir.path().join("pids.without").exists() {
        assert!(t.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(300));
    let with = read_pid(&dir.path().join("pids.with"));
    let without = read_pid(&dir.path().join("pids.without"));
    let ProcRead::Found(start) = start_time(pgid) else {
        panic!("no start time")
    };
    let r = kill_worker_group(pgid, &start, id, || {});
    assert!(r.matched);
    assert!(r.left.is_empty(), "{:?}", r.left);
    let mut leader = leader;
    let _ = leader.wait();
    assert!(gone(with), "the member with the variable survived");
    assert!(alive(without), "the member without the variable was killed");
    kill(without, libc::SIGKILL);
    // A group with no matching member is left alone.
    let other = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(sleeper_exec_sh())
        .env_remove("AUTOBAHN_WORKER")
        .process_group(0)
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let r = kill_worker_group(other.id() as i32, &start, id, || {});
    assert!(!r.matched);
    assert!(
        !gone(other.id() as i32),
        "the unmatched group's process is gone"
    );
    let mut other = other;
    let _ = other.kill();
    let _ = other.wait();
}

/// A job id for a scan or sweep test, unique to this run (AB-3757).
/// `scan_job_processes` deliberately matches any process on the machine
/// whose `AUTOBAHN_WORKER` is the job id — a worker's process can run
/// anywhere, and a real id (`dispatch::new_job_id`) is unique per dispatch
/// — so with a fixed id here, a concurrent run of this suite from another
/// checkout spawns sleepers these tests' scans pick up. The sweep's
/// `scope` keeps them from being signalled, so they land in
/// `SweepReport::left` and fail the exact assertions. The pid and a
/// random tail make the marker this run's own, as a real id's are.
fn scan_test_id(n: u32) -> String {
    format!(
        "6b0dd479-{}-{n}-{}",
        std::process::id(),
        autobahn_client::procs::random_hex()
    )
}

/// AB-186: which processes the job-end sweep takes, read without
/// signalling any (`scan_job_processes`), then a sweep bounded to the job
/// directory. Nothing here can signal a process outside the test's
/// temporary directory, even with the rules broken: the scan sends no
/// signal, and the sweep's `scope` is checked at the signal.
///
/// The job's: a process with the job's marker wherever its working
/// directory is; a process with an empty environment (as macOS returns for
/// a platform binary such as `/bin/bash`) in the job directory that
/// started after the worker and was orphaned, or whose parent has the
/// job's marker. Not the job's: a process with a sibling job's marker
/// (`<id>x`, whose name has this job's id as a prefix) in that job's
/// directory; processes with a readable environment and no marker; an
/// empty environment in the sibling's directory, or started before the
/// worker, or whose parent has the sibling's marker (a shell another job's
/// worker started here). Those not the job's in the job directory are
/// reported.
#[test]
fn the_job_end_sweep_takes_only_the_jobs_processes() {
    use autobahn_client::procs::{ProcRead, scan_job_processes, start_time, sweep_job_processes};
    let id = scan_test_id(0);
    let id = id.as_str();
    let sibling = format!("{id}x");
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let jobs = t.join("jobs");
    let mine = jobs.join(id).join("worktree");
    let theirs = jobs.join(&sibling).join("worktree");
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&theirs).unwrap();
    let q = |p: &Path| format!("'{}'", p.display());
    // A sleeper (this binary, whose environment is readable) in `cwd`, in a
    // session of its own, with `marker` as AUTOBAHN_WORKER and, with
    // `child`, `sh <child>` as a child.
    let sleeper = |marker: Option<&str>, cwd: &Path, child: Option<&Path>| {
        let argv = sleeper_argv();
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..])
            .current_dir(cwd)
            .env_remove("AUTOBAHN_WORKER")
            .env("AUTOBAHN_TEST_SLEEP", "1")
            .env("AUTOBAHN_TEST_SETSID", "1")
            .env("AUTOBAHN_TEST_SUBREAPER", "1")
            .env("HYGIENE_SKIP", "1");
        if let Some(m) = marker {
            c.env("AUTOBAHN_WORKER", m);
        }
        if let Some(s) = child {
            c.env("AUTOBAHN_TEST_CHILD_SH", s);
        }
        c.spawn().unwrap()
    };
    // `/bin/sleep` under `env -i`: an empty environment, which on macOS
    // cannot be read either.
    let bare = "env -i /bin/sleep 60";
    // The orphans: `sh` starts them and exits, so they are reparented (to
    // pid 1 on macOS; on Linux to `reaper`, a subreaper with the job's
    // marker, so the test's own binary is not their parent). `before` is
    // started before the worker, the others after it.
    let orphans = t.join("orphans.sh");
    std::fs::write(
        &orphans,
        format!(
            "cd {mine}; {bare} & echo $! > {t}/before.pid\n\
             while [ ! -f {t}/go ]; do sleep 0.02; done\n\
             cd {mine}; {bare} & echo $! > {t}/bare.pid\n\
             cd {theirs}; {bare} & echo $! > {t}/bare_sib.pid\n\
             touch {t}/orphans.done\n",
            mine = q(&mine),
            theirs = q(&theirs),
            t = q(t),
        ),
    )
    .unwrap();
    let mut reaper = sleeper(Some(id), t, Some(&orphans));
    let before = read_pid(&t.join("before.pid"));
    std::thread::sleep(Duration::from_millis(50));
    // Marked, elsewhere: the job's. Its start time stands for the worker's.
    let mut marked = sleeper(Some(id), t, None);
    let ProcRead::Found(worker_start) = start_time(marked.id() as i32) else {
        panic!("no start time")
    };
    std::thread::sleep(Duration::from_millis(50));
    std::fs::write(t.join("go"), "").unwrap();
    let bare_pid = read_pid(&t.join("bare.pid"));
    let bare_sib = read_pid(&t.join("bare_sib.pid"));
    // A child with an empty environment in this job's worktree, whose
    // parent has the sibling's marker; and one whose parent has the job's.
    let child_of = |name: &str| {
        let p = t.join(format!("{name}.sh"));
        std::fs::write(
            &p,
            format!(
                "cd {mine}; echo $$ > {t}/{name}.pid; exec {bare}\n",
                mine = q(&mine),
                t = q(t)
            ),
        )
        .unwrap();
        p
    };
    let mut foreign_parent = sleeper(Some(&sibling), t, Some(&child_of("foreign")));
    let mut own_parent = sleeper(Some(id), t, Some(&child_of("own")));
    let foreign = read_pid(&t.join("foreign.pid"));
    let own = read_pid(&t.join("own.pid"));
    // The sibling job's, in the sibling's worktree.
    let mut sib = sleeper(Some(&sibling), &theirs, None);
    // Unmarked with a readable environment, in this job's worktree:
    // someone else's.
    let mut in_dir = sleeper(None, &mine, None);
    // Unmarked, elsewhere.
    let mut other = sleeper(None, t, None);
    // Let each `sh` exec and the orphans' parent exit.
    while !t.join("orphans.done").exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(500));

    let scan = scan_job_processes(id, &jobs.join(id), Some(&worker_start));
    let swept = scan.as_ref().ok().map(|_| {
        sweep_job_processes(
            id,
            &jobs.join(id),
            Some(&worker_start),
            &[],
            Some(&jobs.join(id)),
        )
    });
    let alive_after: Vec<i32> = [
        before,
        bare_sib,
        foreign,
        in_dir.id() as i32,
        other.id() as i32,
    ]
    .into_iter()
    .chain([sib.id() as i32])
    .filter(|p| alive(*p))
    .collect();
    for c in [
        &mut reaper,
        &mut marked,
        &mut foreign_parent,
        &mut own_parent,
        &mut sib,
        &mut in_dir,
        &mut other,
    ] {
        let _ = c.kill();
        let _ = c.wait();
    }
    for p in [before, bare_pid, bare_sib, foreign, own] {
        kill(p, libc::SIGKILL);
    }

    let scan = scan.unwrap();
    let sorted = |mut v: Vec<i32>| {
        v.sort_unstable();
        v
    };
    let jobs_pids = sorted(scan.jobs.iter().map(|(p, _)| *p).collect());
    let want = sorted(vec![
        reaper.id() as i32,
        marked.id() as i32,
        own_parent.id() as i32,
        bare_pid,
        own,
    ]);
    assert_eq!(jobs_pids, want, "{scan:?}");
    let reported: Vec<i32> = scan.in_dir.iter().map(|l| l.pid).collect();
    let want_reported = sorted(vec![before, foreign, in_dir.id() as i32]);
    assert_eq!(reported, want_reported, "{scan:?}");
    // The sweep, bounded to the job directory, kills the job's processes
    // there and leaves those elsewhere.
    let r = swept.unwrap().unwrap();
    let killed = sorted(r.killed.iter().map(|l| l.pid).collect());
    assert_eq!(killed, sorted(vec![bare_pid, own]), "{r:?}");
    let left = sorted(r.left.iter().map(|l| l.pid).collect());
    let want_left = sorted(vec![
        reaper.id() as i32,
        marked.id() as i32,
        own_parent.id() as i32,
    ]);
    assert_eq!(left, want_left, "{r:?}");
    assert!(
        alive_after.len() == 6,
        "a process outside the job was killed: {r:?}"
    );
}

/// AB-195: a process that exits between a scan's read and the signal's
/// re-read is not signalled, so the loop can end with it in the last scan.
/// The sweep must not report it as left running. Each round spawns 24
/// sleepers that end by themselves after a staggered delay of 0 to 375 ms,
/// while the sweep runs; `left` must be empty every round. The race is
/// timing: the old code failed this in some runs under
/// `taskpolicy -c background`, not in every run.
#[test]
fn a_process_that_exits_after_the_last_scan_is_not_reported_left_running() {
    use autobahn_client::procs::sweep_job_processes;
    let id = scan_test_id(1);
    let id = id.as_str();
    let tmp = tempfile::tempdir().unwrap();
    let mine = tmp.path().join("worktree");
    std::fs::create_dir_all(&mine).unwrap();
    let argv = sleeper_argv();
    for round in 0..25 {
        let mut children = Vec::new();
        for i in 0..24 {
            let mut c = Command::new(&argv[0]);
            c.args(&argv[1..])
                .current_dir(&mine)
                .env("AUTOBAHN_WORKER", id)
                .env(
                    "AUTOBAHN_TEST_EXIT_AFTER_MS",
                    ((round * 24 + i) % 16 * 25).to_string(),
                )
                .env("HYGIENE_SKIP", "1");
            children.push(c.spawn().unwrap());
        }
        // No worker start time: every sleeper's environment is readable, so
        // rule 1 alone takes each of them.
        let r = sweep_job_processes(id, &mine, None, &[], Some(&mine)).unwrap();
        assert!(
            r.left.is_empty(),
            "round {round}: left reported {:?}",
            r.left.iter().map(|l| l.pid).collect::<Vec<_>>()
        );
        let spawned: Vec<i32> = children.iter().map(|c| c.id() as i32).collect();
        for l in &r.killed {
            assert!(spawned.contains(&l.pid), "round {round}: killed {l}");
        }
        for mut c in children {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// AB-195, the other half: a process that survives is still reported as left
/// running. One sleeper is signalled but the signal is not sent
/// (`skip_kill_for_test`), so it is in both `killed` and `left`; one is
/// outside the scope, so it is only in `left`; one is killed and only in
/// `killed`.
#[cfg(debug_assertions)]
#[test]
fn a_process_that_survives_the_kill_is_reported_left_running() {
    use autobahn_client::procs::{skip_kill_for_test, sweep_job_processes};
    let id = scan_test_id(2);
    let id = id.as_str();
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let mine = t.join("worktree");
    std::fs::create_dir_all(&mine).unwrap();
    let argv = sleeper_argv();
    let spawn = |cwd: &Path| {
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..])
            .current_dir(cwd)
            .env("AUTOBAHN_WORKER", id)
            // Outlives the sweep: the survivor keeps it going for all 50
            // rounds, each a scan of the whole process table, which passes
            // the usual 60 s on a loaded machine (AB-3757).
            .env("AUTOBAHN_TEST_EXIT_AFTER_MS", "300000")
            .env("HYGIENE_SKIP", "1");
        c.spawn().unwrap()
    };
    let mut dies = spawn(&mine);
    let mut survives = spawn(&mine);
    let mut outside = spawn(t);
    let pid = |c: &std::process::Child| c.id() as i32;
    skip_kill_for_test(pid(&survives));
    let r = sweep_job_processes(id, &mine, None, &[], Some(&mine));
    let (d, sv, o) = (pid(&dies), pid(&survives), pid(&outside));
    let running: Vec<(u32, bool)> = [&survives, &outside]
        .iter()
        .map(|c| (c.id(), alive(pid(c))))
        .collect();
    // End them all, and reap them, so a failure leaves nothing behind.
    for c in [&mut dies, &mut survives, &mut outside] {
        let _ = c.kill();
        let _ = c.wait();
    }
    let r = r.unwrap();
    let sorted = |mut v: Vec<i32>| {
        v.sort_unstable();
        v
    };
    let killed = sorted(r.killed.iter().map(|l| l.pid).collect());
    let left = sorted(r.left.iter().map(|l| l.pid).collect());
    assert_eq!(killed, sorted(vec![d, sv]), "{r:?}");
    assert_eq!(left, sorted(vec![sv, o]), "{r:?}");
    // The ones left running really are.
    for (p, up) in running {
        assert!(up, "pid {p} is not running");
    }
}

/// `signal_process` returns false when `kill` fails. An invalid signal
/// number makes it fail with EINVAL and sends nothing.
#[test]
fn signal_process_reports_a_failed_kill() {
    use autobahn_client::procs::{ProcRead, Scope, signal_process, start_time};
    let me = std::process::id() as i32;
    let ProcRead::Found(start) = start_time(me) else {
        panic!("no start time for this process");
    };
    let scope = Scope::new(None).unwrap();
    assert!(signal_process(me, &start, 0, &scope));
    assert!(!signal_process(me, &start, 10_000, &scope));
}

/// AB-186: an unmarked `/bin/bash` in the job's worktree, with a
/// `/bin/sleep` child, whose nearest ancestor with a readable environment
/// has no `AUTOBAHN_WORKER` entry, is not the job's. That is a shell the
/// lead's `claude` or an editor opened in the worktree. Both run with an
/// empty environment (`env -i`; on macOS a platform binary's cannot be read
/// either), started after the worker and have no terminal, so only the
/// ancestor condition keeps them out. With `outer_bash`, the readable
/// ancestor is itself under an unmarked `/bin/bash` with an empty
/// environment. The readable ancestor is orphaned, so on macOS the walk past
/// it reaches pid 1 without meeting a marked process (the dispatcher that
/// runs these tests may be marked). The control, an orphaned `/bin/sleep`
/// in the worktree whose parent was the job's, is taken. Scan only: nothing
/// is signalled except by recorded pid.
fn scan_skips_a_shell_under_an_unmarked_process(outer_bash: bool) {
    use autobahn_client::procs::{ProcRead, scan_job_processes, start_time};
    // Each case its own id, so the other's marked processes are not this
    // one's.
    let id = scan_test_id(if outer_bash { 4 } else { 3 });
    let id = id.as_str();
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let job = t.join("jobs").join(id);
    let mine = job.join("worktree");
    std::fs::create_dir_all(&mine).unwrap();
    let q = |p: &Path| format!("'{}'", p.display());
    let ProcRead::Found(worker_start) = start_time(std::process::id() as i32) else {
        panic!("no start time")
    };
    // The control: the job's marked sleeper starts `/bin/sleep` in the
    // worktree and its `sh` exits, so it is orphaned (to pid 1 on macOS, to
    // the marked sleeper on Linux).
    let control_sh = t.join("control.sh");
    std::fs::write(
        &control_sh,
        format!(
            "cd {mine}; env -i /bin/sleep 60 & echo $! > {t}/control.pid\n",
            mine = q(&mine),
            t = q(t)
        ),
    )
    .unwrap();
    let argv = sleeper_argv();
    let mut reaper = Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(t)
        .env("AUTOBAHN_WORKER", id)
        .env("AUTOBAHN_TEST_SLEEP", "1")
        .env("AUTOBAHN_TEST_SETSID", "1")
        .env("AUTOBAHN_TEST_SUBREAPER", "1")
        .env("AUTOBAHN_TEST_CHILD_SH", &control_sh)
        .env("HYGIENE_SKIP", "1")
        .spawn()
        .unwrap();
    // The shell in the worktree: `/bin/bash` with an empty environment and
    // a `/bin/sleep` child.
    let leaf = t.join("leaf.sh");
    std::fs::write(
        &leaf,
        format!(
            "cd {mine}; echo $$ > {t}/bash.pid\n\
             exec env -i /bin/bash -c '/bin/sleep 60 & echo $! > \"$1\"; wait' bash {t}/sleep.pid\n",
            mine = q(&mine),
            t = q(t)
        ),
    )
    .unwrap();
    // The readable, unmarked process above it: this binary as a sleeper,
    // whose child runs `leaf.sh`.
    let readable = format!(
        "cd {t}; AUTOBAHN_TEST_CHILD_SH={leaf} {sleeper} & echo $! > {t}/readable.pid\n",
        t = q(t),
        leaf = q(&leaf),
        sleeper = sleeper_sh(),
    );
    let launch = t.join("launch.sh");
    if outer_bash {
        let outer = t.join("outer.sh");
        let tmpdir = std::env::var("TMPDIR").unwrap();
        std::fs::write(
            &outer,
            format!(
                "export TMPDIR={tmpdir}\n{readable}wait\n",
                tmpdir = q(Path::new(&tmpdir))
            ),
        )
        .unwrap();
        std::fs::write(
            &launch,
            format!(
                "cd {t}; env -i /bin/bash {outer} & echo $! > {t}/outer.pid\n",
                t = q(t),
                outer = q(&outer)
            ),
        )
        .unwrap();
    } else {
        std::fs::write(&launch, readable).unwrap();
    }
    // `sh launch.sh` exits at once, so the readable process (or the outer
    // `/bin/bash`) is orphaned. Run it in a new session so its children do not
    // inherit a controlling terminal from the test runner (e.g. under a PTY);
    // only the ancestor condition should keep `bash` and `sleep` out.
    let mut launch_cmd = Command::new("/bin/sh");
    launch_cmd.arg(&launch);
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        use std::os::unix::process::CommandExt;
        launch_cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    assert!(launch_cmd.status().unwrap().success());
    let readable_pid = read_pid(&t.join("readable.pid"));
    let outer_pid = outer_bash.then(|| read_pid(&t.join("outer.pid")));
    let bash = read_pid(&t.join("bash.pid"));
    let sleep = read_pid(&t.join("sleep.pid"));
    let control = read_pid(&t.join("control.pid"));
    // Let the `exec`s and the launching shells finish.
    std::thread::sleep(Duration::from_millis(500));

    let scan = scan_job_processes(id, &job, Some(&worker_start));
    for p in [sleep, bash, readable_pid, control]
        .into_iter()
        .chain(outer_pid)
    {
        kill(p, libc::SIGKILL);
    }
    let _ = reaper.kill();
    let _ = reaper.wait();

    let scan = scan.unwrap();
    let jobs: Vec<i32> = scan.jobs.iter().map(|(p, _)| *p).collect();
    assert!(
        jobs.contains(&control),
        "the control was not taken: {scan:?}"
    );
    for p in [bash, sleep, readable_pid].into_iter().chain(outer_pid) {
        assert!(
            !jobs.contains(&p),
            "pid {p} outside the job was taken: {scan:?}"
        );
    }
    let in_dir: Vec<i32> = scan.in_dir.iter().map(|l| l.pid).collect();
    for p in [bash, sleep] {
        assert!(
            in_dir.contains(&p),
            "pid {p} in the worktree was not reported: {scan:?}"
        );
    }
}

#[test]
fn the_job_end_scan_skips_a_shell_under_an_unmarked_readable_process() {
    scan_skips_a_shell_under_an_unmarked_process(false);
}

#[test]
fn the_job_end_scan_skips_a_shell_under_an_unmarked_process_under_a_shell() {
    scan_skips_a_shell_under_an_unmarked_process(true);
}

/// AB-186: a process with a controlling terminal is not the job's by the
/// second rule. The job's marked sleeper, in the job's worktree, starts two
/// `/bin/sleep`s there with an empty environment: one in a session whose
/// controlling terminal is a pty (an interactive shell's, as far as the scan
/// can tell), and the control, with none. Both started after the worker and
/// have a marked parent, so only the terminal tells them apart. Scan only:
/// nothing is signalled except by recorded pid.
#[test]
fn the_job_end_scan_skips_a_process_with_a_terminal() {
    use autobahn_client::procs::{ProcRead, scan_job_processes, start_time};
    let id = scan_test_id(5);
    let id = id.as_str();
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let job = t.join("jobs").join(id);
    let mine = job.join("worktree");
    std::fs::create_dir_all(&mine).unwrap();
    let ProcRead::Found(worker_start) = start_time(std::process::id() as i32) else {
        panic!("no start time")
    };
    let control_sh = t.join("control.sh");
    std::fs::write(
        &control_sh,
        format!(
            "echo $$ > '{}'; exec env -i /bin/sleep 60\n",
            t.join("control.pid").display()
        ),
    )
    .unwrap();
    let argv = sleeper_argv();
    let mut parent = Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(&mine)
        .env("AUTOBAHN_WORKER", id)
        .env("AUTOBAHN_TEST_SLEEP", "1")
        // New session so `parent` and `control.sh` have no controlling
        // terminal even when the test runner itself runs under a PTY (AB-544).
        .env("AUTOBAHN_TEST_SETSID", "1")
        .env("AUTOBAHN_TEST_PTY_CHILD", t.join("tty.pid"))
        .env("AUTOBAHN_TEST_CHILD_SH", &control_sh)
        .env("HYGIENE_SKIP", "1")
        .spawn()
        .unwrap();
    let tty = read_pid(&t.join("tty.pid"));
    let control = read_pid(&t.join("control.pid"));
    std::thread::sleep(Duration::from_millis(300));

    let scan = scan_job_processes(id, &job, Some(&worker_start));
    for p in [tty, control] {
        kill(p, libc::SIGKILL);
    }
    let _ = parent.kill();
    let _ = parent.wait();

    let scan = scan.unwrap();
    let jobs: Vec<i32> = scan.jobs.iter().map(|(p, _)| *p).collect();
    assert!(
        jobs.contains(&control),
        "the control was not taken: {scan:?}"
    );
    assert!(
        !jobs.contains(&tty),
        "the process with a terminal was taken: {scan:?}"
    );
    let in_dir: Vec<i32> = scan.in_dir.iter().map(|l| l.pid).collect();
    assert!(
        in_dir.contains(&tty),
        "the process with a terminal was not reported: {scan:?}"
    );
}

/// AB-186: a tool call the worker runs in a session of its own (as Claude
/// Code runs one) starts a `/bin/sh` script from a shell function,
/// `push_env cmd &`, then kills `$!`, the subshell, so the script is
/// orphaned mid-job (as brayniac/infra's `anvil-resident-test` did). On
/// macOS its environment cannot be read, so the second rule of
/// `sweep_job_processes` matches it. The worker also starts a sleeper that
/// moves to a session of its own and whose parent exits; the marker matches
/// it. Neither is in the
/// worker's group or a descendant of it when the worker exits. The job's
/// end kills both and names them in the job's warnings. A process outside
/// the job, with its working directory in the job's worktree, survives and
/// is named as left running, and gc's rule 3 keeps the job directory for it.
#[tokio::test]
async fn the_job_end_kills_what_the_worker_orphaned() {
    let s = setup().await;
    // The tool call: as brayniac/infra's `anvil-resident-test`, a shell
    // function run with `&`, whose subshell is then killed, so the script it
    // started (`/bin/sh`, a platform binary on macOS) is orphaned.
    let tool_call = script(
        &s,
        "tool-call.sh",
        r#"
printf 'while :; do sleep "$INTERVAL"; done\n' > token-push
push_env() { "$@" & echo $! > "$AUTOBAHN_JOB_DIR/orphan.pid"; wait; }
INTERVAL=0.1; export INTERVAL
push_env /bin/sh "$PWD/token-push" > /dev/null 2>&1 &
pid=$!
while [ ! -s "$AUTOBAHN_JOB_DIR/orphan.pid" ]; do sleep 0.05; done
kill "$pid"; wait "$pid"
echo "$$" > "$AUTOBAHN_JOB_DIR/tool-call.pid"
"#,
    );
    // Claude Code runs a Bash tool call in a session of its own.
    let body = r#"
AUTOBAHN_TEST_SETSID=1 AUTOBAHN_TEST_EXEC_SH='TOOL_CALL' SLEEPER
( AUTOBAHN_TEST_SETSID=1 SLEEPER & echo $! > "$AUTOBAHN_JOB_DIR/session.pid" )
touch "$AUTOBAHN_JOB_DIR/started"
while [ ! -f "$AUTOBAHN_JOB_DIR/go" ]; do sleep 0.1; done
printf '## Goal\nx\n## Done\norphans\n' > "$AUTOBAHN_HANDOFF_PATH"
"#
    .replace("TOOL_CALL", &tool_call.display().to_string())
    .replace("SLEEPER", &sleeper_sh());
    let mut d = D::new(worker(&script(&s, "orphans.sh", &body)));
    // The sweep signals nothing outside this test's directory, whatever its
    // rules match.
    d.hooks.sweep_scope = Some(s.tmp.path().to_path_buf());
    let d = d.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let dir = job_dir(&s, &job.id);
    wait_file(&dir.join("started"), 30).await;
    let orphan = read_pid(&dir.join("orphan.pid"));
    let session = read_pid(&dir.join("session.pid"));
    let tool_call_pid = read_pid(&dir.join("tool-call.pid"));
    let worker_pgid = state(&s, &job.id)["worker"]["pid"].as_i64().unwrap() as i32;
    // Before the job ends: both are alive, outside the worker's group, and
    // their parents are not in it (the subshell that started the orphan
    // was killed; the session leader's parent exited).
    let ps = |pid: i32| -> (i32, i32) {
        let out = Command::new("ps")
            .args(["-o", "ppid=,pgid=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let t = String::from_utf8_lossy(&out.stdout).to_string();
        let v: Vec<i32> = t.split_whitespace().map(|x| x.parse().unwrap()).collect();
        assert_eq!(v.len(), 2, "ps for {pid}: {t:?}");
        (v[0], v[1])
    };
    let members = autobahn_client::procs::group_members(worker_pgid).unwrap();
    for pid in [orphan, session] {
        assert!(alive(pid), "{pid} is not running");
        let (ppid, pgid) = ps(pid);
        assert_ne!(pgid, worker_pgid, "{pid} is in the worker's group");
        assert!(
            !members.contains(&ppid),
            "{pid}'s parent {ppid} is in the worker's group"
        );
    }
    assert_eq!(
        ps(orphan).1,
        tool_call_pid,
        "the orphan is in the tool call's group"
    );
    // Someone else's process in the job's worktree, without the marker.
    let mut outsider = Command::new("/bin/sh")
        .arg("-c")
        .arg(sleeper_exec_sh())
        .current_dir(dir.join("worktree"))
        .env_remove("AUTOBAHN_WORKER")
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(dir.join("go"), "").unwrap();
    let j = wait_done(&d, &job.id, 60).await;
    let survived: Vec<i32> = [orphan, session]
        .into_iter()
        .filter(|p| alive(*p))
        .collect();
    for p in &survived {
        kill(*p, libc::SIGKILL);
    }
    assert!(
        survived.is_empty(),
        "still running after the job: {survived:?}"
    );
    let warned = j.warnings.join("\n");
    let killed = j
        .warnings
        .iter()
        .find(|w| w.contains("process(es) running outside its process group; killed:"))
        .unwrap_or_else(|| panic!("no warning names the killed processes: {warned}"));
    for pid in [orphan, session] {
        assert!(
            killed.contains(&format!("pid {pid} ")),
            "{pid} not named: {killed}"
        );
    }
    assert!(
        alive(outsider.id() as i32),
        "the outside process was killed"
    );
    let left = j
        .warnings
        .iter()
        .find(|w| w.contains("were left running:"))
        .unwrap_or_else(|| panic!("no warning names the outside process: {warned}"));
    assert!(left.contains(&format!("pid {} ", outsider.id())), "{left}");
    // Rule 3 keeps the directory while the outside process is in it, and
    // only for that reason: without it, the same sweep removes it.
    let later = ended_ms(&s, &job.id) + 30 * DAY_MS;
    // Repeated while the supervisor, which wrote `done` before exiting,
    // still holds its lock.
    let r = sweep_now_unlocked(&s, &gc_options(later)).await;
    let item = r
        .items
        .iter()
        .find(|i| i.job == job.id)
        .unwrap_or_else(|| panic!("{r:?}"));
    assert!(item.reason.starts_with("in use"), "{item:?}");
    let _ = outsider.kill();
    let _ = outsider.wait();
    let r = sweep(&s, &gc_options(later)).await;
    assert!(r.removed().any(|i| i.job == job.id), "{r:?}");
}

/// Row 39: the owner-group kill takes only marked members of a group that
/// outlived its leader.
#[test]
fn the_owner_group_kill_takes_only_marked_members() {
    use autobahn_client::procs::{ProcRead, kill_owner_group, start_time};
    use std::os::unix::process::CommandExt;
    let id = "6b0dd479-2-0-0badcafe";
    let dir = tempfile::tempdir().unwrap();
    let pids = dir.path().join("pids");
    let sl = sleeper_sh();
    let mut leader = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!(
            "AUTOBAHN_SUPERVISOR={id} {sl} & echo $! > {p}.a; {sl} & echo $! > {p}.b; sleep 0.5",
            p = pids.display()
        ))
        .env_remove("AUTOBAHN_SUPERVISOR")
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = leader.id() as i32;
    std::thread::sleep(Duration::from_millis(100));
    let ProcRead::Found(start) = start_time(pgid) else {
        panic!("no start time")
    };
    let _ = leader.wait();
    std::thread::sleep(Duration::from_millis(300));
    let a = read_pid(&dir.path().join("pids.a"));
    let b = read_pid(&dir.path().join("pids.b"));
    let r = kill_owner_group(pgid, Some(&start), id);
    assert!(r.matched);
    assert!(wait_gone_blocking(a, 2), "the marked child survived");
    assert!(alive(b), "the unmarked child was killed");
    kill(b, libc::SIGKILL);
}

fn wait_gone_blocking(pid: i32, secs: u64) -> bool {
    let t = std::time::Instant::now();
    while t.elapsed() < Duration::from_secs(secs) {
        if gone(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// A job whose supervisor was SIGKILLed while its gated worker waited, and
/// whose worker then wrote its handoff and exited, with nobody recovering
/// it yet.
async fn finished_without_owner(s: &Setup, d: &Arc<Dispatcher>) -> autobahn_client::dispatch::Job {
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(s, &job.id).await;
    let wp = worker_pid(s, &job.id);
    std::fs::write(job_dir(s, &job.id).join("go"), "").unwrap();
    assert!(wait_gone(wp, 10).await, "the worker did not exit");
    assert!(job.worktree.join(".autobahn-handoff.md").is_file());
    job
}

/// Expire every lease and run the server's sweeper.
async fn sweep_leases(s: &Setup) {
    expire_leases(s).await;
    s.svc.sweep_expired_leases().await.unwrap();
}

/// S10 (acceptance; stage-1 row 42): a late recovery re-claims a swept
/// lease when nothing else touched the task, and finishes the job.
#[tokio::test]
async fn a_late_recovery_reclaims_a_swept_lease() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = finished_without_owner(&s, &d).await;
    sweep_leases(&s).await;
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&job.id).await.unwrap();
    let j = wait_done(&d2, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("supervisor_lost"), "{j:?}");
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review", "{t}");
    let tip = remote_tip(&s, "task/web-1");
    assert_eq!(
        git(&s.remote, &["show", &format!("{tip}:work.txt")]),
        "work"
    );
    let after = after_claim(&t, &job.id);
    let swept = after
        .iter()
        .position(|e| e["kind"] == "lease_expired")
        .expect("the sweep");
    assert!(
        after[swept..].iter().any(|e| e["kind"] == "task_claimed"
            && e["actor"] == "alice/pi-local"
            && e["data"]["agent"]["session_id"] == job.id.as_str()),
        "{after:?}"
    );
}

/// S11 (acceptance; finding 2): after the sweep another actor edits the
/// task's body. Recovery pushes to the side branch and writes a handoff
/// naming it; the task branch is unchanged and the task stays `ready`.
#[tokio::test]
async fn a_late_recovery_after_a_body_edit_uses_the_side_branch() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = finished_without_owner(&s, &d).await;
    sweep_leases(&s).await;
    edit_body(&s).await;
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&job.id).await.unwrap();
    let j = wait_done(&d2, &job.id, 60).await;
    assert_side_branch_handoff(&s, &job, &j).await;
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "ready", "{t}");
    assert!(t["task"]["lease_holder"].is_null(), "{t}");
}

/// Another actor (the admin) rewrites WEB-1's body, with no state.
async fn edit_body(s: &Setup) {
    s.svc
        .update_task(
            &s.admin,
            "WEB-1",
            autobahn_server::service::TaskPatch {
                body: Some("Do it differently.".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

/// The side branch `task/web-1-<id>` has the work, the task branch does
/// not exist on the remote, the newest handoff is the worker actor's and
/// names the side branch with `code` on it, and the job's error names it.
async fn assert_side_branch_handoff(
    s: &Setup,
    job: &autobahn_client::dispatch::Job,
    j: &autobahn_client::dispatch::Job,
) {
    let side = format!("task/web-1-{}", job.id);
    let tip = remote_tip(s, &side);
    assert_eq!(
        git(&s.remote, &["show", &format!("{tip}:work.txt")]),
        "work"
    );
    assert!(
        !branch_on_remote(s, "task/web-1"),
        "the task branch moved: {}",
        remote_branches(s)
    );
    let err = j.error.clone().unwrap_or_default();
    assert!(err.contains(&side), "{err}");
    let t = task(s, "WEB-1").await;
    let h = &t["latest_handoff"];
    assert_eq!(h["author"], "alice/pi-local", "{h}");
    assert!(h["body"].as_str().unwrap().contains(&side), "{h}");
    assert_eq!(h["code"]["commit"], tip.as_str(), "{h}");
}

fn branch_on_remote(s: &Setup, branch: &str) -> bool {
    hygiene::git_command(
        &s.remote,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .status()
    .unwrap()
    .success()
}

/// Row 48: the intermediate exits before reading the byte.
#[tokio::test]
async fn an_intermediate_that_exits_early_does_not_release_a_live_job() {
    let s = setup().await;
    let mut b = D::new(gated(&s));
    b.hooks.intermediate_exit_early = true;
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    assert_eq!(job.phase.as_deref(), Some("running"));
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    let j = wait_done(&d, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
}

/// A dead job dispatched as WEB-1 is found by a dispatch of SITE-1 after WEB
/// is renamed to SITE, with no lease left for step 4 to refuse on: step 3
/// resolves the job's recorded ref and starts its recovery.
#[tokio::test]
async fn a_job_under_a_former_key_is_found_by_the_task_scan() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor_and_finish(&s, &job.id).await;
    s.svc.rename_project("WEB", "SITE", true).await.unwrap();
    expire_leases(&s).await;
    s.svc.sweep_expired_leases().await.unwrap();
    let d2 = D::new(gated(&s)).build(&s);
    let err = d2
        .dispatch("SITE-1", "pi-local", &s.repo)
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains(&format!("job {} on SITE-1 is being recovered", job.id)),
        "{err:#}"
    );
    let j = wait_done(&d2, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("supervisor_lost"), "{j:?}");
}

/// The same after WEB is merged into another project, where the task's
/// number changes with its key.
#[tokio::test]
async fn a_job_under_a_merged_key_is_found_by_the_task_scan() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor_and_finish(&s, &job.id).await;
    expire_leases(&s).await;
    s.svc.sweep_expired_leases().await.unwrap();
    let web = s.svc.get_project(&s.admin, "WEB").await.unwrap();
    s.svc
        .create_project(
            &s.admin,
            &web.customer,
            "SITE",
            "Site",
            "",
            web.repo.as_deref(),
        )
        .await
        .unwrap();
    s.svc
        .create_task(
            &s.admin,
            autobahn_server::service::NewTask {
                project: "SITE".into(),
                title: "first".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    s.svc
        .merge_project("WEB", "SITE", &Default::default())
        .await
        .unwrap();
    let d2 = D::new(gated(&s)).build(&s);
    let err = d2
        .dispatch("SITE-2", "pi-local", &s.repo)
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains(&format!("job {} on SITE-2 is being recovered", job.id)),
        "{err:#}"
    );
    let j = wait_done(&d2, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("supervisor_lost"), "{j:?}");
}

/// Row 51, under stage 2: a live supervisor whose lease was swept re-claims
/// the task (S4 at its next renewal, or S2 before the push) and finishes
/// the job as if the lease had never lapsed.
#[tokio::test]
async fn a_swept_live_supervisor_reclaims_and_finishes() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    sweep_leases(&s).await;
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    let j = wait_done(&d, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    let after = after_claim(&t, &job.id);
    let swept = after
        .iter()
        .position(|e| e["kind"] == "lease_expired")
        .expect("no lease_expired event");
    assert!(
        after[swept..].iter().any(|e| e["kind"] == "task_claimed"),
        "no re-claim after the sweep: {after:?}"
    );
    let h = &t["latest_handoff"];
    assert_eq!(h["author"], "alice/pi-local");
    assert_eq!(
        h["code"]["commit"].as_str(),
        Some(remote_tip(&s, "task/web-1").as_str())
    );
    assert!(h["body"].as_str().unwrap().contains("UNPRINTED-LINE"));
}

/// Row 52: a lost release response does not overwrite the handoff.
#[tokio::test]
async fn a_lost_release_response_does_not_overwrite_the_handoff() {
    let s = setup().await;
    let mut b = D::new(quick(&s));
    b.hooks.release_response_lost = true;
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let j = wait_done(&d, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("failed"), "{j:?}");
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    let n = after_claim(&t, &job.id)
        .iter()
        .filter(|e| e["kind"] == "handoff_written")
        .count();
    assert_eq!(n, 1);
    assert_eq!(
        t["latest_handoff"]["code"]["commit"].as_str(),
        Some(remote_tip(&s, "task/web-1").as_str())
    );
    assert_eq!(state(&s, &job.id)["handoff_written"], false);
}

/// Row 58: a push error after the remote took the commit.
#[tokio::test]
async fn a_push_error_after_the_remote_took_the_commit_records_it() {
    let s = setup().await;
    let mut b = D::new(quick(&s));
    b.hooks.push_error_after_push = true;
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let j = wait_done(&d, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("failed"), "{j:?}");
    let tip = remote_tip(&s, "task/web-1");
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "ready");
    assert_eq!(
        t["latest_handoff"]["code"]["commit"].as_str(),
        Some(tip.as_str())
    );
    assert!(
        t["latest_handoff"]["body"]
            .as_str()
            .unwrap()
            .contains("UNPRINTED-LINE")
    );
    assert_eq!(
        j.code.as_ref().map(|c| c.commit.as_str()),
        Some(tip.as_str())
    );
}

/// Row 59: a fallback release with no response is retried.
#[tokio::test]
async fn a_fallback_release_with_no_response_is_retried() {
    let s = setup().await;
    let mut b = D::new(quick(&s));
    b.hooks.push_error_after_push = true;
    b.hooks.fallback_release_no_response = true;
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_done(&d, &job.id, 60).await;
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "ready");
    assert_eq!(
        t["latest_handoff"]["code"]["commit"].as_str(),
        Some(remote_tip(&s, "task/web-1").as_str())
    );
    assert_eq!(state(&s, &job.id)["released"], true);
}

/// Move WEB-1 to `state` before a job is dispatched from it.
async fn put_task_in(s: &Setup, state: TaskState) {
    s.svc
        .update_task(
            &s.admin,
            "WEB-1",
            autobahn_server::service::TaskPatch {
                state: Some(state),
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

/// A gated worker that writes its handoff and then exits 3.
fn failing_gated(s: &Setup) -> WorkerConfig {
    worker(&script(
        s,
        "gated-fail.sh",
        &format!("{}\nexit 3", gated_script()),
    ))
}

/// AB-85: the fallback release after a push error releases a failed job
/// into the state it was dispatched from.
#[tokio::test]
async fn the_fallback_release_after_a_push_error_uses_the_dispatched_from_state() {
    let s = setup().await;
    put_task_in(&s, TaskState::Review).await;
    let w = worker(&script(&s, "bad.sh", "echo boom\nexit 3"));
    let mut b = D::new(w);
    b.hooks.push_error_after_push = true;
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_done(&d, &job.id, 60).await;
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    assert_eq!(state(&s, &job.id)["released"], true);
}

/// AB-85: the kept fallback release (no response) keeps the same state.
#[tokio::test]
async fn the_retried_fallback_release_uses_the_dispatched_from_state() {
    let s = setup().await;
    put_task_in(&s, TaskState::Review).await;
    let w = worker(&script(&s, "bad.sh", "echo boom\nexit 3"));
    let mut b = D::new(w);
    b.hooks.push_error_after_push = true;
    b.hooks.fallback_release_no_response = true;
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_done(&d, &job.id, 60).await;
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
    assert_eq!(state(&s, &job.id)["released"], true);
}

/// AB-85: a failed job whose release is kept for an unreachable server
/// records the state it was dispatched from.
#[tokio::test]
async fn a_kept_release_of_a_failed_job_records_the_dispatched_from_state() {
    let mut s = setup().await;
    let proxy = behind_proxy(&mut s).await;
    put_task_in(&s, TaskState::Review).await;
    let id = job_with_a_kept_release_by(&s, &proxy, failing_gated(&s)).await;
    let pending: Value =
        serde_json::from_slice(&std::fs::read(ctl(&s, &id).join("release.pending.json")).unwrap())
            .unwrap();
    assert_eq!(pending["state"], "review", "{pending}");
    // The handoff is not the worker's, so the attempt keeps its failure and
    // gets no handoff_id when the release is completed (AB-97).
    assert_eq!(pending["workers_handoff"], false, "{pending}");
    proxy.restart().await;
    let d = D::new(failing_gated(&s)).build(&s);
    assert_eq!(d.resume_pending_releases().await.len(), 1);
    assert_eq!(d.resume_pending_attempts().await.len(), 1);
    let a = attempts(&s, "WEB-1").await;
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].handoff_id, None);
    assert_eq!(
        a[0].outcome,
        autobahn_server::model::AttemptOutcome::Failed,
        "{:?}",
        a[0].error
    );
}

/// AB-85: the `Finishing` recovery release of a failed job goes into the
/// state it was dispatched from.
#[tokio::test]
async fn recovery_after_a_finish_error_releases_a_failed_job_into_the_dispatched_from_state() {
    let s = setup().await;
    put_task_in(&s, TaskState::Review).await;
    let w = worker(&script(&s, "bad.sh", "echo boom\nexit 3"));
    let mut b = D::new(w);
    b.hooks.push_error_after_push = true;
    b.hooks.exit_after = Some("after_finish_error".into());
    let d = b.build(&s);
    let id = match d.dispatch("WEB-1", "pi-local", &s.repo).await {
        Ok(j) => j.id,
        Err(_) => only_job(&s),
    };
    let j = wait_done(&d, &id, 60).await;
    assert_eq!(j.end.as_deref(), Some("failed"), "{j:?}");
    assert!(
        j.warnings
            .iter()
            .any(|w| w.contains("recovery released the task into review")),
        "{:?}",
        j.warnings
    );
    assert!(ctl(&s, &id).join("hook-exited-after_finish_error").exists());
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
}

/// Row 61: recovery finds a push the dead supervisor made.
#[tokio::test]
async fn recovery_finds_a_push_the_dead_supervisor_made() {
    let s = setup().await;
    let mut b = D::new(quick(&s));
    b.hooks.exit_after = Some("after_push".into());
    let d = b.build(&s);
    let id = match d.dispatch("WEB-1", "pi-local", &s.repo).await {
        Ok(j) => j.id,
        Err(_) => only_job(&s),
    };
    let j = wait_done(&d, &id, 60).await;
    // Stage 2: recovery runs `finish` from the recorded `finish_input`, so
    // the job keeps its real outcome, with a warning (S14 question 2).
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    assert!(
        j.warnings.iter().any(|w| w.contains("recovery ran finish")),
        "{j:?}"
    );
    assert_eq!(
        j.code.as_ref().map(|c| c.commit.clone()),
        Some(remote_tip(&s, "task/web-1"))
    );
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    assert_eq!(t["latest_handoff"]["author"], "alice/pi-local");
    assert_eq!(
        t["latest_handoff"]["code"]["commit"].as_str(),
        Some(remote_tip(&s, "task/web-1").as_str())
    );
}

// ---------------------------------------------------------------------------
// Rows 10-11, 24-25, 32, 37-38, 40, 44-45, 47, 50, 54-57.

/// The id of the one job in this setup's state directory.
fn only_job(s: &Setup) -> String {
    let ids: Vec<String> = std::fs::read_dir(s.tmp.path().join("state/supervisors"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| !n.starts_with('.'))
        .collect();
    assert_eq!(ids.len(), 1, "{ids:?}");
    ids[0].clone()
}

fn worker_pid(s: &Setup, id: &str) -> i32 {
    state(s, id)["worker"]["pid"].as_i64().unwrap() as i32
}

fn branch_exists(s: &Setup, branch: &str) -> bool {
    !git(&s.repo, &["branch", "--list", branch]).is_empty()
}

fn remote_branches(s: &Setup) -> String {
    git(&s.remote, &["branch", "--list"])
}

/// Move a task to `backlog`, so a release into its prior state can be told
/// apart from a release into `ready`.
async fn to_backlog(s: &Setup, t: &str) {
    s.svc
        .update_task(
            &s.admin,
            t,
            autobahn_server::service::TaskPatch {
                state: Some(TaskState::Backlog),
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

/// S2 (stage-1 row 10): a finder starts recovery and returns without
/// waiting for it, here paused before its watch.
#[tokio::test]
async fn the_finder_does_not_wait_for_recovery() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let p = s.tmp.path().join("pause");
    let mut b = D::new(gated(&s));
    b.hooks.pause = Some(("before_watch".into(), p.clone()));
    let d2 = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(&s, &job.id).await;
    let wp = worker_pid(&s, &job.id);
    // With a timeout, so a finder that waited for the paused recovery fails
    // here instead of waiting for the pause path forever.
    let j = tokio::time::timeout(Duration::from_secs(1), d2.job(&job.id))
        .await
        .expect("job_status waited for the recovery")
        .unwrap();
    assert_eq!(j.phase.as_deref(), Some("recovering"));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(alive(wp));
    std::fs::write(&p, "").unwrap();
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    let j = wait_done(&d2, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("supervisor_lost"));
}

/// The gated worker under a 4 s cap, its supervisor SIGKILLed after 1 s.
async fn capped_job_without_owner(s: &Setup) -> autobahn_client::dispatch::Job {
    let mut b = D::new(gated(s));
    b.hooks.timeout_ms = Some(4000);
    let d = b.build(s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(s, &job.id).await;
    job
}

/// S5: recovery stops a watched worker at the cap the supervisor recorded.
#[tokio::test]
async fn recovery_stops_a_watched_worker_at_its_cap() {
    let s = setup().await;
    let job = capped_job_without_owner(&s).await;
    let wp = worker_pid(&s, &job.id);
    let child = read_pid(&job_dir(&s, &job.id).join("child.pid"));
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&job.id).await.unwrap();
    let j = wait_done(&d2, &job.id, 30).await;
    assert_eq!(j.end.as_deref(), Some("timed_out"), "{j:?}");
    assert!(wait_gone(wp, 2).await, "the worker survived");
    assert!(wait_gone(child, 2).await, "the worker's child survived");
    assert_eq!(state(&s, &job.id)["kill_reason"], "timed_out");
}

/// S9 (stage-1 row 11): `kill_reason` is written before the first signal,
/// so a recovery that dies right after it leaves the reason.
#[tokio::test]
async fn a_recovery_dead_after_its_first_signal_leaves_the_kill_reason() {
    let s = setup().await;
    let job = capped_job_without_owner(&s).await;
    let wp = worker_pid(&s, &job.id);
    let mut b = D::new(gated(&s));
    b.hooks.exit_after = Some("after_first_signal".into());
    let d2 = b.build(&s);
    d2.job(&job.id).await.unwrap();
    wait_file(&ctl(&s, &job.id).join("hook-exited-after_first_signal"), 30).await;
    assert!(wait_gone(wp, 5).await, "the worker survived its SIGTERM");
    let free = || {
        autobahn_client::procs::try_lock_existing(&ctl(&s, &job.id).join("supervisor.lock"))
            .unwrap()
            .is_some()
    };
    let t = std::time::Instant::now();
    while !free() {
        assert!(t.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(state(&s, &job.id)["kill_reason"], "timed_out");
    let d3 = D::new(gated(&s)).build(&s);
    d3.job(&job.id).await.unwrap();
    let j = wait_done(&d3, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("timed_out"), "{j:?}");
}

/// Row 24: SIGTERM while queued.
#[tokio::test]
async fn sigterm_while_queued_releases_into_the_prior_state() {
    let s = setup().await;
    let mut w = gated(&s);
    w.max_jobs = Some(1);
    let d = D::new(w).build(&s);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &a.id).join("started"), 30).await;
    let b = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    assert_eq!(b.phase.as_deref(), Some("queued"));
    kill(owner_pid(&s, &b.id), libc::SIGTERM);
    let j = wait_done(&d, &b.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("terminated"), "{j:?}");
    assert_eq!(task(&s, "WEB-2").await["task"]["state"], "ready");
    assert!(!b.worktree.exists());
    assert!(state(&s, &b.id)["side_branch"].is_null());
    // Steps 4 and 5 run only in the worker stage. A queued job has no push
    // target yet, so a step 4 run here pushes nothing and records no
    // `side_branch`; a step 5 run builds an attempt, writes it to the
    // control directory and uploads it (the server refuses it: a queued job
    // has no base commit).
    assert!(attempts(&s, "WEB-2").await.is_empty());
    for f in ["attempt.pending.json", "attempt.rejected.json"] {
        assert!(!ctl(&s, &b.id).join(f).exists(), "{f}");
    }
    assert!(
        !j.warnings.iter().any(|w| w.contains("attempt")),
        "{:?}",
        j.warnings
    );
    std::fs::write(job_dir(&s, &a.id).join("go"), "").unwrap();
    wait_done(&d, &a.id, 60).await;
}

/// A job that waits in its worker's queue checks at spawn that its remote
/// still fetches from the repository dispatch chose it for: a running
/// worker's `git remote set-url` after the dispatch does not receive the
/// queued job's push (AB-192).
#[tokio::test]
async fn a_queued_job_is_refused_when_its_remote_url_changed_before_spawn() {
    let s = setup().await;
    s.svc
        .update_project(
            &s.admin,
            "WEB",
            None,
            None,
            None,
            Some(s.remote.to_str().unwrap()),
            None,
            None,
        )
        .await
        .unwrap();
    let other = s.tmp.path().join("other.git");
    git(
        s.tmp.path(),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            other.to_str().unwrap(),
        ],
    );
    let mut w = gated(&s);
    w.max_jobs = Some(1);
    let d = D::new(w).build(&s);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &a.id).join("started"), 30).await;
    let b = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    assert_eq!(b.phase.as_deref(), Some("queued"));
    git(
        &s.repo,
        &["remote", "set-url", "origin", other.to_str().unwrap()],
    );
    std::fs::write(job_dir(&s, &a.id).join("go"), "").unwrap();
    wait_done(&d, &a.id, 60).await;
    let j = wait_done(&d, &b.id, 60).await;
    assert_eq!(j.state, JobState::Failed, "{j:?}");
    let err = j.error.clone().unwrap_or_default();
    assert!(
        err.contains("the repository dispatch chose it for"),
        "{err}"
    );
    assert_eq!(git(&other, &["branch", "--list"]), "");
    assert_eq!(task(&s, "WEB-2").await["task"]["state"], "ready");
}

/// Row 25: SIGTERM while starting.
#[tokio::test]
async fn sigterm_while_starting_runs_the_failed_start_cleanup() {
    let s = setup().await;
    let p = s.tmp.path().join("pause");
    let mut b = D::new(gated(&s));
    b.hooks.pause = Some(("before_gate".into(), p.clone()));
    let d = b.build(&s);
    let dd = d.clone();
    let repo = s.repo.clone();
    let h = tokio::spawn(async move { dd.dispatch("WEB-1", "pi-local", &repo).await });
    wait_file(&s.tmp.path().join("pause.paused"), 30).await;
    let id = only_job(&s);
    let wt = job_dir(&s, &id).join("worktree");
    assert!(wt.exists());
    kill(owner_pid(&s, &id), libc::SIGTERM);
    let _ = h.await.unwrap();
    let j = wait_done(&d, &id, 60).await;
    assert_eq!(j.end.as_deref(), Some("terminated"), "{j:?}");
    assert!(!wt.exists());
    assert!(!branch_exists(&s, &j.branch), "{}", j.branch);
    assert!(state(&s, &id)["worker"].is_null());
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "ready");
}

/// Row 32: a slot stays taken while its job is recovered.
#[tokio::test]
async fn a_slot_is_kept_through_recovery() {
    let s = setup().await;
    let mut w = gated(&s);
    w.max_jobs = Some(1);
    let d = D::new(w.clone()).build(&s);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(&s, &a.id).await;
    let wp = worker_pid(&s, &a.id);
    let p = s.tmp.path().join("pause");
    let mut b = D::new(w);
    b.hooks.pause = Some(("before_watch".into(), p.clone()));
    let db = b.build(&s);
    let bj = db.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    wait_file(&s.tmp.path().join("pause.paused"), 30).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!job_dir(&s, &bj.id).join("started").exists());
    assert!(alive(wp));
    std::fs::write(&p, "").unwrap();
    // The recovered worker still holds the slot until it exits.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!job_dir(&s, &bj.id).join("started").exists());
    std::fs::write(job_dir(&s, &a.id).join("go"), "").unwrap();
    assert!(wait_gone(wp, 10).await);
    wait_file(&job_dir(&s, &bj.id).join("started"), 30).await;
    std::fs::write(job_dir(&s, &bj.id).join("go"), "").unwrap();
    wait_done(&db, &bj.id, 60).await;
}

/// AB-554: a test that returns while its job's supervisor still has the
/// upload, the job-end cleanup and `done` ahead of it leaves no `run-job`
/// process for the hygiene check: `Setup`'s server answers after the test
/// body ends, and its `Drop` waits for the supervisor to exit. With the
/// server on the test's runtime, the upload found no server and the
/// supervisor retried until the run ended. This test asserts nothing
/// itself; the binary's exit check is the assertion.
#[tokio::test]
async fn a_test_returning_before_its_upload_leaves_no_supervisor() {
    let s = setup().await;
    let p = s.tmp.path().join("pause");
    let mut b = D::new(quick(&s));
    b.hooks.pause = Some(("in_uploading".into(), p.clone()));
    let d = b.build(&s);
    let dd = d.clone();
    let repo = s.repo.clone();
    let h = tokio::spawn(async move { dd.dispatch("WEB-1", "pi-local", &repo).await });
    wait_file(&s.tmp.path().join("pause.paused"), 30).await;
    let _ = h.await.unwrap();
    std::fs::write(&p, "").unwrap();
}

/// Row 37: SIGTERM while uploading only records the signal.
#[tokio::test]
async fn sigterm_while_uploading_only_records_it() {
    let s = setup().await;
    let p = s.tmp.path().join("pause");
    let mut b = D::new(quick(&s));
    b.hooks.pause = Some(("in_uploading".into(), p.clone()));
    let d = b.build(&s);
    let dd = d.clone();
    let repo = s.repo.clone();
    let h = tokio::spawn(async move { dd.dispatch("WEB-1", "pi-local", &repo).await });
    wait_file(&s.tmp.path().join("pause.paused"), 30).await;
    let id = only_job(&s);
    kill(owner_pid(&s, &id), libc::SIGTERM);
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::fs::write(&p, "").unwrap();
    let _ = h.await.unwrap();
    let j = wait_done(&d, &id, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    assert!(
        j.warnings
            .iter()
            .any(|w| w.contains("SIGTERM") && w.contains("uploading")),
        "{:?}",
        j.warnings
    );
    assert_eq!(state(&s, &id)["stopped_by"], "SIGTERM");
    assert!(!remote_branches(&s).contains(&id));
    let a = attempts(&s, "WEB-1").await;
    assert_eq!(a.len(), 1);
    assert_eq!(
        a[0].outcome,
        autobahn_server::model::AttemptOutcome::Succeeded
    );
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
}

/// Row 38: the SIGTERM commit leaves out the handoff file. Row 53: the
/// stop path's handoff keeps the worker's text.
#[tokio::test]
async fn the_sigterm_commit_leaves_out_the_handoff_file() {
    let s = setup().await;
    let body = gated_script().replace(
        "touch \"$AUTOBAHN_JOB_DIR/started\"",
        "printf '## Goal\\nx\\nUNPRINTED-LINE\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\ntouch \"$AUTOBAHN_JOB_DIR/started\"",
    );
    let d = D::new(worker(&script(&s, "gated-handoff.sh", &body))).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    assert!(job.worktree.join(".autobahn-handoff.md").exists());
    kill(owner_pid(&s, &job.id), libc::SIGTERM);
    let j = wait_done(&d, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("terminated"));
    let side = format!("task/web-1-{}", job.id);
    let files = git(
        &s.remote,
        &["ls-tree", "--name-only", &format!("refs/heads/{side}")],
    );
    assert!(files.contains("work.txt"), "{files}");
    assert!(!files.contains(".autobahn-handoff.md"), "{files}");
    // Row 53.
    let body = task(&s, "WEB-1").await["latest_handoff"]["body"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(body.contains("UNPRINTED-LINE"), "{body}");
}

/// SIGTERM to the supervisor of a worker that force-added its handoff file
/// and committed it: the stop path pushes no side branch, and a job warning
/// names the commit.
#[tokio::test]
async fn the_stop_path_does_not_push_a_committed_handoff_file() {
    let s = setup().await;
    let body = gated_script().replace(
        "touch \"$AUTOBAHN_JOB_DIR/started\"",
        "printf '## Goal\\nx\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n\
         git add -A && git add -f \"$AUTOBAHN_HANDOFF_PATH\" && git commit -q -m leak\n\
         git rev-parse HEAD > \"$AUTOBAHN_JOB_DIR/leak\"\n\
         touch \"$AUTOBAHN_JOB_DIR/started\"",
    );
    let d = D::new(worker(&script(&s, "gated-leak.sh", &body))).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    let leak = std::fs::read_to_string(job_dir(&s, &job.id).join("leak"))
        .unwrap()
        .trim()
        .to_string();
    kill(owner_pid(&s, &job.id), libc::SIGTERM);
    let j = wait_done(&d, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("terminated"), "{j:?}");
    let branches = git(&s.remote, &["branch", "--list", "task/web-1*"]);
    assert!(branches.trim().is_empty(), "pushed: {branches}");
    assert!(
        j.warnings
            .iter()
            .any(|w| w.contains("side branch push refused") && w.contains(&leak)),
        "{:?}",
        j.warnings
    );
    assert_eq!(state(&s, &job.id)["side_branch"]["pushed"], false);
}

/// SIGTERM to the supervisor of a worker that gave the remote a `pushurl`:
/// the stop path compares the push URL before pushing the side branch
/// (AB-39).
#[tokio::test]
async fn the_stop_path_does_not_push_to_a_worker_set_pushurl() {
    let s = setup().await;
    let other = s.tmp.path().join("pushed-to.git");
    git(
        s.tmp.path(),
        &[
            "init",
            "--bare",
            "-q",
            "-b",
            "main",
            other.to_str().unwrap(),
        ],
    );
    let body = gated_script().replace(
        "touch \"$AUTOBAHN_JOB_DIR/started\"",
        &format!(
            "git config remote.origin.pushurl {}\n\
             echo x > x.txt\n\
             touch \"$AUTOBAHN_JOB_DIR/started\"",
            other.display()
        ),
    );
    let d = D::new(worker(&script(&s, "gated-redirect.sh", &body))).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    kill(owner_pid(&s, &job.id), libc::SIGTERM);
    let j = wait_done(&d, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("terminated"), "{j:?}");
    assert_eq!(git(&other, &["branch", "--list"]), "", "pushed");
    assert!(
        j.warnings
            .iter()
            .any(|w| w.contains("side branch push refused")
                && w.contains("push URL changed during the job")),
        "{:?}",
        j.warnings
    );
    assert_eq!(state(&s, &job.id)["side_branch"]["pushed"], false);
}

/// Row 40: the owner-group kill skips a leader from another boot.
#[cfg(target_os = "linux")]
#[test]
fn the_owner_group_kill_skips_another_boot() {
    use autobahn_client::procs::{ProcRead, StartTime, kill_owner_group, start_time};
    use std::os::unix::process::CommandExt;
    let id = "6b0dd479-3-0-0badcafe";
    let dir = tempfile::tempdir().unwrap();
    let pids = dir.path().join("pids");
    let sl = sleeper_sh();
    let mut leader = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!(
            "AUTOBAHN_SUPERVISOR={id} {sl} & echo $! > {p}.a; {sl} & echo $! > {p}.b; sleep 0.5",
            p = pids.display()
        ))
        .env_remove("AUTOBAHN_SUPERVISOR")
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = leader.id() as i32;
    std::thread::sleep(Duration::from_millis(100));
    let ProcRead::Found(StartTime::Linux { ticks, .. }) = start_time(pgid) else {
        panic!("no start time")
    };
    let start = StartTime::Linux {
        ticks,
        boot_id: "00000000-0000-0000-0000-000000000000".into(),
    };
    let _ = leader.wait();
    std::thread::sleep(Duration::from_millis(300));
    let a = read_pid(&dir.path().join("pids.a"));
    let b = read_pid(&dir.path().join("pids.b"));
    let r = kill_owner_group(pgid, Some(&start), id);
    assert!(!r.matched);
    std::thread::sleep(Duration::from_millis(300));
    assert!(alive(a) && alive(b));
    kill(a, libc::SIGKILL);
    kill(b, libc::SIGKILL);
}

/// Row 44: SIGTERM after the `running` write, before the gate byte.
#[tokio::test]
async fn sigterm_before_the_byte_takes_the_start_path() {
    let s = setup().await;
    to_backlog(&s, "WEB-1").await;
    let p = s.tmp.path().join("pause");
    let mut b = D::new(gated(&s));
    b.hooks.pause = Some(("before_byte".into(), p.clone()));
    let d = b.build(&s);
    let dd = d.clone();
    let repo = s.repo.clone();
    let h = tokio::spawn(async move { dd.dispatch("WEB-1", "pi-local", &repo).await });
    wait_file(&s.tmp.path().join("pause.paused"), 30).await;
    let id = only_job(&s);
    let gate = worker_pid(&s, &id);
    kill(owner_pid(&s, &id), libc::SIGTERM);
    let _ = h.await.unwrap();
    let j = wait_done(&d, &id, 60).await;
    assert_eq!(j.end.as_deref(), Some("terminated"), "{j:?}");
    assert!(!job_dir(&s, &id).join("started").exists());
    assert!(state(&s, &id)["worker"].is_null());
    assert!(wait_gone(gate, 5).await);
    assert!(!j.worktree.exists());
    assert!(!branch_exists(&s, &j.branch));
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "backlog");
    assert!(!remote_branches(&s).contains(&id));
    assert!(attempts(&s, "WEB-1").await.is_empty());
}

/// Row 45: SIGTERM after the worker's loop only records the signal.
#[tokio::test]
async fn sigterm_after_the_worker_loop_only_records_it() {
    let s = setup().await;
    let p = s.tmp.path().join("pause");
    let mut b = D::new(quick(&s));
    b.hooks.pause = Some(("after_loop".into(), p.clone()));
    let d = b.build(&s);
    let dd = d.clone();
    let repo = s.repo.clone();
    let h = tokio::spawn(async move { dd.dispatch("WEB-1", "pi-local", &repo).await });
    wait_file(&s.tmp.path().join("pause.paused"), 30).await;
    let id = only_job(&s);
    kill(owner_pid(&s, &id), libc::SIGTERM);
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::fs::write(&p, "").unwrap();
    let _ = h.await.unwrap();
    let j = wait_done(&d, &id, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    assert!(
        j.warnings.iter().any(|w| w.contains("SIGTERM")),
        "{:?}",
        j.warnings
    );
    assert_eq!(state(&s, &id)["stopped_by"], "SIGTERM");
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    assert!(
        t["latest_handoff"]["body"]
            .as_str()
            .unwrap()
            .contains("UNPRINTED-LINE")
    );
    let a = attempts(&s, "WEB-1").await;
    assert_eq!(a.len(), 1);
    assert_eq!(
        a[0].outcome,
        autobahn_server::model::AttemptOutcome::Succeeded
    );
    assert!(!remote_branches(&s).contains(&id));
}

/// The slot check does not recover a job in a phase this client does not
/// know (subsection 6): the slot stays taken and the job's state is left
/// as it was.
#[tokio::test]
async fn the_slot_check_does_not_recover_an_unknown_phase() {
    let s = setup().await;
    let other = s.tmp.path().join("state/supervisors/6b0a0000-1-0-deadbeef");
    std::fs::create_dir_all(&other).unwrap();
    let mut st: Value = serde_json::from_str(
        &std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/state-v1-extra.json"),
        )
        .unwrap(),
    )
    .unwrap();
    st["slot"] = 0.into();
    st["job"]["task"] = "WEB-7".into();
    std::fs::write(other.join("state.json"), st.to_string()).unwrap();
    std::fs::write(other.join("supervisor.lock"), "").unwrap();
    let mut w = gated(&s);
    w.max_jobs = Some(1);
    let d = D::new(w).build(&s);
    let j = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    assert_eq!(j.phase.as_deref(), Some("queued"), "{j:?}");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!job_dir(&s, &j.id).join("started").exists());
    let now: Value =
        serde_json::from_slice(&std::fs::read(other.join("state.json")).unwrap()).unwrap();
    assert_eq!(now["phase"], "hibernating", "{now}");
    std::fs::remove_dir_all(&other).unwrap();
    wait_file(&job_dir(&s, &j.id).join("started"), 30).await;
    std::fs::write(job_dir(&s, &j.id).join("go"), "").unwrap();
    wait_done(&d, &j.id, 60).await;
}

/// Row 47: a queued job whose lease expired unswept leaves the queue.
#[tokio::test]
async fn a_queued_job_with_an_expired_lease_leaves_the_queue() {
    let s = setup().await;
    let mut w = gated(&s);
    w.max_jobs = Some(1);
    let d = D::new(w).build(&s);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &a.id).join("started"), 30).await;
    let b = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    assert_eq!(b.phase.as_deref(), Some("queued"));
    sqlx_exec(&s, "UPDATE tasks SET lease_expires_at = 1 WHERE number = 2").await;
    std::fs::write(job_dir(&s, &a.id).join("go"), "").unwrap();
    let j = wait_done(&d, &b.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("failed"), "{j:?}");
    let err = j.error.unwrap_or_default();
    assert!(err.contains("the lease was lost while queued"), "{err}");
    assert!(err.contains("expired"), "{err}");
    assert!(!job_dir(&s, &b.id).join("started").exists());
    assert!(!b.worktree.exists());
    wait_done(&d, &a.id, 60).await;
}

/// Row 50, under stage 2: another actor takes the task while the job is in
/// `finishing`. The lease check before the push (S2) finds it, so the work
/// goes to the side branch, no handoff is written over the other actor's
/// claim, and the failed attempt names the side branch's commit.
#[tokio::test]
async fn a_task_taken_in_finishing_sends_the_work_to_the_side_branch() {
    let s = setup().await;
    let p = s.tmp.path().join("pause");
    let mut b = D::new(quick(&s));
    b.hooks.pause = Some(("in_finishing".into(), p.clone()));
    let d = b.build(&s);
    let dd = d.clone();
    let repo = s.repo.clone();
    let h = tokio::spawn(async move { dd.dispatch("WEB-1", "pi-local", &repo).await });
    wait_file(&s.tmp.path().join("pause.paused"), 30).await;
    let id = only_job(&s);
    let o = other_tracker(&s);
    let _: Value = o
        .call("release_task", json!({ "task": "WEB-1", "force": true }))
        .await
        .unwrap();
    let _: Value = o
        .call("claim_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap();
    std::fs::write(&p, "").unwrap();
    let _ = h.await.unwrap();
    let j = wait_done(&d, &id, 60).await;
    let side = format!("task/web-1-{id}");
    let tip = remote_tip(&s, &side);
    assert!(!branch_on_remote(&s, "task/web-1"));
    assert_eq!(j.state, JobState::Failed);
    assert_eq!(j.end.as_deref(), Some("failed"), "{j:?}");
    assert_eq!(
        j.code.as_ref().map(|c| c.commit.as_str()),
        Some(tip.as_str())
    );
    let err = j.error.as_deref().unwrap_or("");
    assert!(
        err.contains("lease was lost") && err.contains(&side),
        "{err}"
    );
    assert!(j.worktree.exists());
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["lease_holder"], "alice/other");
    let after = after_claim(&t, &id);
    let other_claim = after
        .iter()
        .position(|e| e["kind"] == "task_claimed")
        .unwrap();
    assert!(
        !after[other_claim..]
            .iter()
            .any(|e| e["kind"] == "handoff_written" || e["kind"] == "task_released")
    );
    let a = attempts(&s, "WEB-1").await;
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].outcome, autobahn_server::model::AttemptOutcome::Failed);
    assert!(a[0].error.as_deref().unwrap_or("").contains(&side));
    assert_eq!(
        a[0].code.as_ref().map(|c| c.commit.as_str()),
        Some(tip.as_str())
    );
}

/// Row 54: the worker's text survives a death in step 2.
#[tokio::test]
async fn the_workers_text_survives_a_death_after_the_handoff_file_is_removed() {
    let s = setup().await;
    let mut b = D::new(quick(&s));
    b.hooks.exit_after = Some("after_handoff_removed".into());
    let d = b.build(&s);
    let id = match d.dispatch("WEB-1", "pi-local", &s.repo).await {
        Ok(j) => j.id,
        Err(_) => only_job(&s),
    };
    let j = wait_done(&d, &id, 60).await;
    assert!(
        state(&s, &id)["finish_input"]["body"]
            .as_str()
            .unwrap_or("")
            .contains("UNPRINTED-LINE")
    );
    let t = task(&s, "WEB-1").await;
    // Stage 2: recovery runs `finish` with the saved body (S14 question 2).
    assert_eq!(t["task"]["state"], "review");
    assert_eq!(t["latest_handoff"]["author"], "alice/pi-local");
    assert!(
        t["latest_handoff"]["body"]
            .as_str()
            .unwrap()
            .contains("UNPRINTED-LINE")
    );
    assert!(!j.worktree.join(".autobahn-handoff.md").exists());
}

/// Row 55: a signal before `worker.exec_ok` is recorded, with a program
/// that cannot be executed.
#[tokio::test]
async fn sigterm_before_exec_ok_with_an_unexecutable_program() {
    let s = setup().await;
    to_backlog(&s, "WEB-1").await;
    let mut w = gated(&s);
    w.command = vec!["/nonexistent/program".into()];
    let p = s.tmp.path().join("pause");
    let mut b = D::new(w);
    b.hooks.pause = Some(("before_status_read".into(), p.clone()));
    let d = b.build(&s);
    let dd = d.clone();
    let repo = s.repo.clone();
    let h = tokio::spawn(async move { dd.dispatch("WEB-1", "pi-local", &repo).await });
    wait_file(&s.tmp.path().join("pause.paused"), 30).await;
    let id = only_job(&s);
    let gate = worker_pid(&s, &id);
    assert!(wait_gone(gate, 10).await);
    kill(owner_pid(&s, &id), libc::SIGTERM);
    let _ = h.await.unwrap();
    let j = wait_done(&d, &id, 60).await;
    assert_eq!(j.end.as_deref(), Some("terminated"), "{j:?}");
    assert!(state(&s, &id)["worker"].is_null());
    assert!(!j.worktree.exists());
    assert!(!branch_exists(&s, &j.branch));
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "backlog");
    assert!(!remote_branches(&s).contains(&id));
    assert!(attempts(&s, "WEB-1").await.is_empty());
}

/// Row 56: the next job after the stop path starts from the job's base.
#[tokio::test]
async fn the_next_job_after_a_stop_starts_from_the_jobs_base() {
    let s = setup().await;
    let wa = worker(&script(
        &s,
        "a.sh",
        "echo a > a.txt\nprintf '## Goal\\na\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
    ));
    let da = D::new(wa).build(&s);
    let a = da.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let ja = wait_done(&da, &a.id, 60).await;
    assert_eq!(ja.end.as_deref(), Some("succeeded"), "{ja:?}");
    let c1 = ja.handoff.unwrap().code.unwrap().commit;
    s.svc
        .update_task(
            &s.admin,
            "WEB-1",
            autobahn_server::service::TaskPatch {
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let db = D::new(gated(&s)).build(&s);
    let b = db.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &b.id).join("started"), 30).await;
    kill(owner_pid(&s, &b.id), libc::SIGTERM);
    let jb = wait_done(&db, &b.id, 60).await;
    assert_eq!(jb.end.as_deref(), Some("terminated"));
    assert_eq!(
        task(&s, "WEB-1").await["latest_handoff"]["code"]["commit"].as_str(),
        Some(c1.as_str())
    );
    let wc = worker(&script(
        &s,
        "c.sh",
        "echo c > c.txt\nprintf '## Goal\\nc\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
    ));
    let dc = D::new(wc).build(&s);
    let c = dc.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let jc = wait_done(&dc, &c.id, 60).await;
    assert_eq!(jc.base_commit, c1);
    assert_eq!(jc.end.as_deref(), Some("succeeded"), "{jc:?}");
    let tip = remote_tip(&s, "task/web-1");
    assert_eq!(
        Some(tip.as_str()),
        jc.code.as_ref().map(|c| c.commit.as_str())
    );
    assert_eq!(git(&s.remote, &["rev-parse", &format!("{tip}^")]), c1);
}

/// Row 57, under stage 2: the fallback handoff now goes with the fallback
/// release, so a supervisor that dies right after that release is found
/// `Released` by the recovery, which writes no second handoff.
#[tokio::test]
async fn a_supervisor_dead_after_the_fallback_release_is_not_handed_off_twice() {
    let s = setup().await;
    let mut b = D::new(quick(&s));
    b.hooks.push_error_after_push = true;
    b.hooks.exit_after = Some("after_release_call".into());
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let j = wait_done(&d, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("failed"), "{j:?}");
    assert!(
        ctl(&s, &job.id)
            .join("hook-exited-after_release_call")
            .exists()
    );
    let tip = remote_tip(&s, "task/web-1");
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "ready");
    let after = after_claim(&t, &job.id);
    assert_eq!(
        after
            .iter()
            .filter(|e| e["kind"] == "handoff_written")
            .count(),
        1,
        "{after:?}"
    );
    assert_eq!(
        after
            .iter()
            .filter(|e| e["kind"] == "task_released")
            .count(),
        1,
        "{after:?}"
    );
    assert_eq!(t["latest_handoff"]["author"], "alice/pi-local");
    assert_eq!(
        t["latest_handoff"]["code"]["commit"].as_str(),
        Some(tip.as_str())
    );
    assert_eq!(state(&s, &job.id)["released"], true);
    let a = attempts(&s, "WEB-1").await;
    assert_eq!(a.len(), 1, "{a:?}");
    assert_eq!(a[0].outcome, autobahn_server::model::AttemptOutcome::Failed);
    assert_eq!(
        a[0].code.as_ref().map(|c| c.commit.as_str()),
        Some(tip.as_str())
    );
}

// ---------------------------------------------------------------------------
// Retrying server calls (docs/design.md, "Retrying server calls"). The
// server sits behind a proxy the tests stop and start again.

/// Put a stoppable proxy in front of the setup's server, and point the
/// setup at it.
async fn behind_proxy(s: &mut Setup) -> proxy::Proxy {
    let p = proxy::Proxy::start(&s.base).await;
    s.base = p.url();
    p
}

#[tokio::test]
async fn a_renewal_failing_for_several_intervals_keeps_the_worker_and_the_job_releases_when_back() {
    let mut s = setup().await;
    let proxy = behind_proxy(&mut s).await;
    let mut d = D::new(gated(&s));
    d.hooks.renew_every_ms = Some(300);
    d.hooks.retry_first_delay_ms = Some(50);
    let d = d.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let jd = job_dir(&s, &job.id);
    wait_file(&jd.join("started"), 30).await;
    proxy.stop().await;
    // Five renew intervals with the server down.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(state(&s, &job.id)["phase"], "running");
    assert!(alive(owner_pid(&s, &job.id)));
    assert!(alive(read_pid(&jd.join("child.pid"))));
    // Once the server is back, renewals reach it again.
    let renewals = |t: &Value| {
        t["history"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "progress" && e["data"]["note"] == "worker running")
            .count()
    };
    let before = renewals(&task(&s, "WEB-1").await);
    proxy.restart().await;
    let t0 = std::time::Instant::now();
    while renewals(&task(&s, "WEB-1").await) <= before {
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "no renewal reached the server after it came back"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    proxy.stop().await;
    // The worker finishes while the server is still down; the release is
    // retried until it is back.
    // A renewal being retried does not hold up the loop that waits for the
    // worker: its exit is seen while the server is still down.
    std::fs::write(jd.join("go"), "").unwrap();
    let t0 = std::time::Instant::now();
    while state(&s, &job.id)["phase"] != "finishing" {
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "phase {}",
            state(&s, &job.id)["phase"]
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(state(&s, &job.id)["phase"], "finishing");
    proxy.restart().await;
    let job = wait_done(&d, &job.id, 60).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    let h = t["latest_handoff"].clone();
    assert!(h["body"].as_str().unwrap().contains("## Done\nwork"), "{h}");
    assert_eq!(h["code"]["commit"], remote_tip(&s, "task/web-1"));
    assert_eq!(attempts(&s, "WEB-1").await.len(), 1);
}

#[tokio::test]
async fn a_queued_job_sees_a_cancel_while_the_server_is_down() {
    let mut s = setup().await;
    let proxy = behind_proxy(&mut s).await;
    let mut w = gated(&s);
    w.max_jobs = Some(1);
    let mut d = D::new(w);
    d.hooks.retry_first_delay_ms = Some(50);
    let d = d.build(&s);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &a.id).join("started"), 30).await;
    let b = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    assert_eq!(b.phase.as_deref(), Some("queued"), "{b:?}");
    proxy.stop().await;
    // A frees its slot when it starts finishing; its release then waits
    // for the server.
    std::fs::write(job_dir(&s, &a.id).join("go"), "").unwrap();
    let t0 = std::time::Instant::now();
    while state(&s, &a.id)["phase"] != "finishing" {
        assert!(t0.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    std::fs::write(ctl(&s, &b.id).join("cancel"), "").unwrap();
    // B's lease check for the free slot gets no answer within its 10 s, so
    // B stays queued and sees the cancel before the server is back. The
    // cancel's release then makes a lease check with the 15-minute budget;
    // its first retry warning ("of 900 s") shows the cancel was seen. With
    // a 15-minute budget on the queue's own check, that warning comes at
    // once, and B takes the slot when the server is back.
    let log = ctl(&s, &b.id).join("supervisor.log");
    let t0 = std::time::Instant::now();
    while !std::fs::read_to_string(&log).is_ok_and(|l| {
        l.lines()
            .any(|l| l.contains("autobahn get_task got no response") && l.contains("of 900 s"))
    }) {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "no lease check retry in {log:?} (this test reads the supervisor's warn log: \
             RUST_LOG must be unset or let autobahn_client warnings through)"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    proxy.restart().await;
    let jb = wait_done(&d, &b.id, 60).await;
    assert_eq!(jb.end.as_deref(), Some("canceled"), "{jb:?}");
    let t = task(&s, "WEB-2").await;
    let left_queue = t["history"].as_array().unwrap().iter().any(|e| {
        e["kind"] == "progress"
            && e["data"]["note"]
                .as_str()
                .is_some_and(|n| n.starts_with("leaving the queue"))
    });
    assert!(!left_queue, "B took the slot after the server came back");
    assert_eq!(t["task"]["state"], "ready");
    wait_done(&d, &a.id, 60).await;
}

/// Wait until job `id`'s supervisor has exited with the job left to the next
/// recovery, and return that warning and the job's notice for its
/// dispatcher's profile.
async fn left_to_recovery(s: &Setup, id: &str) -> (String, String) {
    let lock = ctl(s, id).join("supervisor.lock");
    let t0 = std::time::Instant::now();
    loop {
        let st = state(s, id);
        let w = st["job"]["warnings"].as_array().and_then(|w| {
            w.iter()
                .filter_map(|w| w.as_str())
                .find(|w| w.contains("the next recovery retries"))
                .map(str::to_string)
        });
        let free = autobahn_client::procs::try_lock_existing(&lock)
            .unwrap()
            .is_some();
        if let Some(w) = w
            && free
        {
            assert_eq!(st["phase"], "finishing", "{st}");
            let layout = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state"));
            let scope = autobahn_client::notices::Scope::Profile(profile_a(s));
            let now = autobahn_client::jobfiles::now_ms();
            let n = autobahn_client::notices::collect(&layout, &scope, now);
            assert_eq!(n.len(), 1, "{n:?}");
            assert_eq!(n[0].state, "supervisor_gone", "{n:?}");
            return (w, autobahn_client::notices::render(&n));
        }
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the job was not left to recovery: {st}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Revoke the token `s` gives worker pi-local, as a rotated one is.
async fn revoke_pi_local(s: &Setup) {
    let tokens = s.svc.list_tokens(Some("alice"), false).await.unwrap();
    let t = tokens.iter().find(|t| t.actor == "pi-local").unwrap();
    s.svc.revoke_token_by_id(&t.id).await.unwrap();
}

/// The rendered notice of the one job in `s`'s state directory, which must
/// be `supervisor_gone`.
fn gone_notice(s: &Setup) -> String {
    let layout = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state"));
    let scope = autobahn_client::notices::Scope::Profile(profile_a(s));
    let now = autobahn_client::jobfiles::now_ms();
    let n = autobahn_client::notices::collect(&layout, &scope, now);
    assert_eq!(n.len(), 1, "{n:?}");
    assert_eq!(n[0].state, "supervisor_gone", "{n:?}");
    autobahn_client::notices::render(&n)
}

/// What client.toml's worker pi-local with `token_env = "WORKER_TOKEN"` is
/// told to correct.
const ENV_ADVICE: &str = "correct the variable WORKER_TOKEN that client.toml names for worker pi-local, and restart \
     the client (for the installed service, run `autobahn-client service install` again with \
     the same options, in a shell that has every token, then the commands it prints)";

/// Dispatch a gated job with `w`, revoke its token while the worker runs,
/// and return the warning and notice of the supervisor left to recovery.
async fn refused_before_the_push(s: &Setup, w: WorkerConfig) -> (String, String) {
    let mut d = D::new(w);
    d.hooks.retry_first_delay_ms = Some(50);
    d.hooks.retry_budget_ms = Some(500);
    let d = d.build(s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let jd = job_dir(s, &job.id);
    wait_file(&jd.join("started"), 30).await;
    revoke_pi_local(s).await;
    std::fs::write(jd.join("go"), "").unwrap();
    let (w, notice) = left_to_recovery(s, &job.id).await;
    let st = state(s, &job.id);
    for text in [&w, &notice, &st.to_string()] {
        assert!(
            text.contains("the server refused the token before the push (HTTP 401)"),
            "{text}"
        );
        assert!(!text.contains("did not respond"), "{text}");
        assert!(!text.contains(&s.token), "{text}");
    }
    assert!(w.contains("the next recovery retries"), "{w}");
    // The sentence only: not the error, which names the server.
    let tr = st["token_refused"].as_str().unwrap();
    assert!(!tr.contains(&s.base), "{tr}");
    assert!(w.starts_with(tr), "{w} / {tr}");
    (w, notice)
}

/// AB-4042: a server that refuses the supervisor's token (401) before the
/// push leaves the job to the next recovery, as one that does not respond
/// does, but the warning and the `supervisor_gone` notice say that the token
/// was refused, which worker's it is and the variable client.toml takes it
/// from, without the token.
#[tokio::test]
async fn a_token_refused_before_the_push_is_named_with_client_toml() {
    let s = setup().await;
    let (w, notice) = refused_before_the_push(&s, gated(&s)).await;
    for text in [&w, &notice] {
        assert!(text.contains(ENV_ADVICE), "{text}");
    }
}

/// AB-4042: for a worker whose token is inline in client.toml, the advice
/// names that token, not a variable or a restart.
#[tokio::test]
async fn a_refused_inline_token_is_named_as_client_tomls_token() {
    let s = setup().await;
    let mut w = gated(&s);
    w.token = Some(s.token.clone());
    w.token_env = None;
    let (w, notice) = refused_before_the_push(&s, w).await;
    for text in [&w, &notice] {
        assert!(
            text.contains("correct the token client.toml gives worker pi-local"),
            "{text}"
        );
        assert!(!text.contains("restart"), "{text}");
        assert!(!text.contains("WORKER_TOKEN"), "{text}");
    }
}

/// AB-4852: a worker with both an inline `token` and `token_env` acts with
/// the inline one (`resolve_token`), so the advice names it, not the
/// variable, and the job's spec keeps neither.
#[tokio::test]
async fn a_worker_with_both_token_sources_is_told_about_the_inline_one() {
    let s = setup().await;
    let mut w = gated(&s);
    assert_eq!(w.token_env.as_deref(), Some("WORKER_TOKEN"));
    w.token = Some(s.token.clone());
    let (w, notice) = refused_before_the_push(&s, w).await;
    for text in [&w, &notice] {
        assert!(
            text.contains("correct the token client.toml gives worker pi-local"),
            "{text}"
        );
        assert!(!text.contains("restart"), "{text}");
        assert!(!text.contains("WORKER_TOKEN"), "{text}");
    }
    let id = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state")).job_ids();
    assert_eq!(id.len(), 1, "{id:?}");
    let spec: Value =
        serde_json::from_slice(&std::fs::read(ctl(&s, &id[0]).join("spec.json")).unwrap()).unwrap();
    let wc = &spec["worker_config"];
    assert!(wc["token"].is_null() && wc["token_env"].is_null(), "{wc}");
}

/// AB-4042: a recovery whose `whoami` gets a 401 says that the token was
/// refused, in one warning however many recoveries run, and in the notice.
/// A later recovery that gets no response clears it: the notice then no
/// longer blames the token.
#[tokio::test]
async fn a_token_refused_for_whoami_is_named_once_and_cleared_after() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = finished_without_owner(&s, &d).await;
    revoke_pi_local(&s).await;
    let gone = s.tmp.path().join("unreachable");
    let recover = |unreachable: bool| {
        let mut b = D::new(gated(&s));
        b.hooks.retry_budget_ms = Some(1000);
        b.hooks.retry_first_delay_ms = Some(50);
        if unreachable {
            b.hooks.server_unreachable_while = Some(gone.clone());
        }
        b.build(&s)
    };
    let mut updated = state(&s, &job.id)["updated_at_ms"].as_u64().unwrap();
    for pass in 0..2 {
        let d2 = recover(false);
        d2.job(&job.id).await.unwrap();
        wait_lock_free(&s, &job.id, 30).await;
        let st = state(&s, &job.id);
        assert_eq!(st["phase"], "recovering", "pass {pass}: {st}");
        assert_eq!(st["recovering_from"], "finishing", "pass {pass}: {st}");
        let u = st["updated_at_ms"].as_u64().unwrap();
        assert!(u > updated, "pass {pass}: no recovery ran: {st}");
        updated = u;
        let ws: Vec<&str> = st["job"]["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|w| w.as_str())
            .collect();
        let refused: Vec<&&str> = ws
            .iter()
            .filter(|w| w.starts_with("the server refused the token for whoami (HTTP 401); "))
            .collect();
        assert_eq!(refused.len(), 1, "pass {pass}: {ws:?}");
        assert!(refused[0].contains(ENV_ADVICE), "{}", refused[0]);
        assert!(
            !ws.iter().any(|w| w.contains("did not respond")),
            "pass {pass}: {ws:?}"
        );
        let tr = st["token_refused"].as_str().unwrap();
        assert!(tr.contains(ENV_ADVICE), "{tr}");
        assert!(!tr.contains(&s.base), "{tr}");
        let notice = gone_notice(&s);
        assert!(notice.contains(ENV_ADVICE), "{notice}");
        for text in [&notice, &st.to_string()] {
            assert!(!text.contains(&s.token), "{text}");
        }
    }
    // The server stops answering: the token is no longer what is wrong.
    std::fs::write(&gone, "").unwrap();
    let d3 = recover(true);
    d3.job(&job.id).await.unwrap();
    wait_lock_free(&s, &job.id, 30).await;
    let st = state(&s, &job.id);
    assert!(st["token_refused"].is_null(), "{st}");
    let ws = st["job"]["warnings"].to_string();
    assert!(ws.contains("the server did not respond to whoami"), "{ws}");
    assert!(!ws.contains("refused the token for whoami"), "{ws}");
    let notice = gone_notice(&s);
    assert!(!notice.contains("refused the token"), "{notice}");
    assert!(!notice.contains("client.toml"), "{notice}");
    std::fs::remove_file(&gone).unwrap();
}

/// AB-4042: a 401 at the side-branch handoff leaves the job to the next
/// recovery with the warning and notice of a refused token.
#[tokio::test]
async fn a_token_refused_at_the_side_handoff_is_named() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = finished_without_owner(&s, &d).await;
    sweep_leases(&s).await;
    edit_body(&s).await;
    let pause = s.tmp.path().join("pause");
    let mut b = D::new(gated(&s));
    b.hooks.pause = Some(("before_side_handoff".into(), pause.clone()));
    b.hooks.retry_budget_ms = Some(1000);
    b.hooks.retry_first_delay_ms = Some(50);
    let d2 = b.build(&s);
    find_until_paused(&d2, &s, &job.id, 30).await;
    revoke_pi_local(&s).await;
    std::fs::write(&pause, "").unwrap();
    wait_lock_free(&s, &job.id, 10).await;
    let st = state(&s, &job.id);
    assert_eq!(st["phase"], "recovering", "{st}");
    assert_eq!(st["side_branch"]["pushed"], true, "{st}");
    let w = st["job"]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|w| w.as_str())
        .find(|w| w.contains("the side-branch handoff"))
        .unwrap_or_else(|| panic!("{st}"))
        .to_string();
    assert!(
        w.starts_with(&format!(
            "the server refused the token before the side-branch handoff (HTTP 401); \
             {ENV_ADVICE}; the next recovery retries ("
        )),
        "{w}"
    );
    let tr = st["token_refused"].as_str().unwrap();
    assert!(w.starts_with(tr), "{w} / {tr}");
    let notice = gone_notice(&s);
    assert!(notice.contains(ENV_ADVICE), "{notice}");
    for text in [&notice, &st.to_string()] {
        assert!(!text.contains(&s.token), "{text}");
    }
}

/// AB-4042, the control: a server that does not respond before the push
/// keeps the warning it had, and the notice names no token.
#[tokio::test]
async fn an_unreachable_server_before_the_push_keeps_its_message() {
    let mut s = setup().await;
    let proxy = behind_proxy(&mut s).await;
    let mut d = D::new(gated(&s));
    d.hooks.retry_first_delay_ms = Some(50);
    d.hooks.retry_budget_ms = Some(500);
    let d = d.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let jd = job_dir(&s, &job.id);
    wait_file(&jd.join("started"), 30).await;
    proxy.stop().await;
    std::fs::write(jd.join("go"), "").unwrap();
    let (w, notice) = left_to_recovery(&s, &job.id).await;
    assert!(
        w.starts_with("the server did not respond before the push; the next recovery retries ("),
        "{w}"
    );
    for text in [&w, &notice] {
        assert!(!text.contains("refused the token"), "{text}");
        assert!(!text.contains("client.toml"), "{text}");
    }
    proxy.restart().await;
}

/// Make the token `s` gives worker pi-local valid again. The server never
/// un-revokes a token; this stands for a 401 that passes, such as a proxy's.
async fn restore_pi_local(s: &Setup) {
    let tokens = s.svc.list_tokens(Some("alice"), true).await.unwrap();
    let t = tokens.iter().find(|t| t.actor == "pi-local").unwrap();
    sqlx::query("UPDATE tokens SET revoked_at = NULL WHERE id = ?")
        .bind(&t.id)
        .execute(s.svc.pool())
        .await
        .unwrap();
}

/// The warnings of job `id` that contain `what`.
fn warnings_with(s: &Setup, id: &str, what: &str) -> Vec<String> {
    state(s, id)["job"]["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| w.as_str())
        .filter(|w| w.contains(what))
        .map(str::to_string)
        .collect()
}

/// The start of a queued job's warning for a refused token.
const QUEUE_REFUSED: &str = "the server refused the token for the queue's lease check (HTTP 401); ";

/// What a queued job with a refused token is told after the start and the
/// advice: the job keeps its token, so a corrected one needs a new dispatch.
const QUEUE_KEEPS: &str = "this job keeps the token it was dispatched with, so correcting it does \
                           not help this job: ";
const QUEUE_THEN: &str = ", then cancel this job and dispatch the task again once its lease has \
                          ended; the job stays queued and starts by itself only if the server \
                          accepts its token again";

/// Dispatch a queued job of pi-local, revoke its token at the lease check
/// on leaving the queue, and wait for its warning. Returns the dispatcher
/// and the job.
async fn queued_and_refused(s: &Setup) -> (Arc<Dispatcher>, autobahn_client::dispatch::Job) {
    let pause = s.tmp.path().join("leave");
    let mut w = gated(s);
    w.max_jobs = Some(1);
    let mut b = D::new(w);
    b.hooks.leave_queue_pause = Some(pause.clone());
    b.hooks.retry_first_delay_ms = Some(50);
    b.hooks.retry_budget_ms = Some(500);
    let d = b.build(s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&s.tmp.path().join("leave.paused"), 60).await;
    revoke_pi_local(s).await;
    std::fs::write(&pause, "").unwrap();
    wait_log(s, &job.id, QUEUE_REFUSED, 60).await;
    (d, job)
}

/// AB-4852: a queued job whose token the server refuses (401) at the lease
/// check on leaving the queue stays queued, with one warning, and one log
/// line, that names the 401 and where the token is corrected, however many
/// checks it refuses. Once the token works again the warning goes and the
/// job starts: the restored token stands for a temporary 401, since the
/// server never accepts a revoked token again (for that, see
/// `a_queued_job_keeps_its_token_after_a_new_one_in_the_variable`).
#[tokio::test]
async fn a_queued_job_whose_token_is_refused_says_so_once_and_waits() {
    let s = setup().await;
    let (d, job) = queued_and_refused(&s).await;
    // The queue checks once a second: let several checks be refused.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let st = state(&s, &job.id);
    assert_eq!(st["phase"], "queued", "{st}");
    assert!(!job_dir(&s, &job.id).join("started").exists());
    let refused = warnings_with(&s, &job.id, "refused the token");
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(refused[0].starts_with(QUEUE_REFUSED), "{}", refused[0]);
    assert_eq!(
        refused[0],
        format!("{QUEUE_REFUSED}{QUEUE_KEEPS}{ENV_ADVICE}{QUEUE_THEN}")
    );
    let text = std::fs::read_to_string(ctl(&s, &job.id).join("supervisor.log")).unwrap();
    assert_eq!(text.matches(QUEUE_REFUSED).count(), 1, "{text}");
    for text in [&st.to_string(), &text] {
        assert!(!text.contains(&s.token), "a token in a message");
        assert!(!text.contains("did not respond"), "{text}");
    }
    // The token works again: the warning goes and the job leaves the queue.
    restore_pi_local(&s).await;
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    assert!(warnings_with(&s, &job.id, "refused the token").is_empty());
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    let j = wait_done(&d, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
}

/// AB-4852: a queued job acts with the token it was dispatched with. A new
/// token in the variable and a new client leave it queued, with its warning
/// that says to cancel it and dispatch again. A cancel ends it without the
/// warning, which says that it stays queued, and its error names the 401.
#[tokio::test]
async fn a_queued_job_keeps_its_token_after_a_new_one_in_the_variable() {
    let s = setup().await;
    let (_d, job) = queued_and_refused(&s).await;
    let (_, fresh) = s
        .svc
        .create_token_with(
            "alice",
            Some("pi-local"),
            "",
            ActorSettings {
                can_accept: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let mut b = D::new(gated(&s));
    b.extra_env.push(("WORKER_TOKEN".into(), fresh.clone()));
    let d2 = b.build(&s);
    let _ = d2.job(&job.id).await.unwrap();
    // The queue checks once a second: let several checks be refused.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let st = state(&s, &job.id);
    assert_eq!(st["phase"], "queued", "{st}");
    assert!(!job_dir(&s, &job.id).join("started").exists());
    let refused = warnings_with(&s, &job.id, "refused the token");
    assert_eq!(
        refused,
        vec![format!(
            "{QUEUE_REFUSED}{QUEUE_KEEPS}{ENV_ADVICE}{QUEUE_THEN}"
        )]
    );
    d2.cancel(&job.id).await.unwrap();
    wait_done(&d2, &job.id, 120).await;
    let st = state(&s, &job.id);
    assert_eq!(st["end"], "canceled", "{st}");
    assert!(warnings_with(&s, &job.id, QUEUE_REFUSED).is_empty(), "{st}");
    let error = st["job"]["error"].as_str().unwrap();
    assert!(error.contains("HTTP 401"), "{error}");
    let log = std::fs::read_to_string(ctl(&s, &job.id).join("supervisor.log")).unwrap();
    for text in [&st.to_string(), &log] {
        assert!(!text.contains(&s.token), "a token in a message");
        assert!(!text.contains(&fresh), "a token in a message");
    }
}

/// AB-4852: a kept release whose lease check gets a 401 says that the
/// token was refused, not that the server did not respond, and is kept.
#[tokio::test]
async fn a_kept_release_whose_token_is_refused_says_so() {
    use autobahn_client::supervisor::{
        PendingRelease, complete_pending_release, pending_release_in,
    };
    use autobahn_client::tracker::RetryPolicy;
    let mut s = setup().await;
    let proxy = behind_proxy(&mut s).await;
    let id = job_with_a_kept_release(&s, &proxy).await;
    proxy.restart().await;
    revoke_pi_local(&s).await;
    let c = ctl(&s, &id);
    let file = pending_release_in(&c);
    let p: PendingRelease = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let policy = RetryPolicy {
        first_delay: Duration::from_millis(50),
        max_delay: Duration::from_millis(100),
        budget: Duration::from_millis(500),
    };
    let t = Tracker::with_policy(&s.base, &s.token, policy);
    let e = complete_pending_release(&t, &c, &p).await.unwrap_err();
    let e = format!("{e:#}");
    assert!(
        e.starts_with("the lease check: the server refused the token (HTTP 401); kept: "),
        "{e}"
    );
    assert!(!e.contains("no response"), "{e}");
    assert!(!e.contains(&s.token), "a token in the error");
    assert!(file.is_file());
}

/// AB-4852: every recovery clears `token_refused` when it starts, so one
/// that dies before it gets an answer leaves no advice of an earlier owner
/// in the `supervisor_gone` notice.
#[tokio::test]
async fn a_recovery_that_dies_clears_an_earlier_refused_token() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = finished_without_owner(&s, &d).await;
    revoke_pi_local(&s).await;
    let mut b = D::new(gated(&s));
    b.hooks.retry_budget_ms = Some(1000);
    b.hooks.retry_first_delay_ms = Some(50);
    let d2 = b.build(&s);
    d2.job(&job.id).await.unwrap();
    wait_lock_free(&s, &job.id, 120).await;
    assert!(state(&s, &job.id)["token_refused"].is_string());
    assert!(gone_notice(&s).contains("refused the token"));
    // The next recovery pauses after it started, and is killed there.
    let pause = s.tmp.path().join("pause");
    let mut b = D::new(gated(&s));
    b.hooks.pause = Some(("before_kill".into(), pause.clone()));
    let d3 = b.build(&s);
    find_until_paused(&d3, &s, &job.id, 30).await;
    kill(owner_pid(&s, &job.id), libc::SIGKILL);
    wait_lock_free(&s, &job.id, 120).await;
    let st = state(&s, &job.id);
    assert!(st["token_refused"].is_null(), "{st}");
    let notice = gone_notice(&s);
    assert!(!notice.contains("refused the token"), "{notice}");
    assert!(!notice.contains("client.toml"), "{notice}");
}

/// Wait until the paused marker of `pause` appears, asking `d` for job `id`
/// meanwhile so a finder starts its recovery.
async fn until_paused(d: &Dispatcher, s: &Setup, id: &str, pause: &Path) {
    let paused = PathBuf::from(format!("{}.paused", pause.display()));
    let t = std::time::Instant::now();
    while !paused.exists() {
        if t.elapsed() >= Duration::from_secs(30) {
            let report = job_report(&s.tmp.path().join("state"), id);
            panic!("{} did not appear{report}", paused.display());
        }
        let _ = d.job(id).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// AB-4852: a 401 at the side-branch handoff of the stop path, and of a
/// recovery from `stopping`, keeps the refused-token flag through
/// `NoAnswer::during`: the warning names the 401 and client.toml, and
/// `token_refused` is set.
#[tokio::test]
async fn a_token_refused_at_the_stop_paths_side_handoffs_is_named() {
    let s = setup().await;
    let pause = s.tmp.path().join("pause");
    let mut b = D::new(gated(&s));
    b.hooks.pause = Some(("before_side_handoff".into(), pause.clone()));
    b.hooks.retry_budget_ms = Some(1000);
    b.hooks.retry_first_delay_ms = Some(50);
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    // The lease is lost: swept, and the task changed since.
    sweep_leases(&s).await;
    edit_body(&s).await;
    kill(owner_pid(&s, &job.id), libc::SIGTERM);
    wait_file(&s.tmp.path().join("pause.paused"), 30).await;
    revoke_pi_local(&s).await;
    std::fs::write(&pause, "").unwrap();
    wait_lock_free(&s, &job.id, 30).await;
    let check = |what: &str, phase: &str| {
        let st = state(&s, &job.id);
        assert_eq!(st["phase"], phase, "{st}");
        assert!(
            phase == "stopping" || st["recovering_from"] == "stopping",
            "{st}"
        );
        assert_eq!(st["side_branch"]["pushed"], true, "{st}");
        let ws = warnings_with(&s, &job.id, what);
        assert_eq!(ws.len(), 1, "{st}");
        assert!(
            ws[0].starts_with(&format!(
                "the server refused the token before {what} (HTTP 401); {ENV_ADVICE}; the next \
                 recovery retries (the side-branch handoff: "
            )),
            "{}",
            ws[0]
        );
        let tr = st["token_refused"].as_str().unwrap();
        assert!(ws[0].starts_with(tr), "{} / {tr}", ws[0]);
        assert!(!st.to_string().contains(&s.token), "a token in the state");
    };
    check("the stop path finished", "stopping");
    // A recovery from `stopping` gets an answer to whoami, then a 401 at
    // its own side-branch handoff.
    restore_pi_local(&s).await;
    let pause2 = s.tmp.path().join("pause2");
    let mut b = D::new(gated(&s));
    b.hooks.pause = Some(("before_side_handoff".into(), pause2.clone()));
    b.hooks.retry_budget_ms = Some(1000);
    b.hooks.retry_first_delay_ms = Some(50);
    let d2 = b.build(&s);
    until_paused(&d2, &s, &job.id, &pause2).await;
    revoke_pi_local(&s).await;
    std::fs::write(&pause2, "").unwrap();
    wait_lock_free(&s, &job.id, 30).await;
    check("recovery from stopping finished", "recovering");
    let notice = gone_notice(&s);
    assert!(notice.contains(ENV_ADVICE), "{notice}");
}

/// Dispatch a gated job, stop the server, let the worker finish, and wait
/// for the job to end with its release kept. Returns the job id.
async fn job_with_a_kept_release(s: &Setup, proxy: &proxy::Proxy) -> String {
    job_with_a_kept_release_by(s, proxy, gated(s)).await
}

async fn job_with_a_kept_release_by(s: &Setup, proxy: &proxy::Proxy, w: WorkerConfig) -> String {
    keep_a_release(s, proxy, w, true).await
}

/// `job_with_a_kept_release_by`; with `wait_lock`, it also waits for the
/// job's supervisor lock to be free. A running client takes that lock to try
/// the kept release, so a test with one running does not wait for it.
async fn keep_a_release(
    s: &Setup,
    proxy: &proxy::Proxy,
    w: WorkerConfig,
    wait_lock: bool,
) -> String {
    let mut d = D::new(w);
    d.hooks.retry_first_delay_ms = Some(50);
    d.hooks.retry_budget_ms = Some(500);
    // Stage 2 keeps no release; this makes the file a stage-1 owner left.
    d.hooks.stage1_keep_release = true;
    let d = d.build(s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let jd = job_dir(s, &job.id);
    wait_file(&jd.join("started"), 30).await;
    proxy.stop().await;
    std::fs::write(jd.join("go"), "").unwrap();
    let done = wait_done(&d, &job.id, 180).await;
    let err = done.error.clone().unwrap_or_default();
    assert!(err.contains("unreachable for"), "{err}");
    assert!(err.contains("release.pending.json"), "{err}");
    let ctl = ctl(s, &job.id);
    // `done` is written before the supervisor exits, and a client start
    // skips a control directory whose lock stays held for RESUME_LOCK_WAIT.
    let t0 = std::time::Instant::now();
    while wait_lock
        && autobahn_client::procs::try_lock_existing(&ctl.join("supervisor.lock"))
            .unwrap()
            .is_none()
    {
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "the lock stayed held"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(ctl.join("release.pending.json").is_file());
    assert!(ctl.join("attempt.pending.json").is_file());
    assert_eq!(state(s, &job.id)["released"], false);
    job.id
}

/// AB-3773: a stopped proxy refuses connections, as a server that has
/// exited does, and holds its port, so a concurrent test's server cannot
/// bind it and answer a retried call with a 401 for the unknown token.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_stopped_proxy_refuses_connections_and_holds_its_port() {
    let p = proxy::Proxy::start("http://127.0.0.1:1").await;
    let addr: std::net::SocketAddr = p.url().trim_start_matches("http://").parse().unwrap();
    p.stop().await;
    let e = tokio::net::TcpStream::connect(addr).await.unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::ConnectionRefused, "{e}");
    // The port stays owned: a bind without SO_REUSEADDR is refused. (A
    // test's bind of "127.0.0.1:0" cannot be steered here; Linux's
    // ephemeral allocation skips an owned port, measured at 0 collisions
    // in 50,000 such binds with 2,000 ports held. An explicit bind with
    // SO_REUSEADDR could share the port, but no test binds another's
    // address on purpose.)
    let held = tokio::net::TcpSocket::new_v4().unwrap();
    let e = held.bind(addr).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse, "{e}");
    p.restart().await;
    // Listening again: a connection is accepted.
    tokio::net::TcpStream::connect(addr).await.unwrap();
    p.stop().await;
    let held = tokio::net::TcpSocket::new_v4().unwrap();
    let e = held.bind(addr).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse, "{e}");
}

#[tokio::test]
async fn a_release_that_fails_past_its_budget_is_completed_at_the_next_client_start() {
    let mut s = setup().await;
    let proxy = behind_proxy(&mut s).await;
    let id = job_with_a_kept_release(&s, &proxy).await;
    // Nothing reached the server.
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "in_progress");
    proxy.restart().await;
    let d = D::new(gated(&s)).build(&s);
    let done = d.resume_pending_releases().await;
    assert_eq!(done.len(), 1, "{done:?}");
    assert!(d.resume_pending_releases().await.is_empty());
    let ids = d.resume_pending_attempts().await;
    assert_eq!(ids.len(), 1);
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    let h = t["latest_handoff"].clone();
    assert!(h["body"].as_str().unwrap().contains("## Done\nwork"), "{h}");
    assert_eq!(h["code"]["commit"], remote_tip(&s, "task/web-1"));
    let a = attempts(&s, "WEB-1").await;
    assert_eq!(a.len(), 1);
    // The attempt points at the handoff the later release recorded, and says
    // the worker succeeded: the release was the only failure (AB-97).
    assert_eq!(
        a[0].handoff_id.as_deref(),
        h["id"].as_str(),
        "{:?}",
        a[0].handoff_id
    );
    assert!(a[0].handoff_id.is_some());
    assert_eq!(
        a[0].outcome,
        autobahn_server::model::AttemptOutcome::Succeeded,
        "{:?}",
        a[0].error
    );
    assert_eq!(a[0].error, None);
    let st = state(&s, &id);
    assert_eq!(st["released"], true);
    assert!(!ctl(&s, &id).join("release.pending.json").exists());
}

/// Start a second server over the setup's database, as the server process
/// is after a restart (it has none of the first one's MCP sessions), and
/// point `proxy` at it.
async fn restart_server_behind(s: &Setup, proxy: &proxy::Proxy) {
    let svc = Service::open(&format!(
        "sqlite://{}",
        s.tmp.path().join("db.sqlite").display()
    ))
    .await
    .unwrap();
    let app = api::router(
        svc,
        api::Config {
            allowed_hosts: vec![],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: vec![],
            researcher_url: None,
            researcher_token: None,
            web_auth: None,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    proxy.restart_to(&url).await;
}

/// AB-100: a release kept while a client process is running is sent by that
/// client once the server is back, with no client start, and the task ends
/// in `review`.
#[tokio::test]
async fn a_running_client_completes_a_release_kept_after_it_started() {
    let mut s = setup().await;
    let proxy = behind_proxy(&mut s).await;
    let cfg = client_toml(&s);
    let mut client = McpProc::start_env_vars(
        &s,
        &cfg,
        &[("AUTOBAHN_TEST_PENDING_RELEASE_EVERY_MS", "200")],
    )
    .await;
    // The client's start-up resume has nothing to do; let it finish before
    // there is a kept release.
    let _ = client.call("list_workers", json!({})).await;
    let id = keep_a_release(&s, &proxy, gated(&s), false).await;
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "in_progress");
    restart_server_behind(&s, &proxy).await;
    let t0 = std::time::Instant::now();
    while ctl(&s, &id).join("release.pending.json").exists()
        || attempts(&s, "WEB-1").await.is_empty()
    {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the running client did not send the kept release"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    let h = t["latest_handoff"].clone();
    assert!(h["body"].as_str().unwrap().contains("## Done\nwork"), "{h}");
    let a = attempts(&s, "WEB-1").await;
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].handoff_id.as_deref(), h["id"].as_str());
    assert_eq!(state(&s, &id)["released"], true);
    client.stdin = None;
    let _ = client.child.wait().await;
}

/// A kept release whose earlier try was applied and lost its response: the
/// lease check fails on the job's own `task_released`, and the completion
/// reports the release as already made.
#[tokio::test]
async fn a_kept_release_already_applied_is_reported_as_released() {
    let mut s = setup().await;
    let proxy = behind_proxy(&mut s).await;
    let id = job_with_a_kept_release(&s, &proxy).await;
    proxy.restart().await;
    // Apply the kept release as the job's worker, as a try whose response
    // was lost would have.
    let pending: Value =
        serde_json::from_slice(&std::fs::read(ctl(&s, &id).join("release.pending.json")).unwrap())
            .unwrap();
    let t = Tracker::new(&s.base, &s.token);
    let _: Value = t
        .call(
            "release_task",
            json!({ "task": "WEB-1", "state": pending["state"], "handoff": pending["handoff"] }),
        )
        .await
        .unwrap();
    let d = D::new(gated(&s)).build(&s);
    let done = d.resume_pending_releases().await;
    assert_eq!(done.len(), 1, "{done:?}");
    assert!(done[0].contains("already released"), "{done:?}");
    assert!(!ctl(&s, &id).join("release.pending.json").exists());
    assert!(!ctl(&s, &id).join("release.rejected.json").exists());
    assert_eq!(state(&s, &id)["released"], true);
    assert_eq!(d.resume_pending_attempts().await.len(), 1);
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    let a = attempts(&s, "WEB-1").await;
    assert_eq!(
        a[0].handoff_id.as_deref(),
        t["latest_handoff"]["id"].as_str()
    );
    assert_eq!(
        a[0].outcome,
        autobahn_server::model::AttemptOutcome::Succeeded,
        "{:?}",
        a[0].error
    );
}

/// Take `lock`, fork a child that keeps the copied descriptor for `ms`, then
/// drop this process's descriptor, so the child alone holds the lock, as a
/// child forked between a lock and its release does until its exec. Returns
/// the child's pid.
fn held_by_a_forked_child(lock: &Path, ms: u32) -> libc::pid_t {
    // Another test's child can hold a copy of this lock for a moment, the
    // race this helper reproduces.
    let t0 = std::time::Instant::now();
    let f = loop {
        if let Some(f) = autobahn_client::procs::try_lock_existing(lock).unwrap() {
            break f;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "the lock stayed held"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let keep = std::os::fd::AsRawFd::as_raw_fd(&f);
    // SAFETY: the child calls only getdtablesize (a read of a limit) and
    // close, poll and _exit (async-signal-safe in POSIX) before it exits. It
    // closes the other descriptors it inherited (up to 4096), so it holds no
    // other test's locks or pipe ends while it waits.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        unsafe {
            for fd in 3..libc::getdtablesize().min(4096) {
                if fd != keep {
                    libc::close(fd);
                }
            }
            libc::poll(std::ptr::null_mut(), 0, ms as i32);
            libc::_exit(0);
        }
    }
    assert!(pid > 0, "fork: {}", std::io::Error::last_os_error());
    drop(f);
    assert!(
        autobahn_client::procs::try_lock_existing(lock)
            .unwrap()
            .is_none(),
        "the child does not hold the lock"
    );
    pid
}

fn reap(pid: libc::pid_t) {
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
}

/// AB-96: a client start takes a job whose lock a child forked from the
/// client holds for a moment, in both resumes.
#[tokio::test]
async fn client_start_resumes_wait_for_a_lock_a_forked_child_holds() {
    let mut s = setup().await;
    let proxy = behind_proxy(&mut s).await;
    let id = job_with_a_kept_release(&s, &proxy).await;
    proxy.restart().await;
    let d = D::new(gated(&s)).build(&s);
    let lock = ctl(&s, &id).join("supervisor.lock");
    let child = held_by_a_forked_child(&lock, 100);
    let done = d.resume_pending_releases().await;
    reap(child);
    assert_eq!(done.len(), 1, "{done:?}");
    let child = held_by_a_forked_child(&lock, 100);
    let ids = d.resume_pending_attempts().await;
    reap(child);
    assert_eq!(ids.len(), 1, "{ids:?}");
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
}

/// AB-97: a worker that exits 0 without writing a handoff, whose release ran
/// out of budget. The kept release carries a generated handoff, so the
/// attempt gets no handoff_id, but the release was the job's only failure,
/// so the attempt is `succeeded`, as the in-job release would have made it.
#[tokio::test]
async fn a_kept_release_of_a_worker_with_no_handoff_file_uploads_a_succeeded_attempt() {
    let mut s = setup().await;
    let proxy = behind_proxy(&mut s).await;
    let no_handoff = GATED.replace(
        "printf '## Goal\\nx\\n## Done\\nwork\\nUNPRINTED-LINE\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n",
        "",
    );
    assert_ne!(no_handoff, GATED);
    let w = worker(&script(
        &s,
        "no-handoff.sh",
        &no_handoff.replace("SLEEPER", &sleeper_sh()),
    ));
    let id = job_with_a_kept_release_by(&s, &proxy, w).await;
    let pending: Value =
        serde_json::from_slice(&std::fs::read(ctl(&s, &id).join("release.pending.json")).unwrap())
            .unwrap();
    assert_eq!(pending["workers_handoff"], false, "{pending}");
    assert_eq!(pending["worker_succeeded"], true, "{pending}");
    proxy.restart().await;
    let d = D::new(gated(&s)).build(&s);
    assert_eq!(d.resume_pending_releases().await.len(), 1);
    assert_eq!(d.resume_pending_attempts().await.len(), 1);
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    let a = attempts(&s, "WEB-1").await;
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].handoff_id, None);
    assert_eq!(
        a[0].outcome,
        autobahn_server::model::AttemptOutcome::Succeeded,
        "{:?}",
        a[0].error
    );
    assert_eq!(a[0].error, None);
}

/// AB-97: a client start whose kept release gets no response does not
/// upload the attempt that release would rewrite. The next start makes the
/// release, then uploads the rewritten attempt, once.
#[tokio::test]
async fn an_attempt_waits_for_its_kept_release_when_the_release_gets_no_response() {
    let mut s = setup().await;
    let proxy = behind_proxy(&mut s).await;
    let id = job_with_a_kept_release(&s, &proxy).await;
    // The server is still unreachable: the release's lease check gets no
    // response and the file stays.
    let mut b = D::new(gated(&s));
    b.hooks.retry_first_delay_ms = Some(50);
    b.hooks.retry_budget_ms = Some(500);
    let d = b.build(&s);
    assert!(d.resume_pending_releases().await.is_empty());
    assert!(ctl(&s, &id).join("release.pending.json").is_file());
    // The server comes back before this start's attempt upload.
    proxy.restart().await;
    assert!(d.resume_pending_attempts().await.is_empty());
    assert!(attempts(&s, "WEB-1").await.is_empty());
    assert!(ctl(&s, &id).join("attempt.pending.json").is_file());
    // The next start.
    assert_eq!(d.resume_pending_releases().await.len(), 1);
    assert_eq!(d.resume_pending_attempts().await.len(), 1);
    let h = task(&s, "WEB-1").await["latest_handoff"].clone();
    let a = attempts(&s, "WEB-1").await;
    assert_eq!(a.len(), 1);
    assert!(a[0].handoff_id.is_some());
    assert_eq!(a[0].handoff_id.as_deref(), h["id"].as_str());
    assert_eq!(
        a[0].outcome,
        autobahn_server::model::AttemptOutcome::Succeeded
    );
}

/// `resume_pending_releases` takes the token from client.toml as it is now.
/// With the start-up token the release is rejected and the task stays
/// `in_progress`.
#[tokio::test]
async fn release_resumption_uses_a_token_rotated_after_start() {
    let mut s = setup().await;
    let proxy = behind_proxy(&mut s).await;
    job_with_a_kept_release(&s, &proxy).await;
    proxy.restart().await;
    let d = rotated_after_start(&s);
    let done = d.resume_pending_releases().await;
    assert_eq!(done.len(), 1, "{done:?}");
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
}

#[tokio::test]
async fn a_kept_release_whose_lease_was_swept_writes_the_handoff() {
    let mut s = setup().await;
    let proxy = behind_proxy(&mut s).await;
    let id = job_with_a_kept_release(&s, &proxy).await;
    expire_leases(&s).await;
    s.svc.sweep_expired_leases().await.unwrap();
    proxy.restart().await;
    let d = D::new(gated(&s)).build(&s);
    assert_eq!(d.resume_pending_releases().await.len(), 1);
    let t = task(&s, "WEB-1").await;
    // The sweeper put the task back; the job's handoff is on it.
    assert_eq!(t["task"]["state"], "ready");
    let h = t["latest_handoff"].clone();
    assert!(h["body"].as_str().unwrap().contains("## Done\nwork"), "{h}");
    assert_eq!(h["code"]["commit"], remote_tip(&s, "task/web-1"));
    assert_eq!(state(&s, &id)["handoff_written"], true);
    assert!(!ctl(&s, &id).join("release.pending.json").exists());
    // `write_handoff` returns the handoff, and the attempt records its id.
    assert_eq!(d.resume_pending_attempts().await.len(), 1);
    let a = attempts(&s, "WEB-1").await;
    assert_eq!(a.len(), 1);
    assert!(a[0].handoff_id.is_some());
    assert_eq!(a[0].handoff_id.as_deref(), h["id"].as_str());
    assert_eq!(
        a[0].outcome,
        autobahn_server::model::AttemptOutcome::Succeeded
    );
}

#[path = "support/proxy.rs"]
mod proxy;

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

#[path = "../../../test-support/write_exe.rs"]
mod write_exe;

/// A supervisor that dies after stopping a claude-stream-json worker past
/// its final result, before the handoff body is saved, has recovery say in
/// the handoff that the worker was stopped after its result (AB-110).
#[tokio::test]
async fn recovery_after_a_stop_after_result_says_so_in_the_handoff() {
    let s = setup().await;
    let mut w = worker(&script(
        &s,
        "alive.sh",
        r###"printf '## Goal\nfinish\n## Done\nwrote nothing\n' > "$AUTOBAHN_HANDOFF_PATH"
printf '{"type":"result","subtype":"success","is_error":false}\n'
sleep 300"###,
    ));
    w.agent = "claude-code".into();
    w.trajectory_format = Some("claude-stream-json".into());
    w.trajectory_stdout = true;
    let p = s.tmp.path().join("pause");
    let mut b = D::new(w);
    b.hooks.pause = Some(("in_finishing".into(), p.clone()));
    b.hooks.progress_every_ms = Some(200);
    b.hooks.result_grace_ms = Some(500);
    b.hooks.term_grace_ms = Some(10_000);
    let d = b.build(&s);
    let d2 = D::new(quick(&s)).build(&s);
    let dd = d.clone();
    let repo = s.repo.clone();
    let h = tokio::spawn(async move { dd.dispatch("WEB-1", "pi-local", &repo).await });
    wait_file(&s.tmp.path().join("pause.paused"), 30).await;
    let id = only_job(&s);
    let st = state(&s, &id);
    assert_eq!(st["job"]["stopped_after_result"], true, "{st}");
    assert!(st["finish_input"]["body"].is_null(), "{st}");
    let pid = owner_pid(&s, &id);
    kill(pid, libc::SIGKILL);
    assert!(wait_gone(pid, 5).await, "supervisor {pid} survived SIGKILL");
    let _ = h.await;
    d2.job(&id).await.unwrap();
    let j = wait_done(&d2, &id, 60).await;
    // Stage 2: the dead supervisor recorded `finish_input`, so the job keeps
    // its real outcome (S14 question 2).
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    let t = task(&s, "WEB-1").await;
    let body = t["latest_handoff"]["body"].as_str().unwrap();
    assert!(
        body.contains("The worker was stopped after its final result event"),
        "{body}"
    );
    assert!(body.contains("wrote nothing"), "{body}");
}

/// A supervisor that stopped a worker after its final result and then waits
/// forever in `finishing` (here, a pause whose file never appears, as when
/// the test that set it died) kills itself once `after_worker_limit` passes,
/// and recovery ends the job (AB-126). Before the backstop such a
/// supervisor ran for 17 h holding the job's locks.
#[tokio::test]
async fn a_supervisor_stuck_in_finishing_is_killed_at_its_limit() {
    let s = setup().await;
    let mut w = worker(&script(
        &s,
        "alive.sh",
        r###"printf '## Goal\nfinish\n## Done\nwrote nothing\n' > "$AUTOBAHN_HANDOFF_PATH"
printf '{"type":"result","subtype":"success","is_error":false}\n'
sleep 300"###,
    ));
    w.agent = "claude-code".into();
    w.trajectory_format = Some("claude-stream-json".into());
    w.trajectory_stdout = true;
    let mut b = D::new(w);
    // Never created: the supervisor waits at the pause until the limit.
    b.hooks.pause = Some(("in_finishing".into(), s.tmp.path().join("pause")));
    b.hooks.progress_every_ms = Some(200);
    b.hooks.result_grace_ms = Some(0);
    b.hooks.term_grace_ms = Some(10_000);
    b.hooks.after_worker_limit_ms = Some(2_000);
    let d = b.build(&s);
    let d2 = D::new(quick(&s)).build(&s);
    let dd = d.clone();
    let repo = s.repo.clone();
    let h = tokio::spawn(async move { dd.dispatch("WEB-1", "pi-local", &repo).await });
    wait_file(&s.tmp.path().join("pause.paused"), 30).await;
    let id = only_job(&s);
    let st = state(&s, &id);
    assert_eq!(st["phase"], "finishing", "{st}");
    assert_eq!(st["job"]["stopped_after_result"], true, "{st}");
    let pid = owner_pid(&s, &id);
    let killed = wait_gone(pid, 30).await;
    if !killed {
        kill(pid, libc::SIGKILL);
    }
    assert!(
        killed,
        "supervisor {pid} still waiting in finishing after its limit"
    );
    let log = std::fs::read_to_string(ctl(&s, &id).join("supervisor.log")).unwrap();
    assert!(log.contains("did not end within 2 s"), "{log}");
    let _ = h.await;
    d2.job(&id).await.unwrap();
    let j = wait_done(&d2, &id, 60).await;
    // Stage 2: recovery runs `finish` from the recorded `finish_input`, so
    // the job keeps its real outcome; the limit is named in a warning.
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    assert!(
        j.warnings
            .iter()
            .any(|w| w.contains("killed by its after-worker limit (2 s)")),
        "{j:?}"
    );
    let t = task(&s, "WEB-1").await;
    let body = t["latest_handoff"]["body"].as_str().unwrap();
    assert!(body.contains("wrote nothing"), "{body}");
    assert!(
        body.contains("killed by its after-worker limit (2 s)"),
        "{body}"
    );
}

/// A supervisor whose `owner_pid` hook names a process that has gone kills
/// its worker's group and itself, so a test binary ended by a signal leaves
/// no `run-job` process behind (AB-126).
#[tokio::test]
async fn a_supervisor_dies_with_its_test_owner() {
    let s = setup().await;
    let w = worker(&script(&s, "long.sh", "sleep 300"));
    let mut owner = Command::new("sleep").arg("60").spawn().unwrap();
    let mut b = D::new(w);
    b.hooks.owner_pid = Some(owner.id() as i32);
    let d = b.build(&s);
    let dd = d.clone();
    let repo = s.repo.clone();
    let h = tokio::spawn(async move { dd.dispatch("WEB-1", "pi-local", &repo).await });
    let t = std::time::Instant::now();
    let id = loop {
        if let Ok(rd) = std::fs::read_dir(s.tmp.path().join("state/supervisors")) {
            let ids: Vec<String> = rd
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| !n.starts_with('.'))
                .collect();
            if let [id] = ids.as_slice()
                && std::fs::read(ctl(&s, id).join("state.json"))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                    .is_some_and(|v| v["worker"]["exec_ok"] == true)
            {
                break id.clone();
            }
        }
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "the worker did not start"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let st = state(&s, &id);
    let sup = owner_pid(&s, &id);
    let worker_pid = st["worker"]["pid"].as_i64().unwrap() as i32;
    assert!(!gone(sup) && !gone(worker_pid), "{st}");
    owner.kill().unwrap();
    owner.wait().unwrap();
    let sup_gone = wait_gone(sup, 10).await;
    let worker_gone = wait_gone(worker_pid, 10).await;
    for p in [sup, worker_pid] {
        kill(p, libc::SIGKILL);
    }
    assert!(sup_gone, "supervisor {sup} outlived its owner");
    assert!(
        worker_gone,
        "worker {worker_pid} outlived the supervisor's owner"
    );
    let _ = h.await;
}

// ---------------------------------------------------------------------------
// Job directories (docs/design.md, "Job directories"): build output and
// scratch removed at job end, and the retention sweep (`gc`).

/// A worker that commits work, leaves build output in the worktree and in
/// `$CARGO_TARGET_DIR`, scratch in the job directory and a trajectory file,
/// then exits with `$1` (0 or 3).
const BUILDER: &str = r#"
echo work > work.txt
git add work.txt
git commit -q -m work
mkdir -p target/debug node_modules/pkg "$CARGO_TARGET_DIR/debug"
echo obj > target/debug/obj
echo pkg > node_modules/pkg/index.js
echo bin > "$CARGO_TARGET_DIR/debug/bin"
mkdir -p "$AUTOBAHN_JOB_DIR/scratch/clone" "$AUTOBAHN_JOB_DIR/rk"
echo s > "$AUTOBAHN_JOB_DIR/scratch/clone/file"
echo r > "$AUTOBAHN_JOB_DIR/rk/file"
echo loose > "$AUTOBAHN_JOB_DIR/mutate.py"
echo "$CARGO_TARGET_DIR" > "$AUTOBAHN_JOB_DIR/trajectory/cargo-target"
printf '## Goal\nb\n## Done\nbuilt\n' > "$AUTOBAHN_HANDOFF_PATH"
exit EXIT
"#;

/// Ignore `target/` and `node_modules/` in the test repository, as a Rust
/// or Node project does.
fn ignore_build_dirs(s: &Setup) {
    std::fs::write(s.repo.join(".gitignore"), "target/\nnode_modules/\n").unwrap();
    git(&s.repo, &["add", ".gitignore"]);
    git(&s.repo, &["commit", "-q", "-m", "ignore build output"]);
    git(&s.repo, &["push", "-q", "origin", "main"]);
}

async fn builder_job(s: &Setup, exit: i32) -> (Arc<Dispatcher>, autobahn_client::dispatch::Job) {
    let body = BUILDER.replace("EXIT", &exit.to_string());
    let d = D::new(worker(&script(s, &format!("builder{exit}.sh"), &body))).build(s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let j = wait_done(&d, &job.id, 60).await;
    (d, j)
}

fn gc_options(now_ms: u64) -> autobahn_client::gc::Options {
    autobahn_client::gc::Options {
        dry_run: false,
        now_ms,
        worktree_retention: Duration::from_secs(3 * 86_400),
        job_dir_retention: Duration::from_secs(14 * 86_400),
        // The tests from before rule 7 count on a job directory staying
        // until `job_dir_retention`; the rule 7 tests set their own.
        uploaded_retention: Duration::from_secs(14 * 86_400),
        build_dirs: vec!["target".into(), "node_modules".into(), ".venv".into()],
        measure_kept: false,
    }
}

const DAY_MS: u64 = 86_400_000;

fn ended_ms(s: &Setup, id: &str) -> u64 {
    state(s, id)["ended_at_ms"].as_u64().expect("ended_at_ms")
}

/// Wait up to 10 s until no process has its working directory under the
/// state directory's `jobs/`: a `git commit` in a test can leave a
/// detached `git gc --auto` there for a moment, and the sweep correctly
/// leaves a directory in use alone.
async fn wait_jobs_unused(s: &Setup) {
    let jobs = s.tmp.path().join("state/jobs");
    for _ in 0..200 {
        match autobahn_client::procs::pids_with_cwd_under(&jobs) {
            Ok(p) if !p.is_empty() => tokio::time::sleep(Duration::from_millis(50)).await,
            _ => return,
        }
    }
}

/// Sweep once no process is in a job directory (giving up after 10 s), and
/// again while it keeps a job for a held supervisor lock (see
/// [`sweep_now_unlocked`]).
async fn sweep(s: &Setup, opts: &autobahn_client::gc::Options) -> autobahn_client::gc::Report {
    wait_jobs_unused(s).await;
    sweep_now_unlocked(s, opts).await
}

/// [`sweep_now`], repeated for up to 10 s while the report keeps a job
/// because its supervisor lock is held. A supervisor writes `done` before
/// it exits and drops the lock. And while this process holds a lock (a
/// dispatcher checking a job, a sweep, a test), a child that another test
/// thread forks holds it until it calls `exec`: `pre_exec` spawns fork,
/// and the descriptor is close-on-exec
/// (AB-128). A sweep that finds a job's lock held leaves that job alone, so
/// repeating it changes nothing for that job; what earlier passes of a real
/// sweep removed is carried into the returned report.
async fn sweep_now_unlocked(
    s: &Setup,
    opts: &autobahn_client::gc::Options,
) -> autobahn_client::gc::Report {
    let t0 = std::time::Instant::now();
    let mut removed = Vec::new();
    loop {
        let mut r = sweep_now(s, opts).await;
        let held = r.kept().any(|i| i.reason == autobahn_client::gc::LOCK_HELD);
        if !held || t0.elapsed() >= Duration::from_secs(10) {
            r.items.splice(0..0, removed);
            return r;
        }
        if !opts.dry_run {
            removed.extend(r.removed().cloned());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// One sweep, with none of [`sweep`]'s waits or retries.
async fn sweep_now(s: &Setup, opts: &autobahn_client::gc::Options) -> autobahn_client::gc::Report {
    let layout = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state"));
    autobahn_client::gc::sweep(&layout, opts).await
}

fn removed_paths(r: &autobahn_client::gc::Report) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = r.removed().map(|i| i.path.clone()).collect();
    v.sort();
    v
}

fn worktree_listed(s: &Setup, wt: &Path) -> bool {
    let list = git(&s.repo, &["worktree", "list", "--porcelain"]);
    let real = wt.canonicalize().unwrap_or_else(|_| wt.to_path_buf());
    list.lines().any(|l| {
        l.strip_prefix("worktree ")
            .is_some_and(|p| Path::new(p) == wt || Path::new(p) == real)
    })
}

/// Build output and worker scratch are removed when a job ends, on success
/// and on failure; what an attempt or recovery reads stays.
#[tokio::test]
async fn a_job_end_removes_build_output_and_scratch() {
    for exit in [0, 3] {
        let s = setup().await;
        ignore_build_dirs(&s);
        let (_d, j) = builder_job(&s, exit).await;
        let jd = job_dir(&s, &j.id);
        assert_eq!(
            std::fs::read_to_string(jd.join("trajectory/cargo-target"))
                .unwrap()
                .trim(),
            jd.join("target").display().to_string(),
            "CARGO_TARGET_DIR is the job directory's target/"
        );
        for gone in ["target", "scratch", "rk", "mutate.py"] {
            assert!(!jd.join(gone).exists(), "exit {exit}: {gone} is left");
        }
        for kept in [
            "trajectory",
            "worker.log",
            "prompt.txt",
            "hooks",
            "hooks.gitconfig",
        ] {
            assert!(jd.join(kept).exists(), "exit {exit}: {kept} was removed");
        }
        let wt = jd.join("worktree");
        if exit == 0 {
            assert_eq!(j.state, JobState::Succeeded, "{j:?}");
            assert!(!wt.exists(), "a succeeded job's worktree is removed");
        } else {
            assert_eq!(j.state, JobState::Failed, "{j:?}");
            assert!(
                wt.join("work.txt").exists(),
                "a failed job's worktree is kept"
            );
            assert!(
                !wt.join("target").exists(),
                "target/ is left in the kept worktree"
            );
            assert!(!wt.join("node_modules").exists(), "node_modules/ is left");
            assert!(
                j.warnings.iter().any(|w| w.contains("is kept")),
                "{:?}",
                j.warnings
            );
        }
        assert_eq!(attempts(&s, "WEB-1").await.len(), 1, "exit {exit}");
    }
}

/// A failed job's kept worktree is removed once its retention has passed,
/// with its branch, and the whole job directory after the longer one.
#[tokio::test]
async fn gc_removes_a_kept_worktree_after_its_retention() {
    let s = setup().await;
    ignore_build_dirs(&s);
    let (_d, j) = builder_job(&s, 3).await;
    let jd = job_dir(&s, &j.id);
    let wt = jd.join("worktree");
    let ended = ended_ms(&s, &j.id);
    // Within the retention: nothing.
    let r = sweep(&s, &gc_options(ended + 2 * DAY_MS)).await;
    assert!(removed_paths(&r).is_empty(), "{}", r.render());
    assert!(wt.exists());
    // Past it: the worktree, its git entry and its local branch.
    let r = sweep(&s, &gc_options(ended + 4 * DAY_MS)).await;
    assert_eq!(removed_paths(&r), vec![wt.clone()], "{}", r.render());
    assert!(!wt.exists());
    assert!(!worktree_listed(&s, &wt));
    assert!(
        git(&s.repo, &["branch", "--list", &j.branch]).is_empty(),
        "branch {} is left",
        j.branch
    );
    assert!(jd.join("worker.log").exists(), "the job directory stays");
    // Past the job directory's retention: the directory.
    let r = sweep(&s, &gc_options(ended + 15 * DAY_MS)).await;
    assert_eq!(removed_paths(&r), vec![jd.clone()], "{}", r.render());
    assert!(!jd.exists());
}

/// A worker deletes another job's kept branch by hand, and the real `gc::sweep`
/// cleans up that kept job's worktree and record before the worker's job ends.
/// Because the branch was already gone, the sweep runs no `branch -D` and
/// writes no removal marker, so the running job still reports the worker's
/// deletion on its informational line (AB-560).
#[tokio::test]
async fn a_gc_sweep_after_a_worker_deletes_a_kept_branch_still_reports_it() {
    let s = setup().await;
    let deleted = s.tmp.path().join("deleted");
    let swept = s.tmp.path().join("swept");
    // Job 1 detaches its worktree so another worker can delete its local
    // branch, then fails so its worktree, branch, config and record are kept.
    let keep_script = script(
        &s,
        "keep.sh",
        "git checkout --quiet --detach HEAD\nexit 3\n",
    );
    let delete_script = script(
        &s,
        "delete-and-wait.sh",
        &format!(
            "git branch --quiet -D task/web-1\n\
             touch '{deleted}'\n\
             i=0\n\
             while [ ! -e '{swept}' ] && [ \"$i\" -lt 300 ]; do\n\
               sleep 0.1\n\
               i=$((i + 1))\n\
             done\n\
             if [ ! -e '{swept}' ]; then\n\
               echo 'sweep did not finish' >&2\n\
               exit 1\n\
             fi\n\
             printf '## Goal\\nx\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n",
            deleted = deleted.display(),
            swept = swept.display(),
        ),
    );
    let mut builder = D::new(worker(&keep_script));
    builder
        .workers
        .push(("deleter".into(), worker(&delete_script)));
    let d = builder.build(&s);

    let j1 = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let j1 = wait_done(&d, &j1.id, 60).await;
    assert_eq!(j1.state, JobState::Failed, "{j1:?}");
    assert_eq!(j1.branch, "task/web-1");
    let wt1 = job_dir(&s, &j1.id).join("worktree");
    assert!(wt1.exists(), "failed job's worktree must be kept");
    assert!(branch_exists(&s, "task/web-1"));
    let repo = autobahn_client::git::Repo::open(&s.repo).await.unwrap();
    assert!(autobahn_client::shared_state::has_job_branch_record(&repo, "task/web-1").await);
    wait_jobs_unused(&s).await;
    let ended = ended_ms(&s, &j1.id);

    // Start job 2, wait until its worker has deleted task/web-1, then run the
    // real gc::sweep over job 1's kept worktree while job 2 is still running.
    let j2 = d.dispatch("WEB-2", "deleter", &s.repo).await.unwrap();
    let t0 = std::time::Instant::now();
    while !deleted.exists() {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "job 2 never deleted task/web-1"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!branch_exists(&s, "task/web-1"));

    // Retry briefly if job 1's supervisor has not yet dropped its lock.
    let opts = gc_options(ended + 4 * DAY_MS);
    let t0 = std::time::Instant::now();
    let report = loop {
        let r = sweep_now(&s, &opts).await;
        if !wt1.exists() || t0.elapsed() >= Duration::from_secs(10) {
            break r;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    // Unblock job 2 before asserting so a failing assertion never leaves the
    // worker polling for `swept`.
    std::fs::write(&swept, "").unwrap();
    let j2 = wait_done(&d, &j2.id, 60).await;
    assert!(
        removed_paths(&report).contains(&wt1),
        "sweep did not remove job 1's kept worktree: {}",
        report.render()
    );
    assert!(!wt1.exists());
    assert!(
        !autobahn_client::shared_state::has_job_branch_record(&repo, "task/web-1").await,
        "sweep did not remove job 1's branch record"
    );
    assert_eq!(j2.state, JobState::Succeeded, "{j2:?}");
    assert!(
        j2.warnings.iter().any(|w| {
            w.contains(
                "Job-branch upstreams removed during the job that matched another autobahn \
                 job's record and that no job's cleanup removed:",
            ) && w.contains("task/web-1")
        }),
        "expected informational line naming task/web-1, got: {:?}",
        j2.warnings
    );
    let hex: String = "task/web-1".bytes().map(|b| format!("{b:02x}")).collect();
    let marker = s
        .repo
        .join(".git/autobahn-job-branches")
        .join(format!("{hex}.removed"));
    assert!(
        !marker.exists(),
        "sweep wrote a removal marker even though task/web-1 was already gone"
    );
}

fn mkfifo_at(path: &Path) {
    let _ = std::fs::remove_file(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let st = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .unwrap();
    assert!(st.success());
}

/// Run the sweep over a kept worktree after `plant` has put something that
/// blocks git in place. The sweep runs on its own thread and the test fails at
/// `recv_timeout` instead of hanging. Asserts that the sweep returns within
/// 25 s, removes nothing, keeps the worktree and reports that no git ran.
/// Each sweep is [`sweep_now_unlocked`], which repeats for up to 10 s while
/// another process holds the job's supervisor lock; 25 s covers two of them.
fn gc_keeps_a_blocked_worktree(plant: fn(&Setup, &Path), names: &[&str], check_listed: bool) {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let s = setup().await;
            ignore_build_dirs(&s);
            let (_d, j) = builder_job(&s, 3).await;
            let wt = job_dir(&s, &j.id).join("worktree");
            let ended = ended_ms(&s, &j.id);
            plant(&s, &wt);
            wait_jobs_unused(&s).await;
            let _ = ready_tx.send(());
            let t0 = std::time::Instant::now();
            // Past the worktree's retention, and in its first days too.
            let past = sweep_now_unlocked(&s, &gc_options(ended + 4 * DAY_MS)).await;
            let within = sweep_now_unlocked(&s, &gc_options(ended + DAY_MS)).await;
            let out = (
                t0.elapsed(),
                past.render(),
                within.render(),
                removed_paths(&past).len() + removed_paths(&within).len(),
                wt.exists(),
                !check_listed || worktree_listed(&s, &wt),
            );
            let _ = tx.send(out);
        });
    });
    ready_rx
        .recv_timeout(Duration::from_secs(120))
        .expect("the setup did not finish");
    let (elapsed, past, within, removed, wt_exists, listed) =
        match rx.recv_timeout(Duration::from_secs(25)) {
            Ok(v) => v,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("the test body panicked (see its message above)")
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("the sweep did not return within 25 s: it ran git in the worktree")
            }
        };
    assert!(elapsed < Duration::from_secs(25), "{elapsed:?}");
    assert_eq!(removed, 0, "{past}\n{within}");
    assert!(wt_exists && listed, "the worktree must be kept");
    for r in [&past, &within] {
        assert!(r.contains("no git command was run"), "{r}");
        for n in names {
            assert!(r.contains(n), "{n} missing: {r}");
        }
    }
}

/// A kept worktree whose common directory has a FIFO at `info/exclude` is
/// kept by the sweep with no git command run in it (AB-134 item 3): git
/// would wait out its 300 s timeout per command while the sweep holds the
/// job's lock.
#[test]
fn gc_keeps_a_worktree_with_a_fifo_in_its_git_info_without_running_git() {
    gc_keeps_a_blocked_worktree(
        |s, _wt| mkfifo_at(&s.repo.join(".git/info/exclude")),
        &["info/exclude"],
        true,
    );
}

/// The check itself must not block: a FIFO planted at the worktree's
/// `commondir` file is reported, not read.
#[test]
fn gc_keeps_a_worktree_with_a_fifo_at_commondir_without_blocking() {
    gc_keeps_a_blocked_worktree(
        |s, wt| {
            let text = std::fs::read_to_string(wt.join(".git")).unwrap();
            let gitdir = text.trim().strip_prefix("gitdir:").unwrap().trim();
            mkfifo_at(&wt.join(gitdir).join("commondir"));
            let _ = s;
        },
        &["commondir"],
        false,
    );
}

/// A `.git` that is a symlink to the main repository's `.git` directory
/// is followed: the FIFO at its `info/exclude` is found.
#[test]
fn gc_keeps_a_worktree_with_a_symlinked_dot_git_and_a_fifo_without_running_git() {
    gc_keeps_a_blocked_worktree(
        |s, wt| {
            std::fs::remove_file(wt.join(".git")).unwrap();
            std::os::unix::fs::symlink(s.repo.join(".git"), wt.join(".git")).unwrap();
            mkfifo_at(&s.repo.join(".git/info/exclude"));
        },
        &["info/exclude"],
        false,
    );
}

/// A worktree whose `.git` is a symlink to its own gitdir in the main
/// repository (`<repo>/.git/worktrees/<name>`) is followed through that
/// directory's `commondir`: the FIFO at the main repository's
/// `info/exclude` is found.
#[test]
fn gc_keeps_a_worktree_whose_dot_git_links_to_its_gitdir_and_a_fifo_without_running_git() {
    gc_keeps_a_blocked_worktree(
        |s, wt| {
            let text = std::fs::read_to_string(wt.join(".git")).unwrap();
            let gitdir = text
                .trim()
                .strip_prefix("gitdir:")
                .unwrap()
                .trim()
                .to_string();
            std::fs::remove_file(wt.join(".git")).unwrap();
            std::os::unix::fs::symlink(&gitdir, wt.join(".git")).unwrap();
            mkfifo_at(&s.repo.join(".git/info/exclude"));
        },
        &["info/exclude"],
        false,
    );
}

/// Asserts that `r` removed nothing but the files of `jd` an uploaded
/// attempt was built from (`gc::UPLOADED`, rule 7).
fn assert_only_uploaded_files_removed(r: &autobahn_client::gc::Report, jd: &Path) {
    for p in removed_paths(r) {
        assert!(
            autobahn_client::gc::UPLOADED
                .iter()
                .any(|n| p == jd.join(n)),
            "removed {}: {}",
            p.display(),
            r.render()
        );
    }
}

/// A worktree with an uncommitted change, or a commit on no remote, is
/// kept past every retention, and the job's warnings say so.
#[tokio::test]
async fn gc_never_removes_a_worktree_with_unpushed_work() {
    for how in ["untracked", "modified", "commit", "switched", "detached"] {
        let s = setup().await;
        ignore_build_dirs(&s);
        let (d, j) = builder_job(&s, 3).await;
        let jd = job_dir(&s, &j.id);
        let wt = jd.join("worktree");
        match how {
            "untracked" => std::fs::write(wt.join("new.txt"), "new\n").unwrap(),
            "modified" => std::fs::write(wt.join("work.txt"), "changed\n").unwrap(),
            _ => {
                if how == "detached" {
                    // A commit on HEAD only; the job's branch stays pushed.
                    git(&wt, &["checkout", "-q", "--detach"]);
                }
                std::fs::write(wt.join("more.txt"), "more\n").unwrap();
                git(&wt, &["add", "more.txt"]);
                git(&wt, &["commit", "-q", "-m", "local only"]);
                if how == "switched" {
                    // HEAD on the pushed commit, the job's branch ahead.
                    git(&wt, &["checkout", "-q", "-b", "elsewhere", "HEAD~1"]);
                }
            }
        }
        let ended = ended_ms(&s, &j.id);
        let r = sweep(&s, &gc_options(ended + 30 * DAY_MS)).await;
        assert_only_uploaded_files_removed(&r, &jd);
        assert!(wt.exists(), "{how}");
        assert!(jd.exists(), "{how}");
        // The worktree, or the job directory when the whole-directory rule
        // tried to remove it with its worktree.
        let kept: Vec<_> = r.kept().filter(|i| i.path == wt || i.path == jd).collect();
        assert_eq!(kept.len(), 1, "{how}: {}", r.render());
        assert!(
            kept[0].reason.contains("on no remote"),
            "{}",
            kept[0].reason
        );
        let view = d.job(&j.id).await.unwrap();
        let w: Vec<_> = view
            .warnings
            .iter()
            .filter(|w| w.starts_with("gc: worktree "))
            .collect();
        assert_eq!(w.len(), 1, "{how}: {:?}", view.warnings);
        // A second sweep does not add a second warning.
        sweep(&s, &gc_options(ended + 31 * DAY_MS)).await;
        let view = d.job(&j.id).await.unwrap();
        assert_eq!(
            view.warnings
                .iter()
                .filter(|w| w.starts_with("gc: worktree "))
                .count(),
            1
        );
    }
}

/// A job with no sandbox whose worktree has a change inside a submodule is
/// kept: its status is `git status`'s, which counts the change, and does not
/// skip dirty submodules as a sandboxed job's does outside its profile
/// (AB-87).
#[tokio::test]
async fn gc_keeps_a_worktree_with_a_change_inside_a_submodule() {
    let s = setup().await;
    ignore_build_dirs(&s);
    let body = r#"
git init -q sub
git -C sub -c user.name=t -c user.email=t@t commit -q --allow-empty -m sub
echo one > sub/file.txt
git -C sub add file.txt
git -C sub -c user.name=t -c user.email=t@t commit -q -m file
git add sub
git commit -q -m "add sub"
printf '## Goal\nb\n## Done\nsub\n' > "$AUTOBAHN_HANDOFF_PATH"
exit 3
"#;
    let d = D::new(worker(&script(&s, "sub.sh", body))).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let j = wait_done(&d, &job.id, 60).await;
    let jd = job_dir(&s, &j.id);
    let wt = jd.join("worktree");
    assert!(wt.join("sub/.git").exists());
    std::fs::write(wt.join("sub/file.txt"), "changed\n").unwrap();
    let ended = ended_ms(&s, &j.id);
    let r = sweep(&s, &gc_options(ended + 30 * DAY_MS)).await;
    assert!(wt.join("sub/file.txt").exists(), "{}", r.render());
    let kept: Vec<_> = r.kept().filter(|i| i.path == wt || i.path == jd).collect();
    assert_eq!(kept.len(), 1, "{}", r.render());
    assert!(
        kept[0].reason.contains("1 uncommitted path"),
        "{}",
        kept[0].reason
    );
}

/// A job directory a live process has its working directory in is left
/// alone, then swept once the process has exited.
#[tokio::test]
async fn gc_never_touches_a_dir_in_use() {
    let s = setup().await;
    ignore_build_dirs(&s);
    let (_d, j) = builder_job(&s, 3).await;
    let jd = job_dir(&s, &j.id);
    std::fs::create_dir_all(jd.join("scratch")).unwrap();
    std::fs::write(jd.join("scratch/file"), "x").unwrap();
    wait_jobs_unused(&s).await;
    let mut child = Command::new("sleep")
        .arg("60")
        .current_dir(jd.join("scratch"))
        .spawn()
        .unwrap();
    let ended = ended_ms(&s, &j.id);
    let r = sweep_now_unlocked(&s, &gc_options(ended + 30 * DAY_MS)).await;
    let _ = child.kill();
    let _ = child.wait();
    assert!(removed_paths(&r).is_empty(), "{}", r.render());
    assert!(jd.join("scratch/file").exists());
    assert!(jd.join("worktree").exists());
    let kept: Vec<_> = r.kept().collect();
    assert!(
        kept.iter()
            .any(|i| i.path == jd && i.reason.contains(&child.id().to_string())),
        "{}",
        r.render()
    );
    let r = sweep(&s, &gc_options(ended + 30 * DAY_MS)).await;
    assert_eq!(removed_paths(&r), vec![jd.clone()], "{}", r.render());
}

/// Set the modification time of `dir` and everything in it to `ago` in
/// the past.
fn age_tree(dir: &Path, ago: Duration) {
    let t = std::time::SystemTime::now() - ago;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(p) = stack.pop() {
        let m = std::fs::symlink_metadata(&p).unwrap();
        if m.is_dir() {
            for e in std::fs::read_dir(&p).unwrap().flatten() {
                stack.push(e.path());
            }
        }
        if !m.is_symlink() {
            let f = std::fs::File::open(&p).unwrap();
            f.set_modified(t).unwrap();
        }
    }
}

/// A job directory as a client from before the supervisors left it: no
/// control directory, a worktree on a pushed branch, scratch, an ignored
/// `target/` and an unignored `node_modules/`.
fn old_job_dir(s: &Setup, id: &str) -> PathBuf {
    let jd = s.tmp.path().join("state/jobs").join(id);
    std::fs::create_dir_all(&jd).unwrap();
    let wt = jd.join("worktree");
    git(
        &s.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "task/old-1",
            wt.to_str().unwrap(),
            "main",
        ],
    );
    std::fs::write(wt.join(".gitignore"), "target/\n").unwrap();
    git(&wt, &["add", ".gitignore"]);
    git(&wt, &["commit", "-q", "-m", "old work"]);
    git(&wt, &["push", "-q", "-u", "origin", "task/old-1"]);
    std::fs::create_dir_all(wt.join("target/debug")).unwrap();
    std::fs::write(wt.join("target/debug/obj"), "o").unwrap();
    std::fs::create_dir_all(jd.join("tgt-wt-main")).unwrap();
    std::fs::write(jd.join("tgt-wt-main/f"), "x").unwrap();
    for f in ["worker.log", "prompt.txt", "attempt.rejected.json"] {
        std::fs::write(jd.join(f), "x").unwrap();
    }
    jd
}

/// A job directory with no supervisor state: left alone while recently
/// changed; then scratch and ignored build output go, an unignored build
/// directory stays; the worktree goes after its retention (found from the
/// worktree itself), and the directory after its own.
#[tokio::test]
async fn gc_handles_a_job_dir_with_no_supervisor_state() {
    let s = setup().await;
    let jd = old_job_dir(&s, "6b000000-1-0");
    let wt = jd.join("worktree");
    // node_modules is not ignored in this worktree, so it is work.
    std::fs::create_dir_all(wt.join("node_modules")).unwrap();
    std::fs::write(wt.join("node_modules/x"), "x").unwrap();
    git(&wt, &["add", "node_modules"]);
    git(&wt, &["commit", "-q", "-m", "vendored"]);
    git(&wt, &["push", "-q"]);
    let now = autobahn_client::jobfiles::now_ms();
    let r = sweep(&s, &gc_options(now)).await;
    assert!(removed_paths(&r).is_empty(), "{}", r.render());
    assert!(
        r.kept()
            .any(|i| i.reason.contains("changed within the last hour"))
    );
    age_tree(&jd, Duration::from_secs(2 * 86_400));
    let r = sweep(&s, &gc_options(now)).await;
    assert_eq!(
        removed_paths(&r),
        vec![jd.join("tgt-wt-main"), wt.join("target")],
        "{}",
        r.render()
    );
    assert!(
        wt.join("node_modules/x").exists(),
        "a tracked node_modules/ was removed"
    );
    for kept in ["worker.log", "prompt.txt", "attempt.rejected.json"] {
        assert!(jd.join(kept).exists(), "{kept}");
    }
    let r = sweep(&s, &gc_options(now + 2 * DAY_MS)).await;
    assert_eq!(removed_paths(&r), vec![wt.clone()], "{}", r.render());
    assert!(!worktree_listed(&s, &wt));
    assert!(git(&s.repo, &["branch", "--list", "task/old-1"]).is_empty());
    // A pending attempt from that client keeps the directory.
    std::fs::write(jd.join("attempt.pending.json"), "{}").unwrap();
    // Aged with the rest, so the pending file, not its new time, keeps it.
    age_tree(&jd, Duration::from_secs(2 * 86_400));
    let r = sweep(&s, &gc_options(now + 13 * DAY_MS)).await;
    assert!(removed_paths(&r).is_empty(), "{}", r.render());
    assert!(
        r.kept().any(|i| i.reason.contains("is not uploaded yet")),
        "{}",
        r.render()
    );
    std::fs::remove_file(jd.join("attempt.pending.json")).unwrap();
    let r = sweep(&s, &gc_options(now + 13 * DAY_MS)).await;
    assert_eq!(removed_paths(&r), vec![jd.clone()], "{}", r.render());
}

/// Every path under `dir` with its kind, size and modification time.
fn tree_listing(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(p) = stack.pop() {
        let Ok(m) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        out.push(format!(
            "{} {} {} {:?}",
            p.display(),
            m.is_dir(),
            m.len(),
            m.modified().ok()
        ));
        if m.is_dir()
            && let Ok(rd) = std::fs::read_dir(&p)
        {
            for e in rd.flatten() {
                stack.push(e.path());
            }
        }
    }
    out.sort();
    out
}

/// Runs `autobahn-client gc` and returns its stdout.
///
/// A child forked by another test thread holds a job's supervisor flock
/// until it execs (AB-128), so a pass can report `gc::LOCK_HELD` for a job
/// that is not really in use. The pass is re-run for up to 10 s while its
/// stdout contains that marker. The `removed` lines of earlier real passes
/// are carried forward, because those paths are gone and the final pass
/// will not list them. The summary line also starts with `removed `, so
/// the last line of each retried pass is skipped.
async fn gc_cli(s: &Setup, cfg: &Path, dry: bool) -> String {
    wait_jobs_unused(s).await;
    let t0 = std::time::Instant::now();
    let mut removed = String::new();
    loop {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_autobahn-client"));
        cmd.arg("gc")
            .arg("--state-dir")
            .arg(s.tmp.path().join("state"))
            .arg("--config")
            .arg(cfg);
        if dry {
            cmd.arg("--dry-run");
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if !stdout.contains(autobahn_client::gc::LOCK_HELD)
            || t0.elapsed() >= Duration::from_secs(10)
        {
            return removed + &stdout;
        }
        if !dry {
            let lines: Vec<&str> = stdout.lines().collect();
            for l in &lines[..lines.len().saturating_sub(1)] {
                if l.starts_with("removed ") {
                    removed.push_str(l);
                    removed.push('\n');
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn listed(out: &str, verb: &str) -> Vec<String> {
    let mut v: Vec<String> = out
        .lines()
        .filter_map(|l| l.strip_prefix(&format!("{verb} ")))
        .filter_map(|l| l.split_once(" (").map(|(p, _)| p.to_string()))
        .collect();
    v.sort();
    v
}

/// `gc --dry-run` changes nothing, and lists the paths `gc` then removes.
#[tokio::test]
async fn gc_dry_run_changes_nothing_and_lists_what_gc_removes() {
    let s = setup().await;
    ignore_build_dirs(&s);
    // A failed job past its worktree retention (0 days) with new scratch,
    // and one with unpushed work; an old-client directory past both.
    let (_d, a) = builder_job(&s, 3).await;
    std::fs::create_dir_all(job_dir(&s, &a.id).join("review-target")).unwrap();
    std::fs::write(job_dir(&s, &a.id).join("review-target/f"), "x").unwrap();
    let body = BUILDER.replace("EXIT", "3");
    let d = D::new(worker(&script(&s, "builder-b.sh", &body))).build(&s);
    let b = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    let b = wait_done(&d, &b.id, 60).await;
    std::fs::write(job_dir(&s, &b.id).join("worktree/dirty.txt"), "x").unwrap();
    let old = old_job_dir(&s, "6b000000-1-0");
    age_tree(&old, Duration::from_secs(2 * 86_400));
    let cfg = s.tmp.path().join("gc.toml");
    std::fs::write(
        &cfg,
        "[gc]\nworktree_retention_days = 0\njob_dir_retention_days = 1\n",
    )
    .unwrap();
    // Snapshot only after every supervisor has exited and stopped logging.
    wait_supervisor_exit(&s, &a.id, 30).await;
    wait_supervisor_exit(&s, &b.id, 30).await;
    let before = (
        tree_listing(&s.tmp.path().join("state")),
        tree_listing(&s.repo.join(".git")),
    );
    let dry = gc_cli(&s, &cfg, true).await;
    let after = (
        tree_listing(&s.tmp.path().join("state")),
        tree_listing(&s.repo.join(".git")),
    );
    if before != after {
        let changed: Vec<_> = before
            .0
            .iter()
            .chain(before.1.iter())
            .filter(|l| !after.0.contains(l) && !after.1.contains(l))
            .collect();
        panic!("gc --dry-run changed files: {changed:#?}\n{dry}");
    }
    let would = listed(&dry, "would remove");
    let a_wt = job_dir(&s, &a.id).join("worktree");
    assert!(would.contains(&a_wt.display().to_string()), "{dry}");
    assert!(would.contains(&old.display().to_string()), "{dry}");
    assert!(
        !would
            .iter()
            .any(|p| p.starts_with(&job_dir(&s, &b.id).join("worktree").display().to_string())),
        "{dry}"
    );
    let real = gc_cli(&s, &cfg, false).await;
    assert_eq!(
        would,
        listed(&real, "removed"),
        "dry run:\n{dry}\nrun:\n{real}"
    );
    assert!(!a_wt.exists() && !old.exists());
    assert!(job_dir(&s, &b.id).join("worktree/dirty.txt").exists());
    assert!(real.contains("freed"), "{real}");
}

/// Rule 1: a job that is not done is left alone at any age, and the report
/// says why.
#[tokio::test]
async fn gc_leaves_a_running_job_alone() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let jd = job_dir(&s, &job.id);
    wait_file(&jd.join("started"), 30).await;
    std::fs::create_dir_all(jd.join("scratch")).unwrap();
    let now = autobahn_client::jobfiles::now_ms();
    let r = sweep_now(&s, &gc_options(now + 30 * DAY_MS)).await;
    std::fs::write(jd.join("go"), "").unwrap();
    assert!(removed_paths(&r).is_empty(), "{}", r.render());
    assert!(
        r.kept()
            .any(|i| i.path == jd && i.reason.contains("not done")),
        "{}",
        r.render()
    );
    assert!(jd.join("scratch").exists());
    wait_done(&d, &job.id, 60).await;
}

/// Rule 1: a done job whose supervisor lock another process holds is left
/// alone, then swept once the lock is free.
#[tokio::test]
async fn gc_skips_a_done_job_whose_supervisor_lock_is_held() {
    let s = setup().await;
    ignore_build_dirs(&s);
    let (_d, j) = builder_job(&s, 3).await;
    let jd = job_dir(&s, &j.id);
    let ended = ended_ms(&s, &j.id);
    // The supervisor writes `done` before it exits and drops the lock, and
    // a child forked by another test thread can hold it for a moment after
    // (see `sweep_now_unlocked`).
    let path = ctl(&s, &j.id).join("supervisor.lock");
    let mut lock = None;
    for _ in 0..200 {
        lock = autobahn_client::procs::try_lock(&path).unwrap();
        if lock.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let lock = lock.expect("the supervisor lock is free within 10 s of the job's end");
    // Not `sweep`: it would retry for 10 s on the lock this test holds.
    wait_jobs_unused(&s).await;
    let r = sweep_now(&s, &gc_options(ended + 30 * DAY_MS)).await;
    assert!(removed_paths(&r).is_empty(), "{}", r.render());
    assert!(
        r.kept()
            .any(|i| i.path == jd && i.reason == autobahn_client::gc::LOCK_HELD),
        "{}",
        r.render()
    );
    assert!(jd.join("worktree").exists());
    drop(lock);
    // A child another test thread forked while `lock` was open holds the
    // lock until it calls `exec`; `sweep` sweeps again until it is free.
    let r = sweep(&s, &gc_options(ended + 30 * DAY_MS)).await;
    assert_eq!(removed_paths(&r), vec![jd.clone()], "{}", r.render());
}

/// Rule 5 for a job with a push target: a remote-tracking ref left behind
/// after the remote deleted the branch does not make a commit pushed, and a
/// remote that cannot be read keeps the worktree.
#[tokio::test]
async fn gc_checks_the_remote_itself_before_removing_a_worktree() {
    let s = setup().await;
    ignore_build_dirs(&s);
    let (d, j) = builder_job(&s, 3).await;
    let wt = job_dir(&s, &j.id).join("worktree");
    std::fs::write(wt.join("more.txt"), "more\n").unwrap();
    git(&wt, &["add", "more.txt"]);
    git(
        &wt,
        &["commit", "-q", "-m", "pushed, then deleted on the remote"],
    );
    git(&wt, &["push", "-q", "origin", "HEAD:refs/heads/gone-later"]);
    git(
        &s.repo,
        &["rev-parse", "--verify", "refs/remotes/origin/gone-later"],
    );
    let tip = git(&wt, &["rev-parse", "HEAD"]);
    // The remote deletes the branch; the local tracking ref stays.
    git(&s.remote, &["update-ref", "-d", "refs/heads/gone-later"]);
    git(
        &s.repo,
        &["rev-parse", "--verify", "refs/remotes/origin/gone-later"],
    );
    let ended = ended_ms(&s, &j.id);
    let r = sweep(&s, &gc_options(ended + 30 * DAY_MS)).await;
    assert_only_uploaded_files_removed(&r, &job_dir(&s, &j.id));
    assert!(wt.exists());
    let why: Vec<_> = r
        .kept()
        .filter(|i| i.path == wt || i.path == job_dir(&s, &j.id))
        .collect();
    assert!(
        why.iter().any(|i| i.reason.contains("ls-remote")),
        "{}",
        r.render()
    );
    let view = d.job(&j.id).await.unwrap();
    assert!(
        view.warnings.iter().any(|w| w.contains("ls-remote")),
        "{:?}",
        view.warnings
    );
    // The commit is back on the remote, but the remote cannot be read.
    git(&s.remote, &["update-ref", "refs/heads/gone-later", &tip]);
    let url = git(&s.repo, &["remote", "get-url", "origin"]);
    let missing = s.tmp.path().join("no-such-remote.git");
    git(
        &s.repo,
        &["remote", "set-url", "origin", missing.to_str().unwrap()],
    );
    let r = sweep(&s, &gc_options(ended + 30 * DAY_MS)).await;
    assert!(removed_paths(&r).is_empty(), "unreachable: {}", r.render());
    assert!(
        r.kept().any(|i| i
            .reason
            .contains("could not read the branches of remote origin")),
        "{}",
        r.render()
    );
    // Reachable and holding the commit: removed.
    git(&s.repo, &["remote", "set-url", "origin", &url]);
    let r = sweep(&s, &gc_options(ended + 30 * DAY_MS)).await;
    assert_eq!(
        removed_paths(&r),
        vec![job_dir(&s, &j.id)],
        "{}",
        r.render()
    );
}

/// `gc` refuses to run in a dispatched worker's environment, except with
/// `--dry-run`.
#[tokio::test]
async fn gc_refuses_to_run_inside_a_worker() {
    let s = setup().await;
    let cfg = s.tmp.path().join("gc.toml");
    std::fs::write(&cfg, "").unwrap();
    let run = |dry: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_autobahn-client"));
        cmd.arg("gc")
            .arg("--state-dir")
            .arg(s.tmp.path().join("state"))
            .arg("--config")
            .arg(&cfg)
            .env("AUTOBAHN_WORKER", "6b000000-1-0");
        if dry {
            cmd.arg("--dry-run");
        }
        cmd.output().unwrap()
    };
    let out = run(false);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("refusing to run inside a dispatched worker"),
        "{out:?}"
    );
    assert!(!s.tmp.path().join("state/locks/gc.lock").exists());
    let out = run(true);
    assert!(out.status.success(), "{out:?}");
}

/// The sweep removes the build directories the job's spec lists, whatever
/// the sweeping client's `[gc] build_dirs` says.
#[tokio::test]
async fn gc_uses_the_build_dirs_of_the_jobs_spec() {
    let s = setup().await;
    ignore_build_dirs(&s);
    let (_d, j) = builder_job(&s, 3).await;
    let wt = job_dir(&s, &j.id).join("worktree");
    std::fs::create_dir_all(wt.join("node_modules/pkg")).unwrap();
    std::fs::write(wt.join("node_modules/pkg/index.js"), "x").unwrap();
    let ended = ended_ms(&s, &j.id);
    let mut opts = gc_options(ended + DAY_MS);
    opts.build_dirs = vec![];
    let r = sweep(&s, &opts).await;
    assert_eq!(
        removed_paths(&r),
        vec![wt.join("node_modules")],
        "{}",
        r.render()
    );
}

/// A worktree with no supervisor state is removed with the branch it has
/// checked out only if that branch is a job branch; `main` stays.
#[tokio::test]
async fn gc_keeps_a_non_job_branch_of_a_worktree_with_no_supervisor_state() {
    let s = setup().await;
    let jd = s.tmp.path().join("state/jobs/6b000000-2-0");
    std::fs::create_dir_all(&jd).unwrap();
    let wt = jd.join("worktree");
    git(&s.repo, &["checkout", "-q", "--detach"]);
    git(
        &s.repo,
        &["worktree", "add", "-q", wt.to_str().unwrap(), "main"],
    );
    std::fs::write(jd.join("worker.log"), "x").unwrap();
    age_tree(&jd, Duration::from_secs(4 * 86_400));
    let r = sweep(&s, &gc_options(autobahn_client::jobfiles::now_ms())).await;
    assert_eq!(removed_paths(&r), vec![wt.clone()], "{}", r.render());
    assert!(
        r.removed().any(|i| i.reason.contains("branch main kept")),
        "{}",
        r.render()
    );
    assert!(!worktree_listed(&s, &wt));
    assert_eq!(git(&s.repo, &["branch", "--list", "main"]).trim(), "main");
}

/// A worktree removed while its branch was left (a removal that failed part
/// way) gets its branch deleted, and the earlier warning cleared, once the
/// branch has nothing the remote lacks.
#[tokio::test]
async fn gc_finishes_a_partial_worktree_removal() {
    let s = setup().await;
    ignore_build_dirs(&s);
    let (d, j) = builder_job(&s, 3).await;
    let jd = job_dir(&s, &j.id);
    let wt = jd.join("worktree");
    std::fs::remove_dir_all(&wt).unwrap();
    let c = ctl(&s, &j.id);
    let mut st = autobahn_client::jobfiles::read_state(&c).unwrap();
    st.job.warnings.push(format!(
        "gc: worktree {} kept: worktree past its retention; removing it failed: test",
        wt.display()
    ));
    autobahn_client::jobfiles::write_state(&c, &mut st, false).unwrap();
    assert!(!git(&s.repo, &["branch", "--list", &j.branch]).is_empty());
    let ended = ended_ms(&s, &j.id);
    let r = sweep(&s, &gc_options(ended + 4 * DAY_MS)).await;
    assert_eq!(removed_paths(&r), vec![wt.clone()], "{}", r.render());
    assert!(
        git(&s.repo, &["branch", "--list", &j.branch]).is_empty(),
        "branch {} is left",
        j.branch
    );
    assert!(!worktree_listed(&s, &wt));
    let view = d.job(&j.id).await.unwrap();
    assert!(
        !view.warnings.iter().any(|w| w.starts_with("gc: worktree ")),
        "{:?}",
        view.warnings
    );
}

/// A failed job's worktree and branch are kept when this client cannot
/// read the job's files: `spec.json` that does not parse, or a
/// `state.json` from a newer client. Both reasons show in a dry run.
#[tokio::test]
async fn gc_keeps_a_job_whose_files_this_client_cannot_read() {
    for case in ["corrupt-spec", "newer-schema"] {
        let s = setup().await;
        ignore_build_dirs(&s);
        let (_d, j) = builder_job(&s, 3).await;
        let c = ctl(&s, &j.id);
        let ended = ended_ms(&s, &j.id);
        let wt = job_dir(&s, &j.id).join("worktree");
        let want = if case == "corrupt-spec" {
            std::fs::write(c.join("spec.json"), b"{ not json").unwrap();
            "spec.json unreadable"
        } else {
            let mut v = state(&s, &j.id);
            v["schema"] = (autobahn_client::jobfiles::SCHEMA + 1).into();
            std::fs::write(c.join("state.json"), serde_json::to_vec(&v).unwrap()).unwrap();
            "newer client"
        };
        let mut o = gc_options(ended + 20 * DAY_MS);
        o.dry_run = true;
        let r = sweep(&s, &o).await;
        assert!(
            r.render().contains(want),
            "{case}: no '{want}' in {}",
            r.render()
        );
        assert!(removed_paths(&r).is_empty(), "{case}: {}", r.render());
        let r = sweep(&s, &gc_options(ended + 20 * DAY_MS)).await;
        assert!(removed_paths(&r).is_empty(), "{case}: {}", r.render());
        assert!(wt.exists(), "{case}: worktree removed");
        assert!(
            !git(&s.repo, &["branch", "--list", &j.branch]).is_empty(),
            "{case}: branch deleted"
        );
    }
}

/// A failed job's worktree removed by hand leaves its branch and record.
/// If the branch is later moved off the job's commit, the sweep keeps it.
#[tokio::test]
async fn gc_keeps_a_branch_that_is_not_at_the_jobs_commit() {
    let s = setup().await;
    ignore_build_dirs(&s);
    let (_d, j) = builder_job(&s, 3).await;
    let wt = job_dir(&s, &j.id).join("worktree");
    git(
        &s.repo,
        &["worktree", "remove", "--force", wt.to_str().unwrap()],
    );
    let job_commit = git(&s.repo, &["rev-parse", &j.branch]);
    let moved = format!("branch moved off the job's commit {}", &job_commit[..7]);
    git(&s.repo, &["branch", "-f", &j.branch, "origin/main"]);
    let ended = ended_ms(&s, &j.id);
    let r = sweep(&s, &gc_options(ended + 4 * DAY_MS)).await;
    assert!(
        !git(&s.repo, &["branch", "--list", &j.branch]).is_empty(),
        "the sweep deleted a branch that is not at the job's commit: {}",
        r.render()
    );
    assert!(
        r.kept().any(|i| i.reason.contains(&moved)),
        "{}",
        r.render()
    );
    let mut o = gc_options(ended + 4 * DAY_MS);
    o.dry_run = true;
    let r = sweep(&s, &o).await;
    assert!(r.render().contains(&moved), "{}", r.render());
}

/// A partial removal whose state.json records no commit (no handoff code
/// and no side branch commit) keeps its branch.
#[tokio::test]
async fn gc_keeps_the_branch_of_a_job_with_no_recorded_commit() {
    let s = setup().await;
    ignore_build_dirs(&s);
    let (_d, j) = builder_job(&s, 3).await;
    let wt = job_dir(&s, &j.id).join("worktree");
    std::fs::remove_dir_all(&wt).unwrap();
    let c = ctl(&s, &j.id);
    let mut st = autobahn_client::jobfiles::read_state(&c).unwrap();
    st.job.code = None;
    st.side_branch = None;
    autobahn_client::jobfiles::write_state(&c, &mut st, false).unwrap();
    let ended = ended_ms(&s, &j.id);
    let r = sweep(&s, &gc_options(ended + 4 * DAY_MS)).await;
    assert!(
        !git(&s.repo, &["branch", "--list", &j.branch]).is_empty(),
        "the sweep deleted a branch with no recorded commit: {}",
        r.render()
    );
}

/// A SIGTERM'd job's side branch leaves out an untracked cargo build
/// directory, and the job gets one warning naming it.
#[tokio::test]
async fn the_side_branch_leaves_out_untracked_cargo_build_dirs() {
    let s = setup().await;
    let body = GATED.replace(
        "touch \"$AUTOBAHN_JOB_DIR/started\"",
        "mkdir -p deep/target-poll\n\
         printf 'Signature: 8a477f597d28d172789f06886806bc55\\n' > deep/target-poll/CACHEDIR.TAG\n\
         echo obj > deep/target-poll/obj\n\
         touch \"$AUTOBAHN_JOB_DIR/started\"",
    );
    let body = body.replace("SLEEPER", &sleeper_sh());
    let d = D::new(worker(&script(&s, "gated-cache.sh", &body))).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    kill(owner_pid(&s, &job.id), libc::SIGTERM);
    let j = wait_done(&d, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("terminated"), "{j:?}");
    let side = format!("task/web-1-{}", job.id);
    let files = git(
        &s.remote,
        &[
            "ls-tree",
            "-r",
            "--name-only",
            &format!("refs/heads/{side}"),
        ],
    );
    assert!(files.contains("work.txt"), "{files}");
    assert!(!files.contains("deep/target-poll"), "committed: {files}");
    let view = d.job(&job.id).await.unwrap();
    assert!(
        view.warnings
            .iter()
            .any(|w| w.contains("deep/target-poll (") && w.contains("not committed")),
        "{:?}",
        view.warnings
    );
}

/// A branch of a succeeded job's name that someone re-created from the
/// remote after the job is not the job's: the sweep leaves it alone.
#[tokio::test]
async fn gc_keeps_a_recreated_branch_of_a_succeeded_job() {
    let s = setup().await;
    ignore_build_dirs(&s);
    let (_d, j) = builder_job(&s, 0).await;
    let ended = ended_ms(&s, &j.id);
    // A succeeded job's end removed its worktree and branch. Someone
    // re-creates the branch from origin, then leaves it.
    assert!(git(&s.repo, &["branch", "--list", &j.branch]).is_empty());
    git(
        &s.repo,
        &[
            "checkout",
            "-q",
            "-b",
            &j.branch,
            &format!("origin/{}", j.branch),
        ],
    );
    git(&s.repo, &["checkout", "-q", "main"]);
    assert!(!git(&s.repo, &["branch", "--list", &j.branch]).is_empty());
    sweep(&s, &gc_options(ended + 4 * DAY_MS)).await;
    assert!(
        !git(&s.repo, &["branch", "--list", &j.branch]).is_empty(),
        "the sweep deleted a branch that is not the job's"
    );
}

/// [`gc_options`] with rule 7's retention at `uploaded_days`.
fn uploaded_options(now_ms: u64, uploaded_days: u64) -> autobahn_client::gc::Options {
    autobahn_client::gc::Options {
        uploaded_retention: Duration::from_secs(uploaded_days * 86_400),
        ..gc_options(now_ms)
    }
}

/// A job that ran the builder worker on `task` and ended with `exit`.
async fn builder_job_on(s: &Setup, task: &str, exit: i32) -> autobahn_client::dispatch::Job {
    let body = BUILDER.replace("EXIT", &exit.to_string());
    let d = D::new(worker(&script(
        s,
        &format!("builder-{task}-{exit}.sh"),
        &body,
    )))
    .build(s);
    let job = d.dispatch(task, "pi-local", &s.repo).await.unwrap();
    wait_done(&d, &job.id, 60).await
}

/// Change a done job's `state.json` with `f`.
fn edit_state(s: &Setup, id: &str, f: impl FnOnce(&mut Value)) {
    let mut v = state(s, id);
    f(&mut v);
    std::fs::write(
        ctl(s, id).join("state.json"),
        serde_json::to_vec_pretty(&v).unwrap(),
    )
    .unwrap();
}

/// Rule 7: a succeeded job whose attempt is on the server loses its whole
/// job directory once `uploaded_retention` has passed, long before
/// `job_dir_retention`; its control directory stays, so the job can still
/// be looked up.
#[tokio::test]
async fn gc_prunes_an_uploaded_job_after_its_retention() {
    let s = setup().await;
    ignore_build_dirs(&s);
    let (d, j) = builder_job(&s, 0).await;
    let jd = job_dir(&s, &j.id);
    assert!(j.attempt.is_some(), "{j:?}");
    assert!(
        !jd.join("worktree").exists(),
        "a succeeded job's worktree goes at its end"
    );
    assert!(jd.join("trajectory").exists());
    let ended = ended_ms(&s, &j.id);
    // Within the retention: nothing.
    let r = sweep(&s, &uploaded_options(ended + DAY_MS / 2, 1)).await;
    assert!(removed_paths(&r).is_empty(), "{}", r.render());
    assert!(jd.join("trajectory").exists());
    // Past it, and well inside job_dir_retention (14 days): the directory.
    let r = sweep(&s, &uploaded_options(ended + 2 * DAY_MS, 1)).await;
    assert_eq!(removed_paths(&r), vec![jd.clone()], "{}", r.render());
    let item = r.removed().next().unwrap();
    assert!(item.reason.contains("attempt uploaded"), "{}", r.render());
    assert!(item.bytes.is_some_and(|b| b > 0), "{}", r.render());
    assert!(!jd.exists());
    assert!(
        ctl(&s, &j.id).join("state.json").exists(),
        "the job record goes"
    );
    let looked_up = d.job(&j.id).await.unwrap();
    assert_eq!(looked_up.attempt, j.attempt);
}

/// Rule 7's exclusions: with `uploaded_retention` 0, a job whose upload is
/// pending, whose attempt was not recorded, whose trajectory was left out
/// of the attempt, or that parked its task on experiments (by its handoff,
/// or by the park warning alone when the handoff could not be read back)
/// keeps its job directory and its trajectory until `job_dir_retention`;
/// then each is removed. A job with a pending attempt is kept even then.
#[tokio::test]
async fn gc_keeps_an_uploaded_jobs_files_it_cannot_prove_are_on_the_server() {
    let s = setup().await;
    ignore_build_dirs(&s);
    let pending = builder_job_on(&s, "WEB-1", 0).await;
    let no_attempt = builder_job_on(&s, "WEB-2", 0).await;
    let left_out = builder_job_on(&s, "WEB-3", 0).await;
    let parked = builder_job_on(&s, "WEB-4", 0).await;
    let control = builder_job_on(&s, "WEB-5", 0).await;
    let parked_warn = builder_job_on(&s, "WEB-6", 0).await;
    for j in [
        &pending,
        &no_attempt,
        &left_out,
        &parked,
        &control,
        &parked_warn,
    ] {
        assert!(j.attempt.is_some(), "{j:?}");
    }
    std::fs::write(ctl(&s, &pending.id).join("attempt.pending.json"), "{}").unwrap();
    edit_state(&s, &no_attempt.id, |v| v["job"]["attempt"] = Value::Null);
    edit_state(&s, &left_out.id, |v| {
        v["job"]["warnings"]
            .as_array_mut()
            .unwrap()
            .push(json!(format!(
                "{}: 99999999 bytes, over 8388608",
                autobahn_client::dispatch::TRAJECTORY_LEFT_OUT
            )))
    });
    edit_state(&s, &parked.id, |v| {
        let body = v["job"]["handoff"]["body"].as_str().unwrap().to_string();
        v["job"]["handoff"]["body"] = json!(format!(
            "{body}\n\nautobahn-park: systemslab 0193a1b2-0000-7000-8000-000000000001\n"
        ));
    });
    edit_state(&s, &parked_warn.id, |v| {
        v["job"]["handoff"] = Value::Null;
        v["job"]["warnings"]
            .as_array_mut()
            .unwrap()
            .push(json!(format!(
                "{} 0193a1b2-0000-7000-8000-000000000002; it was released to blocked",
                autobahn_client::dispatch::PARK_NOTE
            )))
    });
    let latest = [
        &pending,
        &no_attempt,
        &left_out,
        &parked,
        &control,
        &parked_warn,
    ]
    .iter()
    .map(|j| ended_ms(&s, &j.id))
    .max()
    .unwrap();
    let r = sweep(&s, &uploaded_options(latest + DAY_MS, 0)).await;
    // The control shows the rule removes an uploaded job at this age.
    assert_eq!(
        removed_paths(&r),
        vec![job_dir(&s, &control.id)],
        "{}",
        r.render()
    );
    for j in [&pending, &no_attempt, &left_out, &parked, &parked_warn] {
        let jd = job_dir(&s, &j.id);
        for f in ["trajectory", "worker.log", "prompt.txt"] {
            assert!(
                jd.join(f).exists(),
                "{}: {f} removed\n{}",
                j.task,
                r.render()
            );
        }
    }
    // Past job_dir_retention: all but the pending one go.
    let r = sweep(&s, &uploaded_options(latest + 15 * DAY_MS, 0)).await;
    let mut want = vec![
        job_dir(&s, &no_attempt.id),
        job_dir(&s, &left_out.id),
        job_dir(&s, &parked.id),
        job_dir(&s, &parked_warn.id),
    ];
    want.sort();
    assert_eq!(removed_paths(&r), want, "{}", r.render());
    assert!(job_dir(&s, &pending.id).join("trajectory").exists());
    assert!(
        r.kept()
            .any(|i| i.path == job_dir(&s, &pending.id) && i.reason.contains("not uploaded yet")),
        "{}",
        r.render()
    );
}

/// Rule 7 with a kept worktree: a failed, uploaded job whose worktree has
/// an uncommitted file loses `trajectory/` and `prompt.txt` after
/// `uploaded_retention`, keeps the worktree, `worker.log` and the hook
/// files git in the worktree uses, and after `worktree_retention` the
/// worktree is kept and reported in the job's warnings, as before.
#[tokio::test]
async fn gc_prunes_an_uploaded_jobs_files_but_keeps_a_worktree_with_changes() {
    let s = setup().await;
    ignore_build_dirs(&s);
    let (_d, j) = builder_job(&s, 3).await;
    assert!(j.attempt.is_some(), "{j:?}");
    let jd = job_dir(&s, &j.id);
    let wt = jd.join("worktree");
    std::fs::write(wt.join("dirty.txt"), "x").unwrap();
    let ended = ended_ms(&s, &j.id);
    let r = sweep(&s, &uploaded_options(ended + 2 * DAY_MS, 1)).await;
    let want = vec![jd.join("prompt.txt"), jd.join("trajectory")];
    assert_eq!(removed_paths(&r), want, "{}", r.render());
    assert!(
        r.removed()
            .all(|i| i.reason.contains("uploaded with the job's attempt")),
        "{}",
        r.render()
    );
    for kept in ["worktree", "worker.log", "hooks", "hooks.gitconfig"] {
        assert!(jd.join(kept).exists(), "{kept} was removed");
    }
    assert!(wt.join("dirty.txt").exists());
    // Past the worktree's retention: kept and reported.
    let r = sweep(&s, &uploaded_options(ended + 4 * DAY_MS, 1)).await;
    assert!(removed_paths(&r).is_empty(), "{}", r.render());
    assert!(wt.join("dirty.txt").exists());
    assert!(
        r.kept()
            .any(|i| i.path == wt && i.reason.contains("1 uncommitted path(s)")),
        "{}",
        r.render()
    );
    let warnings = state(&s, &j.id)["job"]["warnings"].to_string();
    assert!(
        warnings.contains("gc: worktree") && warnings.contains("uncommitted"),
        "{warnings}"
    );
}

/// Rule 6 against rule 5: an uploaded job whose worktree is gone but whose
/// branch a partial removal left (still with its record) keeps its job
/// directory past `uploaded_retention`, so that at `worktree_retention`
/// rule 5 deletes the branch; the directory goes in the same sweep.
#[tokio::test]
async fn gc_keeps_an_uploaded_job_until_its_left_branch_is_checked() {
    let s = setup().await;
    ignore_build_dirs(&s);
    let (_d, j) = builder_job(&s, 3).await;
    assert!(j.attempt.is_some(), "{j:?}");
    let jd = job_dir(&s, &j.id);
    let wt = jd.join("worktree");
    std::fs::remove_dir_all(&wt).unwrap();
    // An empty log, so rule 6's shorter retention would apply.
    std::fs::write(jd.join("worker.log"), "").unwrap();
    assert!(!git(&s.repo, &["branch", "--list", &j.branch]).is_empty());
    let ended = ended_ms(&s, &j.id);
    let r = sweep(&s, &uploaded_options(ended + 2 * DAY_MS, 1)).await;
    assert!(jd.exists(), "{}", r.render());
    assert!(
        r.kept()
            .any(|i| i.path == jd && i.reason.contains("partial worktree removal")),
        "{}",
        r.render()
    );
    let r = sweep(&s, &uploaded_options(ended + 4 * DAY_MS, 1)).await;
    let mut want = vec![wt.clone(), jd.clone()];
    want.sort();
    assert_eq!(removed_paths(&r), want, "{}", r.render());
    assert!(
        git(&s.repo, &["branch", "--list", &j.branch]).is_empty(),
        "branch {} is left\n{}",
        j.branch,
        r.render()
    );
}

/// `worker.log` is not on the server, so an uploaded job whose log is not
/// empty loses `trajectory/` and `prompt.txt` after `uploaded_retention`
/// but keeps `worker.log` and its directory until `job_dir_retention`. The
/// same job with an empty log is the control: its directory goes at
/// `uploaded_retention`.
#[tokio::test]
async fn gc_keeps_an_uploaded_jobs_worker_log_until_job_dir_retention() {
    let s = setup().await;
    ignore_build_dirs(&s);
    let logged = builder_job_on(&s, "WEB-1", 0).await;
    let control = builder_job_on(&s, "WEB-2", 0).await;
    let jd = job_dir(&s, &logged.id);
    std::fs::write(jd.join("worker.log"), "worker output\n").unwrap();
    std::fs::write(job_dir(&s, &control.id).join("worker.log"), "").unwrap();
    let latest = ended_ms(&s, &logged.id).max(ended_ms(&s, &control.id));
    let r = sweep(&s, &uploaded_options(latest + 2 * DAY_MS, 1)).await;
    let mut want = vec![
        job_dir(&s, &control.id),
        jd.join("prompt.txt"),
        jd.join("trajectory"),
    ];
    want.sort();
    assert_eq!(removed_paths(&r), want, "{}", r.render());
    assert_eq!(
        std::fs::read_to_string(jd.join("worker.log")).unwrap(),
        "worker output\n"
    );
    let r = sweep(&s, &uploaded_options(latest + 15 * DAY_MS, 1)).await;
    assert_eq!(removed_paths(&r), vec![jd.clone()], "{}", r.render());
}

/// Only the top-level regular files of `trajectory/` are uploaded (only
/// `stdout.jsonl` for a worker with `trajectory_stdout`), so a job whose
/// `trajectory/` holds a subdirectory, or another file with
/// `trajectory_stdout`, does not count as uploaded: its trajectory and
/// directory stay until `job_dir_retention`. A job with only top-level
/// files is the control.
#[tokio::test]
async fn gc_keeps_a_trajectory_with_files_the_attempt_did_not_upload() {
    let s = setup().await;
    ignore_build_dirs(&s);
    let subdir = builder_job_on(&s, "WEB-1", 0).await;
    let stdout = builder_job_on(&s, "WEB-2", 0).await;
    let control = builder_job_on(&s, "WEB-3", 0).await;
    let t = job_dir(&s, &subdir.id).join("trajectory/sessions");
    std::fs::create_dir_all(&t).unwrap();
    std::fs::write(t.join("s.jsonl"), "{}\n").unwrap();
    // The builder leaves trajectory/cargo-target, which a worker with
    // trajectory_stdout would not have uploaded.
    let sp = ctl(&s, &stdout.id).join("spec.json");
    let mut v: Value = serde_json::from_slice(&std::fs::read(&sp).unwrap()).unwrap();
    v["worker_config"]["trajectory_stdout"] = json!(true);
    std::fs::write(&sp, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    std::fs::write(
        job_dir(&s, &stdout.id).join("trajectory/stdout.jsonl"),
        "{}\n",
    )
    .unwrap();
    let latest = [&subdir, &stdout, &control]
        .iter()
        .map(|j| ended_ms(&s, &j.id))
        .max()
        .unwrap();
    let r = sweep(&s, &uploaded_options(latest + 2 * DAY_MS, 1)).await;
    assert_eq!(
        removed_paths(&r),
        vec![job_dir(&s, &control.id)],
        "{}",
        r.render()
    );
    assert!(t.join("s.jsonl").exists());
    assert!(
        job_dir(&s, &stdout.id)
            .join("trajectory/cargo-target")
            .exists()
    );
    for j in [&subdir, &stdout] {
        assert!(job_dir(&s, &j.id).join("prompt.txt").exists(), "{}", j.task);
    }
    let r = sweep(&s, &uploaded_options(latest + 15 * DAY_MS, 1)).await;
    let mut want = vec![job_dir(&s, &subdir.id), job_dir(&s, &stdout.id)];
    want.sort();
    assert_eq!(removed_paths(&r), want, "{}", r.render());
}

/// Rule 1 against rule 7: a running job and a queued one are left alone
/// with `uploaded_retention` 0.
#[tokio::test]
async fn gc_leaves_running_and_queued_jobs_alone_with_no_uploaded_retention() {
    let s = setup().await;
    let mut w = gated(&s);
    w.max_jobs = Some(1);
    let d = D::new(w).build(&s);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let ajd = job_dir(&s, &a.id);
    wait_file(&ajd.join("started"), 30).await;
    let b = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    assert_eq!(b.phase.as_deref(), Some("queued"), "{b:?}");
    let bjd = job_dir(&s, &b.id);
    let now = autobahn_client::jobfiles::now_ms();
    let r = sweep_now(&s, &uploaded_options(now + 30 * DAY_MS, 0)).await;
    std::fs::write(ajd.join("go"), "").unwrap();
    assert!(removed_paths(&r).is_empty(), "{}", r.render());
    assert!(
        r.kept()
            .any(|i| i.path == ajd && i.reason.contains("not done (phase running)")),
        "{}",
        r.render()
    );
    assert!(
        r.kept()
            .any(|i| i.path == bjd && i.reason.contains("not done (phase queued)")),
        "{}",
        r.render()
    );
    wait_file(&bjd.join("started"), 30).await;
    assert!(bjd.join("prompt.txt").exists());
    std::fs::write(bjd.join("go"), "").unwrap();
    wait_done(&d, &b.id, 60).await;
}

/// `gc --dry-run` lists an uploaded job's directory with its size and the
/// total, and removes nothing; `gc` then removes the same path.
#[tokio::test]
async fn gc_dry_run_lists_uploaded_job_dirs_with_their_size() {
    let s = setup().await;
    ignore_build_dirs(&s);
    let (_d, j) = builder_job(&s, 0).await;
    let jd = job_dir(&s, &j.id);
    let cfg = s.tmp.path().join("gc.toml");
    std::fs::write(&cfg, "[gc]\nuploaded_retention_days = 0\n").unwrap();
    // The supervisor can still append to supervisor.log after the job is
    // done; snapshot only once it has exited.
    wait_supervisor_exit(&s, &j.id, 30).await;
    let before = tree_listing(&s.tmp.path().join("state"));
    let dry = gc_cli(&s, &cfg, true).await;
    assert_eq!(before, tree_listing(&s.tmp.path().join("state")), "{dry}");
    assert_eq!(
        listed(&dry, "would remove"),
        vec![jd.display().to_string()],
        "{dry}"
    );
    let line = dry
        .lines()
        .find(|l| l.starts_with(&format!("would remove {} (", jd.display())))
        .unwrap();
    assert!(
        line.contains("KiB)") && line.contains("attempt uploaded"),
        "{line}"
    );
    assert!(
        dry.lines().last().is_some_and(
            |l| l.starts_with("would remove 1 path(s), ") && l.contains("freed if run")
        ),
        "{dry}"
    );
    let real = gc_cli(&s, &cfg, false).await;
    assert_eq!(
        listed(&real, "removed"),
        vec![jd.display().to_string()],
        "{real}"
    );
    assert!(!jd.exists());
}

/// Rule 4: a cargo target directory under a name `build_dirs` does not
/// list is removed from a kept worktree when git ignores it, and an ignored
/// directory without cargo's `CACHEDIR.TAG` stays.
#[tokio::test]
async fn gc_removes_an_ignored_cargo_target_dir_from_a_kept_worktree() {
    let s = setup().await;
    ignore_build_dirs(&s);
    let (_d, j) = builder_job(&s, 3).await;
    let wt = job_dir(&s, &j.id).join("worktree");
    let common = PathBuf::from(git(&wt, &["rev-parse", "--git-common-dir"]).trim());
    let common = if common.is_absolute() {
        common
    } else {
        wt.join(common)
    };
    std::fs::write(
        common.join("info/exclude"),
        "target-clippy/\nnotes/\nfake-target/\n",
    )
    .unwrap();
    for d in ["target-clippy/debug", "notes", "fake-target"] {
        std::fs::create_dir_all(wt.join(d)).unwrap();
    }
    std::fs::write(
        wt.join("target-clippy/CACHEDIR.TAG"),
        format!("{}\n# cargo\n", autobahn_client::gc::CACHEDIR_SIGNATURE),
    )
    .unwrap();
    std::fs::write(wt.join("target-clippy/debug/obj"), "obj").unwrap();
    std::fs::write(wt.join("notes/n.txt"), "keep me").unwrap();
    std::fs::write(wt.join("fake-target/CACHEDIR.TAG"), "Signature: nope\n").unwrap();
    let ended = ended_ms(&s, &j.id);
    let r = sweep(&s, &gc_options(ended + DAY_MS)).await;
    assert_eq!(
        removed_paths(&r),
        vec![wt.join("target-clippy")],
        "{}",
        r.render()
    );
    assert!(!wt.join("target-clippy").exists());
    assert!(wt.join("notes/n.txt").exists());
    assert!(wt.join("fake-target/CACHEDIR.TAG").exists());
    assert!(wt.join("work.txt").exists());
}

/// The job's end removes scratch on the paths that do not reach the
/// worker's normal end: SIGTERM while running, cancel while queued, and a
/// start that fails (here, canceled before the gate).
#[tokio::test]
async fn a_stopped_canceled_or_failed_start_job_end_removes_scratch() {
    // SIGTERM while the worker runs.
    {
        let s = setup().await;
        let d = D::new(gated(&s)).build(&s);
        let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
        let jd = job_dir(&s, &job.id);
        wait_file(&jd.join("started"), 30).await;
        std::fs::create_dir_all(jd.join("scratch")).unwrap();
        kill(owner_pid(&s, &job.id), libc::SIGTERM);
        let j = wait_done(&d, &job.id, 60).await;
        assert_eq!(j.end.as_deref(), Some("terminated"), "{j:?}");
        assert!(!jd.join("scratch").exists(), "SIGTERM: scratch is left");
        assert!(jd.join("worker.log").exists());
    }
    // Cancel while queued.
    {
        let s = setup().await;
        let mut w = gated(&s);
        w.max_jobs = Some(1);
        let d = D::new(w).build(&s);
        let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
        wait_file(&job_dir(&s, &a.id).join("started"), 30).await;
        let b = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
        assert_eq!(b.phase.as_deref(), Some("queued"));
        let jd = job_dir(&s, &b.id);
        std::fs::create_dir_all(jd.join("scratch")).unwrap();
        let j = d.cancel(&b.id).await.unwrap();
        assert_eq!(j.end.as_deref(), Some("canceled"), "{j:?}");
        assert!(!jd.join("scratch").exists(), "queued: scratch is left");
        std::fs::write(job_dir(&s, &a.id).join("go"), "").unwrap();
        wait_done(&d, &a.id, 60).await;
    }
    // Canceled before the gate, which ends through the failed-start path.
    {
        let s = setup().await;
        let p = s.tmp.path().join("pause");
        let mut b = D::new(gated(&s));
        b.hooks.pause = Some(("before_gate".into(), p.clone()));
        let d = b.build(&s);
        let d2 = D::new(gated(&s)).build(&s);
        let dd = d.clone();
        let repo = s.repo.clone();
        let h = tokio::spawn(async move { dd.dispatch("WEB-1", "pi-local", &repo).await });
        wait_file(&s.tmp.path().join("pause.paused"), 30).await;
        let id = std::fs::read_dir(s.tmp.path().join("state/supervisors"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .find(|n| !n.starts_with('.'))
            .unwrap();
        let jd = job_dir(&s, &id);
        std::fs::create_dir_all(jd.join("scratch")).unwrap();
        std::fs::write(ctl(&s, &id).join("cancel"), "").unwrap();
        std::fs::write(&p, "").unwrap();
        let job = h.await.unwrap().unwrap();
        let j = wait_done(&d2, &job.id, 60).await;
        assert_eq!(j.end.as_deref(), Some("canceled"), "{j:?}");
        assert!(!jd.join("scratch").exists(), "start: scratch is left");
    }
}

/// A worker's `env` that lists `CARGO_TARGET_DIR` passes the client's value
/// through in place of the job directory's `target/`.
#[tokio::test]
async fn a_worker_env_listing_cargo_target_dir_passes_it_through() {
    let s = setup().await;
    let mut w = worker(&script(
        &s,
        "target.sh",
        "echo \"$CARGO_TARGET_DIR\" > \"$AUTOBAHN_JOB_DIR/trajectory/cargo-target\"\n\
         printf '## Goal\\nt\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
    ));
    w.env = vec!["CARGO_TARGET_DIR".into()];
    let mine = s.tmp.path().join("my-target").display().to_string();
    let mut b = D::new(w);
    b.extra_env.push(("CARGO_TARGET_DIR".into(), mine.clone()));
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let j = wait_done(&d, &job.id, 60).await;
    let got = std::fs::read_to_string(job_dir(&s, &j.id).join("trajectory/cargo-target")).unwrap();
    assert_eq!(got.trim(), mine);
}

/// A worker that leaves untracked cargo target directories (`--target-dir`
/// somewhere git does not ignore) and an untracked directory with a
/// `CACHEDIR.TAG` that is not cargo's.
const CACHE_BUILDER: &str = r#"
echo work > work.txt
git add work.txt
git commit -q -m work
mkdir -p deep/target-poll/debug wrong
printf 'Signature: 8a477f597d28d172789f06886806bc55\n# cargo\n' > deep/target-poll/CACHEDIR.TAG
echo obj > deep/target-poll/debug/obj
printf 'Signature: 0000\n' > wrong/CACHEDIR.TAG
echo mine > wrong/notes.txt
printf '## Goal\nc\n## Done\nbuilt\n' > "$AUTOBAHN_HANDOFF_PATH"
exit 3
"#;

/// An untracked directory holding cargo's `CACHEDIR.TAG` is build output:
/// left out of the finish commit, removed at job end and by the sweep, and
/// not counted as work. One with a different signature is work.
#[tokio::test]
async fn untracked_cargo_build_dirs_are_build_output() {
    let s = setup().await;
    let d = D::new(worker(&script(&s, "cache.sh", CACHE_BUILDER))).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let j = wait_done(&d, &job.id, 60).await;
    let wt = job_dir(&s, &j.id).join("worktree");
    assert!(
        !wt.join("deep/target-poll").exists(),
        "job end left it: {}",
        git(&wt, &["status", "--porcelain", "--untracked-files=all"]),
    );
    let pushed = git(
        &s.remote,
        &[
            "ls-tree",
            "-r",
            "--name-only",
            &format!("refs/heads/{}", j.branch),
        ],
    );
    assert!(!pushed.contains("target-poll"), "committed: {pushed}");
    assert!(pushed.contains("wrong/notes.txt"), "{pushed}");
    let w: Vec<&String> = j
        .warnings
        .iter()
        .filter(|w| w.contains("CACHEDIR.TAG"))
        .collect();
    assert_eq!(w.len(), 1, "{:?}", j.warnings);
    assert!(
        w[0].contains("deep/target-poll (")
            && w[0].contains("not committed")
            && !w[0].contains("wrong"),
        "{}",
        w[0]
    );
    let ended = ended_ms(&s, &j.id);
    // A wrong signature, untracked: work.
    std::fs::create_dir_all(wt.join("wrong2")).unwrap();
    std::fs::write(wt.join("wrong2/CACHEDIR.TAG"), "Signature: 0000\n").unwrap();
    std::fs::write(wt.join("wrong2/notes.txt"), "mine\n").unwrap();
    // A tagged directory that also holds a tracked file: work.
    std::fs::create_dir_all(wt.join("mixed")).unwrap();
    std::fs::write(wt.join("mixed/keep.txt"), "keep\n").unwrap();
    git(&wt, &["add", "mixed/keep.txt"]);
    git(&wt, &["commit", "-q", "-m", "keep"]);
    git(
        &wt,
        &[
            "push",
            "-q",
            "origin",
            &format!("HEAD:refs/heads/{}", j.branch),
        ],
    );
    std::fs::write(
        wt.join("mixed/CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    )
    .unwrap();
    std::fs::write(wt.join("mixed/obj"), "o").unwrap();
    let r = sweep(&s, &gc_options(ended + 4 * DAY_MS)).await;
    assert!(removed_paths(&r).is_empty(), "{}", r.render());
    assert!(
        r.kept()
            .any(|i| i.path == wt && i.reason.contains("4 uncommitted")),
        "{}",
        r.render()
    );
    // Only a cargo target directory untracked: clean, so the worktree goes.
    std::fs::remove_dir_all(wt.join("wrong2")).unwrap();
    std::fs::remove_file(wt.join("mixed/CACHEDIR.TAG")).unwrap();
    std::fs::remove_file(wt.join("mixed/obj")).unwrap();
    std::fs::create_dir_all(wt.join("t2/debug")).unwrap();
    std::fs::write(
        wt.join("t2/CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    )
    .unwrap();
    std::fs::write(wt.join("t2/debug/obj"), "o").unwrap();
    let r = sweep(&s, &gc_options(ended + 4 * DAY_MS)).await;
    assert!(
        r.removed().any(|i| i.path == wt.join("t2")),
        "{}",
        r.render()
    );
    assert!(r.removed().any(|i| i.path == wt), "{}", r.render());
    assert!(!wt.exists());
}

/// Create an experiment task and park it as a worker would: claimed, then
/// released to `blocked` with a handoff that has a park line for `id`.
async fn parked_experiment_task(s: &Setup, title: &str, id: &str) -> String {
    let t = s
        .svc
        .create_task(
            &s.admin,
            NewTask {
                project: "WEB".into(),
                title: title.into(),
                body: "## Question\nDoes it?".into(),
                state: Some(TaskState::Ready),
                labels: vec!["experiment".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference;
    let w = worker_tracker(s);
    let _: Value = w.call("claim_task", json!({ "task": t })).await.unwrap();
    let _: Value = w
        .call(
            "release_task",
            json!({
                "task": t,
                "state": "blocked",
                "handoff": { "body": format!("## Done\nsubmitted\n\nautobahn-park: systemslab {id}\n") },
            }),
        )
        .await
        .unwrap();
    t
}

/// A client.toml whose `[resume.projects.WEB]` names the worker `writeup`
/// and a stand-in `systemslab` CLI: the state of experiment <id> is the file
/// `<lab>/<id>`.
fn resume_config(s: &Setup, lab: &Path) -> PathBuf {
    let stub = script(
        s,
        "systemslab",
        &format!(
            "[ \"$1\" = api ] || exit 2\nid=${{2##*/}}\n\
             printf '{{\"id\":\"%s\",\"state\":\"%s\"}}\\n' \"$id\" \"$(cat '{}'/\"$id\")\"",
            lab.display()
        ),
    );
    // `pi-local` (the gated worker) is not the configured one; `writeup` is.
    let writeup = script(
        s,
        "writeup.sh",
        "printf '## Done\\nwrote the results\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
    );
    let cfg = client_toml(s);
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text.push_str(&format!(
        "\n[workers.writeup]\nagent = \"pi\"\nmodel = \"qwen3-coder\"\nbilling = \"local\"\n\
         headless = true\ncommand = [\"sh\", {:?}, \"{{prompt}}\"]\ntoken_env = \"WORKER_TOKEN\"\n\
         \n[resume.projects.WEB]\nworker = \"writeup\"\nrepo = {:?}\nsystemslab = {:?}\n",
        writeup.display().to_string(),
        s.repo.display().to_string(),
        stub.display().to_string(),
    ));
    std::fs::write(&cfg, text).unwrap();
    cfg
}

/// AB-183: a running MCP client, with no call from anyone, dispatches a
/// parked experiment task once its experiment finishes, to the worker in
/// `[resume.projects.WEB]`, and leaves a task whose experiment is still
/// running blocked until it finishes too.
#[tokio::test]
async fn a_running_client_resumes_parked_experiment_tasks_with_the_configured_worker() {
    let s = setup().await;
    let done_id = "01a251f1-1111-7222-8333-444455556666";
    let running_id = "01a251f1-1111-7222-8333-777788889999";
    let done = parked_experiment_task(&s, "Finished", done_id).await;
    let running = parked_experiment_task(&s, "Still running", running_id).await;
    // A stand-in `systemslab` CLI: the state of experiment <id> is the file
    // lab/<id>.
    let lab = s.tmp.path().join("lab");
    std::fs::create_dir_all(&lab).unwrap();
    std::fs::write(lab.join(done_id), "success").unwrap();
    std::fs::write(lab.join(running_id), "running").unwrap();
    let cfg = resume_config(&s, &lab);
    let mut client =
        McpProc::start_env_vars(&s, &cfg, &[("AUTOBAHN_TEST_RESUME_EVERY_MS", "200")]).await;

    // The finished one is dispatched and its job runs to review.
    let t0 = std::time::Instant::now();
    while task(&s, &done).await["task"]["state"] != "review" || attempts(&s, &done).await.is_empty()
    {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the running client did not resume {done}: {}",
            task(&s, &done).await["task"]
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let a = attempts(&s, &done).await;
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].worker.as_deref(), Some("writeup"));
    // Several passes later the running one is still blocked, unleased, and
    // has no attempt.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let t = task(&s, &running).await;
    assert_eq!(t["task"]["state"], "blocked", "{t}");
    assert!(t["task"]["lease_holder"].is_null(), "{t}");
    assert!(attempts(&s, &running).await.is_empty());

    // It finishes: the next pass dispatches it.
    std::fs::write(lab.join(running_id), "failure").unwrap();
    let t0 = std::time::Instant::now();
    while task(&s, &running).await["task"]["state"] != "review"
        || attempts(&s, &running).await.is_empty()
    {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the running client did not resume {running}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(attempts(&s, &running).await.len(), 1);
    assert_eq!(attempts(&s, &done).await.len(), 1);
    client.stdin = None;
    let _ = client.child.wait().await;
}

/// AB-183: a dispatched worker's own client (`AUTOBAHN_WORKER` set) runs no
/// resume loop, even with `[resume.projects]` configured and a parked task
/// whose experiment has finished.
#[tokio::test]
async fn a_workers_client_does_not_resume_parked_experiment_tasks() {
    let s = setup().await;
    let done_id = "01a251f1-1111-7222-8333-444455556666";
    let done = parked_experiment_task(&s, "Finished", done_id).await;
    let lab = s.tmp.path().join("lab");
    std::fs::create_dir_all(&lab).unwrap();
    std::fs::write(lab.join(done_id), "success").unwrap();
    let cfg = resume_config(&s, &lab);
    let mut client = McpProc::start_env_vars(
        &s,
        &cfg,
        &[
            ("AUTOBAHN_TEST_RESUME_EVERY_MS", "200"),
            ("AUTOBAHN_WORKER", "some-job"),
        ],
    )
    .await;
    // Many passes' worth of time: the task stays blocked with no attempt.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let t = task(&s, &done).await;
    assert_eq!(t["task"]["state"], "blocked", "{t}");
    assert!(t["task"]["lease_holder"].is_null(), "{t}");
    assert!(attempts(&s, &done).await.is_empty());
    client.stdin = None;
    let _ = client.child.wait().await;
}

// ---------------------------------------------------------------------------
// Stage 2 (docs/design.md, "Stage 2: recovery that finishes jobs", S13).

/// The gated worker without its handoff file.
fn gated_no_handoff(s: &Setup) -> WorkerConfig {
    let body: String = gated_script()
        .lines()
        .filter(|l| !l.contains("AUTOBAHN_HANDOFF_PATH"))
        .map(|l| format!("{l}\n"))
        .collect();
    worker(&script(s, "gated-nohandoff.sh", &body))
}

/// Wait until a job's supervisor process has exited. `supervisor.lock` is
/// released before the process ends, and the process logs to
/// `supervisor.log` after that (the rmcp serve task's shutdown lines), so
/// the lock being free does not mean the log is final.
async fn wait_supervisor_exit(s: &Setup, id: &str, secs: u64) {
    let pid = owner_pid(s, id);
    assert!(
        wait_gone(pid, secs).await,
        "supervisor {pid} of job {id} did not exit within {secs} s"
    );
}

/// Wait until a job's `supervisor.lock` is free.
async fn wait_lock_free(s: &Setup, id: &str, secs: u64) {
    let t = std::time::Instant::now();
    while autobahn_client::procs::try_lock_existing(&ctl(s, id).join("supervisor.lock"))
        .unwrap()
        .is_none()
    {
        assert!(
            t.elapsed() < Duration::from_secs(secs),
            "supervisor.lock stayed held"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// S4: a worker that exits without a handoff file sends the task to `ready`
/// with the recovery note and the log tail.
#[tokio::test]
async fn recovery_of_a_worker_with_no_handoff_file_releases_to_ready() {
    let s = setup().await;
    let d = D::new(gated_no_handoff(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(&s, &job.id).await;
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&job.id).await.unwrap();
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    let j = wait_done(&d2, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("supervisor_lost"), "{j:?}");
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "ready");
    let body = t["latest_handoff"]["body"].as_str().unwrap();
    assert!(
        body.contains(&format!(
            "The supervisor of job {} died in phase running",
            job.id
        )),
        "{body}"
    );
    assert!(body.contains("gated worker done"), "{body}");
}

/// Recovery reads the worker's HEAD only in a tree that passes its check
/// (AB-4850). The worker pointed its tree's `.git` at another clone and
/// committed there; finish refuses the tree, and the supervisor dies after
/// that error. Recovery's handoff then names no "last commit" from that
/// clone, and no push of it is looked for.
#[tokio::test]
async fn recovery_reads_no_head_through_a_clone_the_trees_git_names() {
    let s = setup().await;
    let decoy = s.tmp.path().join("decoy");
    let body = format!(
        "echo work > work.txt\n\
         b=$(git symbolic-ref --short HEAD)\n\
         git clone --quiet \"$(git remote get-url origin)\" {d}\n\
         git -C {d} checkout --quiet -b \"$b\"\n\
         git -C {d} -c user.name=t -c user.email=t@example.com commit -q --allow-empty -m decoy\n\
         printf 'gitdir: %s/.git\\n' {d} > .git\n\
         echo redirected worker done",
        d = decoy.display()
    );
    let w = worker(&script(&s, "redirect.sh", &body));
    let mut b = D::new(w.clone());
    b.hooks.exit_after = Some("after_finish_error".into());
    let d = b.build(&s);
    let id = match d.dispatch("WEB-1", "pi-local", &s.repo).await {
        Ok(j) => j.id,
        Err(_) => only_job(&s),
    };
    wait_file(&ctl(&s, &id).join("hook-exited-after_finish_error"), 60).await;
    wait_lock_free(&s, &id, 10).await;
    let d2 = D::new(w).build(&s);
    d2.job(&id).await.unwrap();
    let j = wait_done(&d2, &id, 60).await;
    assert_eq!(j.end.as_deref(), Some("failed"), "{j:?}");
    let decoy_head = git(&decoy, &["rev-parse", "HEAD"]);
    assert_ne!(
        decoy_head,
        git(&decoy, &["rev-parse", "origin/main"]),
        "the worker's commit in the clone is not there"
    );
    let t = task(&s, "WEB-1").await;
    let body = t["latest_handoff"]["body"].as_str().unwrap();
    assert!(body.contains("died in phase finishing"), "{body}");
    assert!(body.contains("failed its check"), "{body}");
    assert!(!body.contains(&decoy_head), "{body}");
    assert!(!body.contains("The worker's last commit is"), "{body}");
}

/// S8: `cancel_job` while recovery watches stops the worker.
#[tokio::test]
async fn cancel_while_recovery_watches_stops_the_worker() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(&s, &job.id).await;
    let wp = worker_pid(&s, &job.id);
    let child = read_pid(&job_dir(&s, &job.id).join("child.pid"));
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&job.id).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let d3 = D::new(gated(&s)).build(&s);
    tokio::time::timeout(Duration::from_secs(60), d3.cancel(&job.id))
        .await
        .expect("cancel_job timed out")
        .unwrap();
    let j = wait_done(&d3, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("canceled"), "{j:?}");
    assert!(wait_gone(wp, 5).await, "the worker survived");
    assert!(wait_gone(child, 5).await, "the worker's child survived");
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "ready");
}

/// S12: another actor claimed the task after the supervisor died. The work
/// goes to the side branch and the other actor keeps the lease.
#[tokio::test]
async fn a_late_recovery_after_another_actors_claim_uses_the_side_branch() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = finished_without_owner(&s, &d).await;
    let o = other_tracker(&s);
    let _: Value = o
        .call("release_task", json!({ "task": "WEB-1", "force": true }))
        .await
        .unwrap();
    let _: Value = o
        .call("claim_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap();
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&job.id).await.unwrap();
    let j = wait_done(&d2, &job.id, 60).await;
    let side = format!("task/web-1-{}", job.id);
    let tip = remote_tip(&s, &side);
    assert_eq!(
        git(&s.remote, &["show", &format!("{tip}:work.txt")]),
        "work"
    );
    assert!(!branch_on_remote(&s, "task/web-1"));
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["lease_holder"], "alice/other");
    let err = j.error.clone().unwrap_or_default();
    assert!(err.contains(&side), "{err}");
    assert_eq!(
        j.code.as_ref().map(|c| c.commit.as_str()),
        Some(tip.as_str())
    );
}

/// S13 (finding 1): an expired lease the server has not swept is still the
/// job's own; recovery re-claims it and finishes.
#[tokio::test]
async fn an_expired_unswept_lease_is_reclaimed() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = finished_without_owner(&s, &d).await;
    expire_leases(&s).await;
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&job.id).await.unwrap();
    let j = wait_done(&d2, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("supervisor_lost"), "{j:?}");
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review", "{t}");
    let tip = remote_tip(&s, "task/web-1");
    assert_eq!(
        git(&s.remote, &["show", &format!("{tip}:work.txt")]),
        "work"
    );
    assert!(
        after_claim(&t, &job.id)
            .iter()
            .any(|e| e["kind"] == "task_claimed"
                && e["data"]["agent"]["session_id"] == job.id.as_str()),
        "no re-claim"
    );
}

/// A gated job whose supervisor was SIGKILLed, a first recovery started by
/// a `Dispatcher` with `exit_after = point`, the worker let go, and that
/// recovery dead at the point. Returns the job.
async fn first_recovery_dies_at(
    s: &Setup,
    w: WorkerConfig,
    point: &str,
) -> autobahn_client::dispatch::Job {
    let d = D::new(w.clone()).build(s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(s, &job.id).await;
    let mut b = D::new(w);
    b.hooks.exit_after = Some(point.into());
    let d2 = b.build(s);
    d2.job(&job.id).await.unwrap();
    std::fs::write(job_dir(s, &job.id).join("go"), "").unwrap();
    wait_file(&ctl(s, &job.id).join(format!("hook-exited-{point}")), 60).await;
    wait_lock_free(s, &job.id, 10).await;
    job
}

/// S15 (finding 5): a recovery that dies after recording `finish_input`
/// has moved `recovering_from` on, so the next one does not re-read a
/// removed handoff file.
#[tokio::test]
async fn a_recovery_dead_after_finish_input_resumes_from_finishing() {
    let s = setup().await;
    let job = first_recovery_dies_at(&s, gated(&s), "after_finish_input").await;
    assert_eq!(state(&s, &job.id)["recovering_from"], "finishing");
    let d3 = D::new(gated(&s)).build(&s);
    d3.job(&job.id).await.unwrap();
    wait_done(&d3, &job.id, 60).await;
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    let hs: Vec<Value> = after_claim(&t, &job.id)
        .into_iter()
        .filter(|e| e["kind"] == "handoff_written" && e["actor"] == "alice/pi-local")
        .collect();
    assert_eq!(hs.len(), 1, "{hs:?}");
    assert!(
        t["latest_handoff"]["body"]
            .as_str()
            .unwrap()
            .contains("UNPRINTED-LINE")
    );
    assert!(!branch_on_remote(&s, &format!("task/web-1-{}", job.id)));
}

/// S35: S7's decision is kept in `finish_input`, so it survives the
/// handoff file's removal. With a handoff file the task goes to `review`;
/// the control, without one, goes to `ready`.
#[tokio::test]
async fn the_recovered_decision_survives_the_handoff_files_removal() {
    for (with_handoff, succeeded, end_state) in [(true, true, "review"), (false, false, "ready")] {
        let s = setup().await;
        let w = if with_handoff {
            gated(&s)
        } else {
            gated_no_handoff(&s)
        };
        let job = first_recovery_dies_at(&s, w, "after_finish_input").await;
        let st = state(&s, &job.id);
        assert_eq!(st["finish_input"]["recovered"], true, "{st}");
        assert_eq!(st["finish_input"]["succeeded"], succeeded, "{st}");
        assert_eq!(st["finish_input"]["worker_end"], "unknown", "{st}");
        assert!(!job.worktree.join(".autobahn-handoff.md").exists());
        let d3 = D::new(gated(&s)).build(&s);
        d3.job(&job.id).await.unwrap();
        wait_done(&d3, &job.id, 60).await;
        assert_eq!(
            task(&s, "WEB-1").await["task"]["state"],
            end_state,
            "with handoff: {with_handoff}"
        );
    }
}

/// S16: a recovery that dies right after its release is found `Released`
/// by the next one, which records it and writes nothing more.
#[tokio::test]
async fn a_recovery_dead_after_its_release_is_found_released() {
    let s = setup().await;
    let job = first_recovery_dies_at(&s, gated(&s), "after_release_call").await;
    let st = state(&s, &job.id);
    assert_eq!(st["finish_returned"], false, "{st}");
    let d3 = D::new(gated(&s)).build(&s);
    d3.job(&job.id).await.unwrap();
    let j = wait_done(&d3, &job.id, 60).await;
    let st = state(&s, &job.id);
    assert_eq!(st["released"], true, "{st}");
    let tip = remote_tip(&s, "task/web-1");
    assert_eq!(
        j.code.as_ref().map(|c| c.commit.as_str()),
        Some(tip.as_str())
    );
    assert!(j.handoff.is_some(), "{j:?}");
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    let n = after_claim(&t, &job.id)
        .iter()
        .filter(|e| e["kind"] == "handoff_written")
        .count();
    assert_eq!(n, 1);
    assert!(!branch_on_remote(&s, &format!("task/web-1-{}", job.id)));
    let a = attempts(&s, "WEB-1").await;
    assert_eq!(a.len(), 1, "{a:?}");
    assert_eq!(
        a[0].code.as_ref().map(|c| c.commit.as_str()),
        Some(tip.as_str())
    );
}

/// S18 (the 2026-12-13 case): a supervisor that dies in `finishing` before
/// `finish` has its job finished by recovery: the commit reaches the task
/// branch and the job keeps its real outcome.
#[tokio::test]
async fn a_supervisor_dead_in_finishing_before_finish_is_finished_by_recovery() {
    let s = setup().await;
    let mut b = D::new(quick(&s));
    b.hooks.exit_after = Some("after_handoff_removed".into());
    let d = b.build(&s);
    let id = match d.dispatch("WEB-1", "pi-local", &s.repo).await {
        Ok(j) => j.id,
        Err(_) => only_job(&s),
    };
    let j = wait_done(&d, &id, 60).await;
    let tip = remote_tip(&s, "task/web-1");
    assert_eq!(
        git(&s.remote, &["show", &format!("{tip}:quick.txt")]),
        "quick"
    );
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    assert!(
        t["latest_handoff"]["body"]
            .as_str()
            .unwrap()
            .contains("UNPRINTED-LINE")
    );
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    assert!(
        j.warnings.iter().any(|w| w.contains("recovery ran finish")),
        "{j:?}"
    );
}

/// S22 (finding 6): `stopping` with no worker (a queued job) is released
/// into its prior state with no push and no attempt.
#[tokio::test]
async fn a_queued_job_dead_while_stopping_is_released() {
    let s = setup().await;
    let mut w = gated(&s);
    w.max_jobs = Some(1);
    let d = D::new(w.clone()).build(&s);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let mut b = D::new(w.clone());
    b.hooks.exit_after = Some("after_stopping".into());
    let db = b.build(&s);
    let bj = db.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    assert_eq!(bj.phase.as_deref(), Some("queued"));
    kill(owner_pid(&s, &bj.id), libc::SIGTERM);
    wait_file(&ctl(&s, &bj.id).join("hook-exited-after_stopping"), 30).await;
    wait_lock_free(&s, &bj.id, 10).await;
    let d3 = D::new(w).build(&s);
    d3.job(&bj.id).await.unwrap();
    wait_done(&d3, &bj.id, 60).await;
    let t = task(&s, "WEB-2").await;
    assert_eq!(t["task"]["state"], "ready", "{t}");
    let rel = t["history"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|e| e["kind"] == "task_released")
        .cloned()
        .unwrap();
    assert!(
        rel.to_string().contains(&format!("autobahn job {}", bj.id)),
        "{rel}"
    );
    assert!(!branch_on_remote(&s, &format!("task/web-2-{}", bj.id)));
    assert!(attempts(&s, "WEB-2").await.is_empty());
    // No attempt was built: none was sent, kept or rejected.
    for f in ["attempt.pending.json", "attempt.rejected.json"] {
        assert!(!ctl(&s, &bj.id).join(f).exists(), "{f}");
    }
    let st = state(&s, &bj.id);
    assert!(
        !st["job"]["error"]
            .as_str()
            .unwrap_or("")
            .contains("attempt"),
        "{st}"
    );
    std::fs::write(job_dir(&s, &a.id).join("go"), "").unwrap();
    wait_done(&d, &a.id, 60).await;
}

/// S23: `stopping` with a worker. The dead supervisor released the task
/// with the stop handoff naming the side branch; recovery pushes the work
/// there and uploads one attempt.
#[tokio::test]
async fn recovery_from_stopping_pushes_the_side_branch() {
    let s = setup().await;
    let mut b = D::new(gated(&s));
    b.hooks.exit_after = Some("after_stop_released".into());
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    kill(owner_pid(&s, &job.id), libc::SIGTERM);
    wait_file(
        &ctl(&s, &job.id).join("hook-exited-after_stop_released"),
        60,
    )
    .await;
    wait_lock_free(&s, &job.id, 10).await;
    let side = format!("task/web-1-{}", job.id);
    let t = task(&s, "WEB-1").await;
    assert!(
        t["latest_handoff"]["body"]
            .as_str()
            .unwrap()
            .contains(&side),
        "{}",
        t["latest_handoff"]
    );
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&job.id).await.unwrap();
    wait_done(&d2, &job.id, 60).await;
    let tip = remote_tip(&s, &side);
    assert_eq!(
        git(&s.remote, &["show", &format!("{tip}:work.txt")]),
        "work"
    );
    assert_eq!(attempts(&s, "WEB-1").await.len(), 1);
}

/// S34: a `cancel` file found at recovery's start is honoured: the worker is
/// killed with `kill_reason = canceled`.
#[tokio::test]
async fn a_cancel_file_found_at_recovery_start_cancels() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(&s, &job.id).await;
    let wp = worker_pid(&s, &job.id);
    let child = read_pid(&job_dir(&s, &job.id).join("child.pid"));
    std::fs::write(ctl(&s, &job.id).join("cancel"), "").unwrap();
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&job.id).await.unwrap();
    let j = wait_done(&d2, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("canceled"), "{j:?}");
    assert_eq!(state(&s, &job.id)["kill_reason"], "canceled");
    assert!(wait_gone(wp, 5).await);
    assert!(wait_gone(child, 5).await);
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "ready");
}

/// S36: stage 2 writes schema 2, with no `stage1_owned`.
#[tokio::test]
async fn a_new_job_has_schema_2() {
    let s = setup().await;
    let p = s.tmp.path().join("pause");
    let mut b = D::new(quick(&s));
    b.hooks.pause = Some(("before_gate".into(), p.clone()));
    let d = b.build(&s);
    let dd = d.clone();
    let repo = s.repo.clone();
    let h = tokio::spawn(async move { dd.dispatch("WEB-1", "pi-local", &repo).await });
    wait_file(&s.tmp.path().join("pause.paused"), 30).await;
    let id = only_job(&s);
    let st = state(&s, &id);
    assert_eq!(st["schema"], 2, "{st}");
    assert!(
        st.get("stage1_owned")
            .is_none_or(|v| v.is_null() || v == false),
        "{st}"
    );
    std::fs::write(&p, "").unwrap();
    let _ = h.await.unwrap();
    wait_done(&d, &id, 60).await;
}

/// S6: the idle deadline runs while recovery watches.
#[tokio::test]
async fn recovery_stops_an_idle_worker() {
    let s = setup().await;
    let mut b = D::new(gated(&s));
    b.hooks.idle_timeout_ms = Some(2000);
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(&s, &job.id).await;
    let wp = worker_pid(&s, &job.id);
    let mut b2 = D::new(gated(&s));
    b2.hooks.idle_timeout_ms = Some(2000);
    let d2 = b2.build(&s);
    let t = std::time::Instant::now();
    d2.job(&job.id).await.unwrap();
    // 60 s, as most recovery tests wait. The finish runs about 40 short git
    // processes, which took about 1 s on an idle machine and 7.5 to 9.8 s
    // under load (AB-562). The limit still tests the idle deadline: without
    // it the job would run to its 5 minute cap.
    let j = wait_done(&d2, &job.id, 60).await;
    assert!(t.elapsed() < Duration::from_secs(60));
    assert_eq!(j.end.as_deref(), Some("timed_out"), "{j:?}");
    assert!(wait_gone(wp, 2).await);
}

/// S7: `extend_job` while recovery watches moves its deadline.
#[tokio::test]
async fn extend_job_while_recovery_watches_moves_the_deadline() {
    let s = setup().await;
    let mut b = D::new(gated(&s));
    b.hooks.idle_timeout_ms = Some(2000);
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(&s, &job.id).await;
    let wp = worker_pid(&s, &job.id);
    let mut b2 = D::new(gated(&s));
    b2.hooks.idle_timeout_ms = Some(2000);
    let d2 = b2.build(&s);
    let before = d2.job(&job.id).await.unwrap().deadline_ms;
    d2.extend(&job.id, 1).await.unwrap();
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(alive(wp), "the worker was stopped at the idle deadline");
    let after = state(&s, &job.id)["deadline_ms"].as_u64();
    assert!(after > before, "{before:?} -> {after:?}");
    d2.cancel(&job.id).await.unwrap();
    wait_done(&d2, &job.id, 60).await;
}

/// S14: a claim by another session of the worker's actor races the
/// re-claim. S2's second `get_task` finds it; the work goes to the side
/// branch and the other session keeps its lease.
#[tokio::test]
async fn a_same_actor_claim_racing_the_reclaim_is_left_alone() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = finished_without_owner(&s, &d).await;
    sweep_leases(&s).await;
    let p = s.tmp.path().join("pause");
    let mut b = D::new(gated(&s));
    b.hooks.pause = Some(("after_reclaim".into(), p.clone()));
    let d2 = b.build(&s);
    find_until_paused(&d2, &s, &job.id, 30).await;
    leases_without_session(&s).await;
    let c: Value = worker_tracker(&s)
        .call(
            "claim_task",
            json!({
                "task": "WEB-1",
                "lease_minutes": 10,
                "agent": { "agent": "pi", "session_id": "another-session" },
            }),
        )
        .await
        .unwrap();
    let expires = c["task"]["lease_expires_at"].clone();
    assert!(!expires.is_null(), "{c}");
    std::fs::write(&p, "").unwrap();
    let j = wait_done(&d2, &job.id, 60).await;
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "in_progress");
    assert_eq!(t["task"]["lease_holder"], "alice/pi-local");
    assert_eq!(t["task"]["lease_expires_at"], expires);
    let h = t["history"].as_array().unwrap();
    let i = h
        .iter()
        .rposition(|e| {
            // A claim by the lease holder's actor is recorded as a renewal.
            (e["kind"] == "task_claimed" || e["kind"] == "lease_renewed")
                && e["data"]["agent"]["session_id"] == "another-session"
        })
        .unwrap_or_else(|| panic!("{h:#?}"));
    assert!(
        !h[i + 1..]
            .iter()
            .any(|e| e["kind"] == "task_released" || e["kind"] == "handoff_written"),
        "{:?}",
        &h[i + 1..]
    );
    let side = format!("task/web-1-{}", job.id);
    assert!(branch_on_remote(&s, &side));
    assert!(!branch_on_remote(&s, "task/web-1"), "the task branch moved");
    assert!(j.error.unwrap_or_default().contains(&side));
}

/// S17: a recovery that dies after its side-branch handoff; the next one
/// writes no second handoff.
#[tokio::test]
async fn a_recovery_dead_after_its_side_handoff_writes_no_second_one() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = finished_without_owner(&s, &d).await;
    sweep_leases(&s).await;
    edit_body(&s).await;
    let mut b = D::new(gated(&s));
    b.hooks.exit_after = Some("after_side_handoff".into());
    let d2 = b.build(&s);
    d2.job(&job.id).await.unwrap();
    wait_file(&ctl(&s, &job.id).join("hook-exited-after_side_handoff"), 60).await;
    wait_lock_free(&s, &job.id, 10).await;
    let d3 = D::new(gated(&s)).build(&s);
    d3.job(&job.id).await.unwrap();
    let j = wait_done(&d3, &job.id, 60).await;
    let side = format!("task/web-1-{}", job.id);
    assert!(j.error.clone().unwrap_or_default().contains(&side), "{j:?}");
    let t = task(&s, "WEB-1").await;
    let h = t["history"].as_array().unwrap();
    let edit = h.iter().rposition(|e| e["kind"] == "task_updated").unwrap();
    let hs: Vec<&Value> = h[edit + 1..]
        .iter()
        .filter(|e| e["kind"] == "handoff_written")
        .collect();
    assert_eq!(hs.len(), 1, "{hs:?}");
    assert_eq!(hs[0]["data"]["agent"]["session_id"], job.id.as_str());
}

/// S20: a whole-machine restart, simulated. Both supervisors and both
/// workers are dead and both leases swept; the client's startup scan
/// finishes both jobs.
#[tokio::test]
async fn the_startup_scan_finishes_jobs_after_a_restart() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let b = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    for j in [&a, &b] {
        kill_supervisor(&s, &j.id).await;
    }
    for j in [&a, &b] {
        let wp = worker_pid(&s, &j.id);
        std::fs::write(job_dir(&s, &j.id).join("go"), "").unwrap();
        assert!(wait_gone(wp, 10).await);
        assert!(j.worktree.join(".autobahn-handoff.md").is_file());
        let child = read_pid(&job_dir(&s, &j.id).join("child.pid"));
        // SAFETY: kill has no memory-safety preconditions.
        unsafe {
            libc::kill(child, libc::SIGKILL);
        }
    }
    sweep_leases(&s).await;
    let d3 = D::new(gated(&s)).build(&s);
    d3.recover_dead_jobs().await;
    for (j, t, br) in [(&a, "WEB-1", "task/web-1"), (&b, "WEB-2", "task/web-2")] {
        // Read the state file, not `wait_job`: a wait would find the job
        // and start its recovery itself.
        let t0 = std::time::Instant::now();
        while state(&s, &j.id)["phase"] != "done" {
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "the startup scan did not finish {t}: {}",
                state(&s, &j.id)
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(task(&s, t).await["task"]["state"], "review", "{t}");
        let tip = remote_tip(&s, br);
        assert_eq!(
            git(&s.remote, &["show", &format!("{tip}:work.txt")]),
            "work"
        );
    }
}

/// S24: SIGTERM to a recovery that watches runs the stop path: the worker
/// is stopped, its work goes to the side branch, and the task is released.
#[tokio::test]
async fn sigterm_to_a_watching_recovery_stops_the_job() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(&s, &job.id).await;
    let wp = worker_pid(&s, &job.id);
    let child = read_pid(&job_dir(&s, &job.id).join("child.pid"));
    let mut b = D::new(gated(&s));
    b.hooks.term_grace_ms = Some(2000);
    let d2 = b.build(&s);
    d2.job(&job.id).await.unwrap();
    let t0 = std::time::Instant::now();
    while state(&s, &job.id)["watch_started_mono_ms"].is_null() {
        assert!(t0.elapsed() < Duration::from_secs(30));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    kill(owner_pid(&s, &job.id), libc::SIGTERM);
    assert!(wait_gone(wp, 4).await, "the worker survived");
    assert!(wait_gone(child, 4).await, "the worker's child survived");
    let j = wait_done(&d2, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("terminated"), "{j:?}");
    // The reason is written before the kill (S6), not left empty.
    assert_eq!(state(&s, &job.id)["kill_reason"], "terminated");
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "ready");
    let side = format!("task/web-1-{}", job.id);
    assert!(
        t["latest_handoff"]["body"]
            .as_str()
            .unwrap()
            .contains(&side),
        "{}",
        t["latest_handoff"]
    );
}

/// S25: SIGTERM to a recovery outside the watch is only recorded.
#[tokio::test]
async fn sigterm_to_a_recovery_outside_the_watch_is_recorded() {
    let s = setup().await;
    let p = s.tmp.path().join("pause");
    let mut b = D::new(quick(&s));
    b.hooks.exit_after = Some("after_handoff_removed".into());
    b.hooks.pause = Some(("recovery_before_finish".into(), p.clone()));
    let d = b.build(&s);
    let id = match d.dispatch("WEB-1", "pi-local", &s.repo).await {
        Ok(j) => j.id,
        Err(_) => only_job(&s),
    };
    // Dispatch's own wait may already have started the recovery.
    wait_file(&ctl(&s, &id).join("hook-exited-after_handoff_removed"), 30).await;
    // The hook creates its file before it SIGKILLs the supervisor, so a
    // finder can still find the lock held.
    find_until_paused(&d, &s, &id, 30).await;
    kill(owner_pid(&s, &id), libc::SIGTERM);
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::fs::write(&p, "").unwrap();
    let j = wait_done(&d, &id, 60).await;
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
    assert!(
        j.warnings
            .iter()
            .any(|w| w.contains("got SIGTERM") && w.contains("finished anyway")),
        "{j:?}"
    );
}

/// S26 (S4): a live supervisor re-claims at its next renewal after its
/// lease was swept, before the worker finishes.
#[tokio::test]
async fn a_live_supervisor_reclaims_at_its_next_renewal() {
    let s = setup().await;
    let mut b = D::new(gated(&s));
    b.hooks.renew_every_ms = Some(1000);
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    sweep_leases(&s).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    // The server's clock: it runs in this process.
    let mark = chrono::Utc::now();
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    wait_done(&d, &job.id, 60).await;
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    let after = after_claim(&t, &job.id);
    let swept = after
        .iter()
        .position(|e| e["kind"] == "lease_expired")
        .unwrap_or_else(|| panic!("{after:#?}"));
    let reclaim = after[swept..]
        .iter()
        .find(|e| e["kind"] == "task_claimed")
        .expect("no re-claim");
    let at: chrono::DateTime<chrono::Utc> = reclaim["at"].as_str().unwrap().parse().unwrap();
    assert!(at <= mark, "re-claimed at {at}, after {mark}");
    let tip = remote_tip(&s, "task/web-1");
    assert_eq!(
        git(&s.remote, &["show", &format!("{tip}:work.txt")]),
        "work"
    );
}

/// S27: a live supervisor whose task another actor took lets the worker
/// finish and pushes its work to the side branch.
#[tokio::test]
async fn a_live_supervisor_whose_task_was_taken_uses_the_side_branch() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    let o = other_tracker(&s);
    let _: Value = o
        .call("release_task", json!({ "task": "WEB-1", "force": true }))
        .await
        .unwrap();
    let _: Value = o
        .call("claim_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap();
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    wait_done(&d, &job.id, 60).await;
    let side = format!("task/web-1-{}", job.id);
    let tip = remote_tip(&s, &side);
    assert_eq!(
        git(&s.remote, &["show", &format!("{tip}:work.txt")]),
        "work"
    );
    assert!(!branch_on_remote(&s, "task/web-1"));
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["lease_holder"], "alice/other");
    let a = attempts(&s, "WEB-1").await;
    assert_eq!(a.len(), 1);
    let a = serde_json::to_value(&a[0]).unwrap();
    assert_eq!(a["code"]["branch"], side.as_str(), "{a}");
    // The worker ran to its end: its handoff, written after `go`, is the
    // body the job recorded.
    let st = state(&s, &job.id);
    assert!(
        st["finish_input"]["body"]
            .as_str()
            .unwrap_or("")
            .contains("UNPRINTED-LINE"),
        "{st}"
    );
}

/// S28 (S2 step 5): no response before the push. The supervisor exits at
/// its resume point; a later recovery pushes to the task branch.
#[tokio::test]
async fn no_response_before_the_push_leaves_the_job_for_recovery() {
    let s = setup().await;
    let gone = s.tmp.path().join("unreachable");
    let mut b = D::new(gated(&s));
    b.hooks.retry_budget_ms = Some(3000);
    b.hooks.retry_first_delay_ms = Some(50);
    b.hooks.server_unreachable_while = Some(gone.clone());
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    std::fs::write(&gone, "").unwrap();
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    wait_lock_free(&s, &job.id, 10).await;
    let st = state(&s, &job.id);
    assert_eq!(st["phase"], "finishing", "{st}");
    assert_eq!(st["finish_returned"], false, "{st}");
    assert!(st["lease_lost"].is_null(), "{st}");
    assert!(!branch_on_remote(&s, "task/web-1"));
    assert!(!branch_on_remote(&s, &format!("task/web-1-{}", job.id)));
    std::fs::remove_file(&gone).unwrap();
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&job.id).await.unwrap();
    wait_done(&d2, &job.id, 60).await;
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
    let tip = remote_tip(&s, "task/web-1");
    assert_eq!(
        git(&s.remote, &["show", &format!("{tip}:work.txt")]),
        "work"
    );
}

/// S29: the skew margin. Recovery's clock runs 56 minutes ahead, so the
/// re-claimed 60-minute lease leaves it 4 minutes; the work goes to the
/// side branch.
#[tokio::test]
async fn a_reclaim_inside_the_skew_margin_uses_the_side_branch() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = finished_without_owner(&s, &d).await;
    sweep_leases(&s).await;
    let mut b = D::new(gated(&s));
    b.hooks.clock_offset_ms = Some(56 * 60 * 1000);
    let d2 = b.build(&s);
    d2.job(&job.id).await.unwrap();
    let j = wait_done(&d2, &job.id, 60).await;
    let side = format!("task/web-1-{}", job.id);
    assert!(branch_on_remote(&s, &side));
    assert!(!branch_on_remote(&s, "task/web-1"));
    assert!(j.error.unwrap_or_default().contains(&side));
    let st = state(&s, &job.id);
    let reason = st["lease_lost"]["reason"].as_str().unwrap_or("");
    assert!(reason.contains("clock"), "{st}");
}

/// S32: no side handoff over another session of the same actor.
#[tokio::test]
async fn no_side_handoff_over_another_session_of_the_worker_actor() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = finished_without_owner(&s, &d).await;
    sweep_leases(&s).await;
    let w = worker_tracker(&s);
    let _: Value = w
        .call(
            "claim_task",
            json!({
                "task": "WEB-1",
                "lease_minutes": 10,
                "agent": { "agent": "pi", "session_id": "another-session" },
            }),
        )
        .await
        .unwrap();
    let _: Value = w
        .call(
            "release_task",
            json!({
                "task": "WEB-1",
                "handoff": {
                    "body": "H from another session",
                    "agent": { "agent": "pi", "session_id": "another-session" },
                },
            }),
        )
        .await
        .unwrap();
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&job.id).await.unwrap();
    let j = wait_done(&d2, &job.id, 60).await;
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["latest_handoff"]["body"], "H from another session");
    let h = t["history"].as_array().unwrap();
    let i = h
        .iter()
        .rposition(|e| e["kind"] == "task_released")
        .unwrap();
    assert!(
        !h[i + 1..].iter().any(|e| e["kind"] == "handoff_written"),
        "{:?}",
        &h[i + 1..]
    );
    let side = format!("task/web-1-{}", job.id);
    assert!(branch_on_remote(&s, &side));
    assert!(j.error.unwrap_or_default().contains(&side));
}

/// S38: a release with no note on a schema-2 job is not the job's own.
#[tokio::test]
async fn a_release_with_no_note_is_not_the_jobs_own() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = finished_without_owner(&s, &d).await;
    leases_without_session(&s).await;
    let _: Value = worker_tracker(&s)
        .call(
            "release_task",
            json!({ "task": "WEB-1", "state": "review", "handoff": { "body": "H" } }),
        )
        .await
        .unwrap();
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&job.id).await.unwrap();
    let j = wait_done(&d2, &job.id, 60).await;
    let side = format!("task/web-1-{}", job.id);
    let tip = remote_tip(&s, &side);
    assert!(!branch_on_remote(&s, "task/web-1"));
    assert_eq!(
        j.code.as_ref().map(|c| c.commit.as_str()),
        Some(tip.as_str())
    );
    assert!(j.error.unwrap_or_default().contains(&side));
    assert_eq!(task(&s, "WEB-1").await["latest_handoff"]["body"], "H");
}

/// S39: a renewal with no response does not end the watch.
#[tokio::test]
async fn a_renewal_with_no_response_does_not_end_the_watch() {
    let s = setup().await;
    let gone = s.tmp.path().join("unreachable");
    let build = |s: &Setup| {
        let mut b = D::new(gated(s));
        b.hooks.renew_every_ms = Some(1000);
        b.hooks.retry_budget_ms = Some(2000);
        b.hooks.retry_first_delay_ms = Some(50);
        b.hooks.server_unreachable_while = Some(gone.clone());
        b.build(s)
    };
    let d = build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(&s, &job.id).await;
    let wp = worker_pid(&s, &job.id);
    let d2 = build(&s);
    d2.job(&job.id).await.unwrap();
    let t0 = std::time::Instant::now();
    while state(&s, &job.id)["watch_started_mono_ms"].is_null() {
        assert!(t0.elapsed() < Duration::from_secs(30));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let rp = owner_pid(&s, &job.id);
    std::fs::write(&gone, "").unwrap();
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(alive(rp), "the recovery exited");
    let st = state(&s, &job.id);
    assert_eq!(st["phase"], "recovering", "{st}");
    assert_eq!(st["recovering_from"], "running", "{st}");
    assert!(alive(wp));
    std::fs::remove_file(&gone).unwrap();
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    wait_done(&d2, &job.id, 60).await;
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
    assert!(branch_on_remote(&s, "task/web-1"));
}

/// S3: a worker that re-execs keeps its pid and start time, so recovery
/// still watches it. The exec'd process (this test binary, whose
/// environment macOS lets a process read) has no `AUTOBAHN_*` variable.
#[tokio::test]
async fn recovery_watches_a_worker_that_reexecs() {
    let s = setup().await;
    let argv: Vec<String> = sleeper_argv().iter().map(|a| format!("'{a}'")).collect();
    let body = format!(
        "echo work > work.txt\n\
         printf '## Goal\\nx\\n## Done\\nwork\\nUNPRINTED-LINE\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n\
         touch \"$AUTOBAHN_JOB_DIR/started\"\n\
         exec env -i SLEEPER_WAIT_FOR=\"$AUTOBAHN_JOB_DIR/go\" HYGIENE_SKIP=1 {}\n",
        argv.join(" ")
    );
    let w = worker(&script(&s, "reexec.sh", &body));
    let d = D::new(w.clone()).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(&s, &job.id).await;
    let wp = worker_pid(&s, &job.id);
    let d2 = D::new(w).build(&s);
    d2.job(&job.id).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(alive(wp), "recovery killed the worker");
    let j = d2.job(&job.id).await.unwrap();
    assert_ne!(j.phase.as_deref(), Some("done"), "{j:?}");
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    wait_done(&d2, &job.id, 60).await;
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
}

/// S31: a stage-1 state file has no monotonic deadlines; recovery uses the
/// wall-clock ones and says so.
#[tokio::test]
async fn a_stage1_running_job_is_watched_by_its_wall_clock_deadlines() {
    let s = setup().await;
    let mut b = D::new(gated(&s));
    b.hooks.timeout_ms = Some(4000);
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(&s, &job.id).await;
    let wp = worker_pid(&s, &job.id);
    let p = ctl(&s, &job.id).join("state.json");
    let mut st: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    let o = st.as_object_mut().unwrap();
    for k in ["deadline_mono_ms", "max_deadline_mono_ms", "stage1_owned"] {
        o.remove(k);
    }
    o.insert("schema".into(), json!(1));
    o["worker"]
        .as_object_mut()
        .unwrap()
        .remove("spawned_mono_ms");
    assert!(!o["max_deadline_ms"].is_null(), "{st}");
    std::fs::write(&p, serde_json::to_vec(&st).unwrap()).unwrap();
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&job.id).await.unwrap();
    let j = wait_done(&d2, &job.id, 30).await;
    assert_eq!(j.end.as_deref(), Some("timed_out"), "{j:?}");
    assert!(wait_gone(wp, 2).await);
    assert!(
        j.warnings
            .iter()
            .any(|w| w.contains("no monotonic deadlines")),
        "{j:?}"
    );
}

/// S33: a stage-1 owner's release, which has no note, is the job's own for
/// a `stage1_owned` job: recovery records it and writes nothing.
#[tokio::test]
async fn a_stage1_owners_release_is_found_released() {
    let s = setup().await;
    let mut b = D::new(quick(&s));
    b.hooks.exit_after = Some("after_handoff_removed".into());
    let d = b.build(&s);
    let id = match d.dispatch("WEB-1", "pi-local", &s.repo).await {
        Ok(j) => j.id,
        Err(_) => only_job(&s),
    };
    wait_file(&ctl(&s, &id).join("hook-exited-after_handoff_removed"), 30).await;
    // Dispatch's own wait may have started a recovery; this test needs the
    // job as the dead supervisor left it.
    let p = ctl(&s, &id).join("state.json");
    let st: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    if st["phase"] != "finishing" {
        eprintln!(
            "skipped: dispatch's wait recovered the job first ({})",
            st["phase"]
        );
        return;
    }
    let mut st = st;
    let o = st.as_object_mut().unwrap();
    o.insert("schema".into(), json!(1));
    o.remove("stage1_owned");
    std::fs::write(&p, serde_json::to_vec(&st).unwrap()).unwrap();
    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    let _: Value = worker_tracker(&s)
        .call(
            "release_task",
            json!({
                "task": "WEB-1",
                "state": "review",
                "handoff": {
                    "body": "stage-1 release",
                    "agent": { "agent": "pi-local", "session_id": id },
                    "code": { "repo": s.remote.display().to_string(), "commit": head },
                },
            }),
        )
        .await
        .unwrap();
    let d2 = D::new(quick(&s)).build(&s);
    d2.job(&id).await.unwrap();
    let j = wait_done(&d2, &id, 60).await;
    assert_eq!(state(&s, &id)["released"], true);
    assert_eq!(
        j.code.as_ref().map(|c| c.commit.as_str()),
        Some(head.as_str())
    );
    assert!(!branch_on_remote(&s, "task/web-1"));
    assert!(!branch_on_remote(&s, &format!("task/web-1-{id}")));
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["latest_handoff"]["body"], "stage-1 release");
    let h = t["history"].as_array().unwrap();
    let i = h
        .iter()
        .rposition(|e| e["kind"] == "task_released")
        .unwrap();
    assert!(!h[i + 1..].iter().any(|e| e["kind"] == "handoff_written"));
}

/// S37: a stage-2 finder upgrades a schema-1 job before recovering it.
#[tokio::test]
async fn a_schema1_job_is_upgraded_before_recovery() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(&s, &job.id).await;
    let p = ctl(&s, &job.id).join("state.json");
    let mut st: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    let o = st.as_object_mut().unwrap();
    o.insert("schema".into(), json!(1));
    o.remove("stage1_owned");
    std::fs::write(&p, serde_json::to_vec(&st).unwrap()).unwrap();
    let pause = s.tmp.path().join("pause");
    let mut b = D::new(gated(&s));
    b.hooks.pause = Some(("before_watch".into(), pause.clone()));
    let d2 = b.build(&s);
    find_until_paused(&d2, &s, &job.id, 30).await;
    let st = state(&s, &job.id);
    assert_eq!(st["schema"], 2, "{st}");
    assert_eq!(st["stage1_owned"], true, "{st}");
    assert_eq!(st["phase"], "recovering", "{st}");
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    std::fs::write(&pause, "").unwrap();
    wait_done(&d2, &job.id, 60).await;
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
}

/// S40: no response at the side-branch handoff. The recovery exits at its
/// resume point; the next one writes the handoff once.
#[tokio::test]
async fn no_response_at_the_side_handoff_is_retried_by_the_next_recovery() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = finished_without_owner(&s, &d).await;
    sweep_leases(&s).await;
    edit_body(&s).await;
    let gone = s.tmp.path().join("unreachable");
    let pause = s.tmp.path().join("pause");
    let mut b = D::new(gated(&s));
    b.hooks.pause = Some(("before_side_handoff".into(), pause.clone()));
    b.hooks.retry_budget_ms = Some(3000);
    b.hooks.retry_first_delay_ms = Some(50);
    b.hooks.server_unreachable_while = Some(gone.clone());
    let d2 = b.build(&s);
    find_until_paused(&d2, &s, &job.id, 30).await;
    std::fs::write(&gone, "").unwrap();
    std::fs::write(&pause, "").unwrap();
    wait_lock_free(&s, &job.id, 10).await;
    let st = state(&s, &job.id);
    assert_eq!(st["phase"], "recovering", "{st}");
    assert_eq!(st["recovering_from"], "finishing", "{st}");
    assert_eq!(st["side_branch"]["pushed"], true, "{st}");
    let side = format!("task/web-1-{}", job.id);
    assert!(branch_on_remote(&s, &side));
    let after_edit = |t: &Value| -> Vec<Value> {
        let h = t["history"].as_array().unwrap();
        let i = h.iter().rposition(|e| e["kind"] == "task_updated").unwrap();
        h[i + 1..]
            .iter()
            .filter(|e| e["kind"] == "handoff_written")
            .cloned()
            .collect()
    };
    assert!(after_edit(&task(&s, "WEB-1").await).is_empty());
    std::fs::remove_file(&gone).unwrap();
    let d3 = D::new(gated(&s)).build(&s);
    d3.job(&job.id).await.unwrap();
    wait_done(&d3, &job.id, 60).await;
    let t = task(&s, "WEB-1").await;
    let hs = after_edit(&t);
    assert_eq!(hs.len(), 1, "{hs:?}");
    assert_eq!(hs[0]["data"]["agent"]["session_id"], job.id.as_str());
    assert!(
        t["latest_handoff"]["body"]
            .as_str()
            .unwrap()
            .contains(&side),
        "{}",
        t["latest_handoff"]
    );
}

/// S41: only the first watch adds an idle period. A second recovery keeps
/// the first one's idle deadline.
#[tokio::test]
async fn only_the_first_watch_adds_an_idle_period() {
    let s = setup().await;
    let build = |s: &Setup| {
        let mut b = D::new(gated(s));
        b.hooks.idle_timeout_ms = Some(10_000);
        b.build(s)
    };
    let d = build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(&s, &job.id).await;
    let wp = worker_pid(&s, &job.id);
    let d2 = build(&s);
    d2.job(&job.id).await.unwrap();
    let t0 = std::time::Instant::now();
    while state(&s, &job.id)["watch_started_mono_ms"].is_null() {
        assert!(t0.elapsed() < Duration::from_secs(30));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let t0 = std::time::Instant::now();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let rp = owner_pid(&s, &job.id);
    kill(rp, libc::SIGKILL);
    assert!(wait_gone(rp, 5).await);
    let d3 = build(&s);
    d3.job(&job.id).await.unwrap();
    let left = Duration::from_secs(13).saturating_sub(t0.elapsed());
    assert!(
        wait_gone(wp, left.as_secs().max(1)).await,
        "the worker is alive 13 s after the first watch began"
    );
    let j = wait_done(&d3, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("timed_out"), "{j:?}");
}

/// A copy of this test binary named `name`, so that it runs as a process of
/// that executable name (AB-80). Copied with `copy_exe`, since a job's shell
/// executes it (AB-1307).
fn named_helper(s: &Setup, name: &str) -> PathBuf {
    let dir = s.tmp.path().join("bin");
    std::fs::create_dir_all(&dir).unwrap();
    let to = dir.join(name);
    copy_exe(&std::env::current_exe().unwrap(), &to);
    to
}

/// Shell lines that start `helper` as a listening server in a session of its
/// own, orphaned, and wait for it to listen. Its pid is written to
/// `<name>.pid` in the job directory and its port to `<name>.port`.
fn start_server_sh(helper: &Path, name: &str, env: &str) -> String {
    format!(
        "( {env} AUTOBAHN_TEST_SETSID=1 AUTOBAHN_TEST_SLEEP=1 HYGIENE_SKIP=1 \
         AUTOBAHN_TEST_LISTEN=\"$AUTOBAHN_JOB_DIR/{name}.port\" '{helper}' \
         --exact sleeper --ignored --quiet > /dev/null 2>&1 & \
         echo $! > \"$AUTOBAHN_JOB_DIR/{name}.pid\" )\n\
         while [ ! -s \"$AUTOBAHN_JOB_DIR/{name}.port\" ]; do sleep 0.05; done\n",
        helper = helper.display(),
    )
}

/// Shell lines that wait until the process in `<name>.pid` is gone or a
/// zombie.
fn wait_gone_sh(name: &str) -> String {
    format!(
        "pid=$(cat \"$AUTOBAHN_JOB_DIR/{name}.pid\")\n\
         while st=$(ps -o stat= -p \"$pid\") && [ \"${{st#Z}}\" = \"$st\" ]; do sleep 0.2; done\n"
    )
}

fn warnings_of(j: &autobahn_client::dispatch::Job) -> String {
    j.warnings.join("\n")
}

/// AB-80: a process on the `[sweep]` keep list (here by default, `sccache`)
/// that the worker detached survives the job and is named as kept.
#[tokio::test]
async fn the_job_end_keeps_a_process_on_the_keep_list() {
    let s = setup().await;
    let helper = named_helper(&s, "sccache");
    let body = format!(
        "{}while [ ! -f \"$AUTOBAHN_JOB_DIR/go\" ]; do sleep 0.1; done\n\
         printf '## Goal\\nx\\n## Done\\ndaemon\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n",
        start_server_sh(&helper, "daemon", "")
    );
    let mut d = D::new(worker(&script(&s, "daemon.sh", &body)));
    d.hooks.sweep_scope = Some(s.tmp.path().to_path_buf());
    let d = d.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let dir = job_dir(&s, &job.id);
    // The job's end removes these files.
    wait_file(&dir.join("daemon.port"), 30).await;
    let pid = read_pid(&dir.join("daemon.pid"));
    std::fs::write(dir.join("go"), "").unwrap();
    let j = wait_done(&d, &job.id, 60).await;
    let survived = alive(pid);
    kill(pid, libc::SIGKILL);
    let warnings = warnings_of(&j);
    assert!(survived, "the kept daemon was killed: {warnings}");
    let kept = warnings
        .lines()
        .find(|w| w.contains("[sweep] keep list; kept running:"))
        .unwrap_or_else(|| panic!("no kept warning: {warnings}"));
    assert!(kept.contains(&format!("pid {pid} ")), "{kept}");
    assert!(kept.contains("sccache"), "{kept}");
    assert!(!warnings.contains("killed:"), "{warnings}");
}

/// AB-80: a `llama-server` the worker started is stopped by the 30 s check
/// while the job runs, and named with its port in the job's warnings and
/// supervisor.log. This runs at the real interval.
#[tokio::test]
async fn an_engine_is_stopped_while_the_job_runs() {
    let s = setup().await;
    let helper = named_helper(&s, "llama-server");
    let body = format!(
        "{}{}touch \"$AUTOBAHN_JOB_DIR/gone\"\n\
         while [ ! -f \"$AUTOBAHN_JOB_DIR/go\" ]; do sleep 0.1; done\n\
         printf '## Goal\\nx\\n## Done\\nengine\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n",
        start_server_sh(&helper, "engine", ""),
        wait_gone_sh("engine"),
    );
    let mut d = D::new(worker(&script(&s, "engine.sh", &body)));
    d.hooks.sweep_scope = Some(s.tmp.path().to_path_buf());
    let d = d.build(&s);
    let started = std::time::Instant::now();
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let dir = job_dir(&s, &job.id);
    wait_file(&dir.join("engine.port"), 30).await;
    let pid = read_pid(&dir.join("engine.pid"));
    let port = read_pid(&dir.join("engine.port"));
    let t = std::time::Instant::now();
    while !dir.join("gone").exists() && t.elapsed() < Duration::from_secs(60) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let stopped = dir.join("gone").exists();
    let after = started.elapsed();
    let phase = state(&s, &job.id)["phase"].clone();
    let log = std::fs::read_to_string(ctl(&s, &job.id).join("supervisor.log")).unwrap();
    std::fs::write(dir.join("go"), "").unwrap();
    if !stopped {
        kill(pid, libc::SIGKILL);
    }
    let j = wait_done(&d, &job.id, 60).await;
    assert!(stopped, "the engine was still running after {after:?}");
    assert_eq!(phase, "running");
    let warnings = warnings_of(&j);
    let note = warnings
        .lines()
        .find(|w| w.contains("inference engine while it ran"))
        .unwrap_or_else(|| panic!("no engine warning: {warnings}"));
    for want in [
        format!("pid {pid} "),
        "llama-server".to_string(),
        format!("listening on port {port}"),
    ] {
        assert!(note.contains(&want), "{want:?} not in {note}");
    }
    let logged = log
        .lines()
        .find(|l| l.contains("inference engine while it ran"))
        .unwrap_or_else(|| panic!("not logged: {log}"));
    assert!(
        logged.contains(&format!("listening on port {port}")),
        "{logged}"
    );
}

/// AB-80: during the job only known engines are stopped. A test server and
/// an engine name on the keep list keep running; an engine named in
/// `[sweep] engines` that ignores SIGTERM gets SIGKILL. The check runs
/// every 200 ms here.
#[tokio::test]
async fn only_known_engines_are_stopped_while_the_job_runs() {
    let s = setup().await;
    let server = named_helper(&s, "test-server");
    let kept = named_helper(&s, "ollama");
    let engine = named_helper(&s, "my-engine");
    let body = format!(
        "{}{}{}{}sleep 1\ntouch \"$AUTOBAHN_JOB_DIR/gone\"\n\
         while [ ! -f \"$AUTOBAHN_JOB_DIR/go\" ]; do sleep 0.1; done\n\
         printf '## Goal\\nx\\n## Done\\nservers\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n",
        start_server_sh(&server, "server", ""),
        start_server_sh(&kept, "kept", ""),
        start_server_sh(&engine, "engine", "AUTOBAHN_TEST_IGNORE_TERM=1"),
        wait_gone_sh("engine"),
    );
    let mut d = D::new(worker(&script(&s, "servers.sh", &body)));
    d.hooks.sweep_scope = Some(s.tmp.path().to_path_buf());
    d.hooks.engine_every_ms = Some(200);
    d.sweep = SweepConfig {
        keep: vec!["ollama".into()],
        engines: vec!["my-engine".into()],
    };
    let d = d.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let dir = job_dir(&s, &job.id);
    wait_file(&dir.join("engine.port"), 30).await;
    let pids = ["server", "kept", "engine"].map(|n| read_pid(&dir.join(format!("{n}.pid"))));
    let t = std::time::Instant::now();
    while !dir.join("gone").exists() && t.elapsed() < Duration::from_secs(30) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let stopped = dir.join("gone").exists();
    let running = pids.map(alive);
    std::fs::write(dir.join("go"), "").unwrap();
    // Before `wait_done`, which panics on a job that does not end.
    for p in pids {
        kill(p, libc::SIGKILL);
    }
    let j = wait_done(&d, &job.id, 60).await;
    let warnings = warnings_of(&j);
    assert!(stopped, "the engine was not stopped: {warnings}");
    assert_eq!(running, [true, true, false], "{warnings}");
    let note = warnings
        .lines()
        .find(|w| w.contains("inference engine while it ran"))
        .unwrap_or_else(|| panic!("no engine warning: {warnings}"));
    assert!(note.contains(&format!("pid {} ", pids[2])), "{note}");
    for p in [pids[0], pids[1]] {
        assert!(!note.contains(&format!("pid {p} ")), "{note}");
    }
}

// ---------------------------------------------------------------------------
// Stage 2, implementation review round 1 (rows S42 to S45).

/// S42: the server gives no response to recovery's whoami for a job whose
/// supervisor died while its worker ran. Recovery keeps the tracker,
/// records the worker's result, and exits at `recovering_from = finishing`;
/// a later recovery pushes and releases once the server is back.
#[tokio::test]
async fn no_response_to_whoami_leaves_a_finished_job_for_the_next_recovery() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = finished_without_owner(&s, &d).await;
    let gone = s.tmp.path().join("unreachable");
    std::fs::write(&gone, "").unwrap();
    let mut b = D::new(gated(&s));
    b.hooks.retry_budget_ms = Some(2000);
    b.hooks.retry_first_delay_ms = Some(50);
    b.hooks.server_unreachable_while = Some(gone.clone());
    let d2 = b.build(&s);
    d2.job(&job.id).await.unwrap();
    wait_lock_free(&s, &job.id, 30).await;
    let st = state(&s, &job.id);
    assert_ne!(st["phase"], "done", "{st}");
    assert_eq!(st["recovering_from"], "finishing", "{st}");
    assert!(st["lease_lost"].is_null(), "{st}");
    assert!(!branch_on_remote(&s, "task/web-1"));
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "in_progress");
    std::fs::remove_file(&gone).unwrap();
    let d3 = D::new(gated(&s)).build(&s);
    d3.job(&job.id).await.unwrap();
    let j = wait_done(&d3, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("supervisor_lost"), "{j:?}");
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
    let tip = remote_tip(&s, "task/web-1");
    assert_eq!(
        git(&s.remote, &["show", &format!("{tip}:work.txt")]),
        "work"
    );
}

/// S43: recovery cannot open an exit watch on a live worker (EMFILE, or
/// pidfd_open refused by seccomp). It polls the worker's start time and
/// does not kill it; the worker finishes and the task goes to review.
#[tokio::test]
async fn a_failed_exit_watch_polls_the_worker_instead_of_killing_it() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor(&s, &job.id).await;
    let wp = worker_pid(&s, &job.id);
    let mut b = D::new(gated(&s));
    b.hooks.watch_open_fails = true;
    let d2 = b.build(&s);
    d2.job(&job.id).await.unwrap();
    let t0 = std::time::Instant::now();
    while state(&s, &job.id)["watch_started_mono_ms"].is_null() {
        assert!(t0.elapsed() < Duration::from_secs(30));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(alive(wp), "recovery killed a worker it could not watch");
    let st = state(&s, &job.id);
    assert!(st["kill_reason"].is_null(), "{st}");
    std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
    let j = wait_done(&d2, &job.id, 60).await;
    assert!(
        j.warnings
            .iter()
            .any(|w| w.contains("could not open an exit watch")),
        "{:?}",
        j.warnings
    );
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
    let tip = remote_tip(&s, "task/web-1");
    assert_eq!(
        git(&s.remote, &["show", &format!("{tip}:work.txt")]),
        "work"
    );
}

/// S44: the server gives no response while recovery finishes a stop the dead
/// supervisor began. Recovery pushes the side branch and exits at
/// `stopping`; the next recovery releases the task once, with the handoff
/// naming the side branch, and uploads one attempt.
#[tokio::test]
async fn no_response_during_recovery_from_stopping_is_retried() {
    let s = setup().await;
    let mut b = D::new(gated(&s));
    b.hooks.exit_after = Some("after_stopping".into());
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    kill(owner_pid(&s, &job.id), libc::SIGTERM);
    wait_file(&ctl(&s, &job.id).join("hook-exited-after_stopping"), 30).await;
    wait_lock_free(&s, &job.id, 10).await;
    // The server goes away after recovery's whoami, before the release.
    let gone = s.tmp.path().join("unreachable");
    let pause = s.tmp.path().join("pause");
    let mut b = D::new(gated(&s));
    b.hooks.pause = Some(("recovery_before_stop_release".into(), pause.clone()));
    b.hooks.retry_budget_ms = Some(2000);
    b.hooks.retry_first_delay_ms = Some(50);
    b.hooks.server_unreachable_while = Some(gone.clone());
    let d2 = b.build(&s);
    find_until_paused(&d2, &s, &job.id, 30).await;
    std::fs::write(&gone, "").unwrap();
    std::fs::write(&pause, "").unwrap();
    wait_lock_free(&s, &job.id, 30).await;
    let st = state(&s, &job.id);
    assert_ne!(st["phase"], "done", "{st}");
    assert_eq!(st["recovering_from"], "stopping", "{st}");
    assert!(st["lease_lost"].is_null(), "{st}");
    let side = format!("task/web-1-{}", job.id);
    assert!(branch_on_remote(&s, &side));
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "in_progress");
    std::fs::remove_file(&gone).unwrap();
    let d3 = D::new(gated(&s)).build(&s);
    d3.job(&job.id).await.unwrap();
    let j = wait_done(&d3, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("supervisor_lost"), "{j:?}");
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "ready", "{t}");
    let after = after_claim(&t, &job.id);
    let released = after
        .iter()
        .filter(|e| e["kind"] == "task_released")
        .count();
    assert_eq!(released, 1, "{after:?}");
    assert!(
        t["latest_handoff"]["body"]
            .as_str()
            .unwrap()
            .contains(&side),
        "{t}"
    );
    assert_eq!(attempts(&s, "WEB-1").await.len(), 1);
}

/// S45: the server gives no response to a live supervisor's stop path. It
/// pushes the side branch and exits at `stopping` without writing `done`;
/// a recovery releases the task once the server is back.
#[tokio::test]
async fn no_response_on_the_stop_path_leaves_the_job_in_stopping() {
    let s = setup().await;
    let gone = s.tmp.path().join("unreachable");
    let mut b = D::new(gated(&s));
    b.hooks.retry_budget_ms = Some(2000);
    b.hooks.retry_first_delay_ms = Some(50);
    b.hooks.server_unreachable_while = Some(gone.clone());
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    std::fs::write(&gone, "").unwrap();
    kill(owner_pid(&s, &job.id), libc::SIGTERM);
    wait_lock_free(&s, &job.id, 30).await;
    let st = state(&s, &job.id);
    assert_eq!(st["phase"], "stopping", "{st}");
    assert!(st["lease_lost"].is_null(), "{st}");
    let side = format!("task/web-1-{}", job.id);
    assert!(branch_on_remote(&s, &side));
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "in_progress");
    std::fs::remove_file(&gone).unwrap();
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&job.id).await.unwrap();
    wait_done(&d2, &job.id, 60).await;
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "ready", "{t}");
    let after = after_claim(&t, &job.id);
    let released = after
        .iter()
        .filter(|e| e["kind"] == "task_released")
        .count();
    assert_eq!(released, 1, "{after:?}");
    assert!(
        t["latest_handoff"]["body"]
            .as_str()
            .unwrap()
            .contains(&side),
        "{t}"
    );
}

// ---------------------------------------------------------------------------
// Stage 2, implementation review round 2 (rows S46 to S48).

/// S46: a recovery got a signal while it watched, wrote `kill_reason =
/// terminated` and killed the worker, then died before the stop path wrote
/// `stopping`. The next recovery resumes from `running` with the worker
/// gone and its handoff file present. It finishes the stop: the work goes
/// to the side branch, the task to `ready` with a handoff naming it, and
/// the job does not end `succeeded` or send the task to `review`.
#[tokio::test]
async fn a_recovery_dead_after_a_terminated_kill_finishes_the_stop() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = finished_without_owner(&s, &d).await;
    edit_state(&s, &job.id, |v| v["kill_reason"] = json!("terminated"));
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&job.id).await.unwrap();
    let j = wait_done(&d2, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("terminated"), "{j:?}");
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "ready", "{t}");
    let side = format!("task/web-1-{}", job.id);
    assert!(
        t["latest_handoff"]["body"]
            .as_str()
            .unwrap()
            .contains(&side),
        "{}",
        t["latest_handoff"]
    );
    let tip = remote_tip(&s, &side);
    assert_eq!(
        git(&s.remote, &["show", &format!("{tip}:work.txt")]),
        "work"
    );
    assert!(!branch_on_remote(&s, "task/web-1"));
    assert_eq!(attempts(&s, "WEB-1").await.len(), 1);
}

/// S47: the server gives no response to recovery's release after the dead
/// supervisor's `finish` failed (`finish_returned` true, `released`
/// false). Recovery exits at `finishing` without writing `done`; the next
/// recovery releases the task once the server is back.
#[tokio::test]
async fn no_response_to_the_release_after_a_finish_error_is_retried() {
    let s = setup().await;
    put_task_in(&s, TaskState::Review).await;
    let w = worker(&script(&s, "bad.sh", "echo boom\nexit 3"));
    let mut b = D::new(w.clone());
    b.hooks.push_error_after_push = true;
    b.hooks.exit_after = Some("after_finish_error".into());
    let d = b.build(&s);
    let id = match d.dispatch("WEB-1", "pi-local", &s.repo).await {
        Ok(j) => j.id,
        Err(_) => only_job(&s),
    };
    wait_file(&ctl(&s, &id).join("hook-exited-after_finish_error"), 60).await;
    wait_lock_free(&s, &id, 10).await;
    // The server goes away after recovery's whoami, before the release.
    let gone = s.tmp.path().join("unreachable");
    let pause = s.tmp.path().join("pause");
    let mut b = D::new(w.clone());
    b.hooks.pause = Some(("recovery_before_finish_release".into(), pause.clone()));
    b.hooks.retry_budget_ms = Some(2000);
    b.hooks.retry_first_delay_ms = Some(50);
    b.hooks.server_unreachable_while = Some(gone.clone());
    let d2 = b.build(&s);
    find_until_paused(&d2, &s, &id, 30).await;
    std::fs::write(&gone, "").unwrap();
    std::fs::write(&pause, "").unwrap();
    wait_lock_free(&s, &id, 30).await;
    let st = state(&s, &id);
    assert_ne!(st["phase"], "done", "{st}");
    assert_eq!(st["finish_returned"], true, "{st}");
    assert_eq!(st["released"], false, "{st}");
    assert!(st["lease_lost"].is_null(), "{st}");
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "in_progress");
    std::fs::remove_file(&gone).unwrap();
    let d3 = D::new(w).build(&s);
    d3.job(&id).await.unwrap();
    let j = wait_done(&d3, &id, 60).await;
    assert_eq!(j.end.as_deref(), Some("failed"), "{j:?}");
    assert!(
        j.warnings
            .iter()
            .any(|w| w.contains("recovery released the task into review")),
        "{:?}",
        j.warnings
    );
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
}

/// S48: recovery's watch stops an inference engine the recovered worker
/// starts (AB-80), as the supervisor's loop does.
#[tokio::test]
async fn recovery_stops_an_engine_the_watched_worker_starts() {
    let s = setup().await;
    let helper = named_helper(&s, "llama-server");
    let body = format!(
        "touch \"$AUTOBAHN_JOB_DIR/started\"\n\
         while [ ! -f \"$AUTOBAHN_JOB_DIR/start\" ]; do sleep 0.1; done\n\
         {}{}touch \"$AUTOBAHN_JOB_DIR/gone\"\n\
         while [ ! -f \"$AUTOBAHN_JOB_DIR/go\" ]; do sleep 0.1; done\n\
         printf '## Goal\\nx\\n## Done\\nengine\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n",
        start_server_sh(&helper, "engine", ""),
        wait_gone_sh("engine"),
    );
    let w = worker(&script(&s, "engine.sh", &body));
    let mut b = D::new(w.clone());
    b.hooks.sweep_scope = Some(s.tmp.path().to_path_buf());
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let dir = job_dir(&s, &job.id);
    kill_supervisor(&s, &job.id).await;
    let mut b = D::new(w);
    b.hooks.sweep_scope = Some(s.tmp.path().to_path_buf());
    b.hooks.engine_every_ms = Some(200);
    let d2 = b.build(&s);
    d2.job(&job.id).await.unwrap();
    let t0 = std::time::Instant::now();
    while state(&s, &job.id)["watch_started_mono_ms"].is_null() {
        assert!(t0.elapsed() < Duration::from_secs(30));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    std::fs::write(dir.join("start"), "").unwrap();
    wait_file(&dir.join("engine.port"), 30).await;
    let pid = read_pid(&dir.join("engine.pid"));
    let t = std::time::Instant::now();
    while !dir.join("gone").exists() && t.elapsed() < Duration::from_secs(20) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let stopped = dir.join("gone").exists();
    std::fs::write(dir.join("go"), "").unwrap();
    if !stopped {
        kill(pid, libc::SIGKILL);
    }
    let j = wait_done(&d2, &job.id, 60).await;
    let warnings = warnings_of(&j);
    assert!(stopped, "recovery did not stop the engine: {warnings}");
    let note = warnings
        .lines()
        .find(|w| w.contains("inference engine while it ran"))
        .unwrap_or_else(|| panic!("no engine warning: {warnings}"));
    assert!(note.contains(&format!("pid {pid} ")), "{note}");
}

/// S50: the server gives no response to recovery's release of a job whose
/// dispatch died after its claim (`dispatching`). Recovery exits without
/// writing `done`; the next recovery releases the task once the server is
/// back.
#[tokio::test]
async fn no_response_to_the_release_from_dispatching_is_retried() {
    let s = setup().await;
    let mut first = D::new(gated(&s));
    first.dhooks.stop_after_claim = true;
    let d = first.build(&s);
    d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let id = only_job(&s);
    assert_eq!(state(&s, &id)["phase"], "dispatching");
    let gone = s.tmp.path().join("unreachable");
    let pause = s.tmp.path().join("pause");
    let mut b = D::new(gated(&s));
    b.hooks.pause = Some(("recovery_before_dispatching_release".into(), pause.clone()));
    b.hooks.retry_budget_ms = Some(2000);
    b.hooks.retry_first_delay_ms = Some(50);
    b.hooks.server_unreachable_while = Some(gone.clone());
    let d2 = b.build(&s);
    find_until_paused(&d2, &s, &id, 30).await;
    std::fs::write(&gone, "").unwrap();
    std::fs::write(&pause, "").unwrap();
    wait_lock_free(&s, &id, 30).await;
    let st = state(&s, &id);
    assert_ne!(st["phase"], "done", "{st}");
    assert!(st["lease_lost"].is_null(), "{st}");
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "in_progress");
    std::fs::remove_file(&gone).unwrap();
    let d3 = D::new(gated(&s)).build(&s);
    d3.job(&id).await.unwrap();
    wait_done(&d3, &id, 60).await;
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "ready");
}

// ---------------------------------------------------------------------------
// The client service (docs/design.md, "The client service", AB-51).

/// An `autobahn-client service` process on the test's state directory,
/// passing every 200 ms. Its stderr goes to `<tmp>/service-<n>.log`.
struct ServiceProc {
    child: tokio::process::Child,
    log: PathBuf,
}

impl ServiceProc {
    fn start(s: &Setup, config: &Path, n: u32) -> Self {
        Self::start_with(
            s,
            config,
            n,
            env!("CARGO_BIN_EXE_autobahn-client").as_ref(),
            &[],
        )
    }

    fn start_with(s: &Setup, config: &Path, n: u32, exe: &Path, vars: &[(&str, &str)]) -> Self {
        let mut cmd = tokio::process::Command::new(exe);
        cmd.arg("service")
            .args(["--token", &s.token])
            .env("WORKER_TOKEN", &s.token);
        Self::spawn(s, config, n, cmd, vars)
    }

    /// The service as `service install` runs it: the tokens only in an env
    /// file.
    fn start_env_file(s: &Setup, config: &Path, n: u32) -> Self {
        let text = format!(
            "# the profile's token\nAUTOBAHN_TOKEN={}\nWORKER_TOKEN={}\n",
            s.token, s.token
        );
        Self::start_env_text(s, config, n, &text)
    }

    /// The service with an env file holding `text`, at
    /// `<tmp>/service-<n>.env`.
    fn start_env_text(s: &Setup, config: &Path, n: u32, text: &str) -> Self {
        let file = s.tmp.path().join(format!("service-{n}.env"));
        std::fs::write(&file, text).unwrap();
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_autobahn-client"));
        cmd.arg("service")
            .arg("--env-file")
            .arg(&file)
            .env_remove("AUTOBAHN_TOKEN")
            .env_remove("WORKER_TOKEN");
        Self::spawn(s, config, n, cmd, &[])
    }

    fn spawn(
        s: &Setup,
        config: &Path,
        n: u32,
        mut cmd: tokio::process::Command,
        vars: &[(&str, &str)],
    ) -> Self {
        let log = s.tmp.path().join(format!("service-{n}.log"));
        cmd.args(["--server", &s.base])
            .arg("--config")
            .arg(config)
            .arg("--state-dir")
            .arg(s.tmp.path().join("state"))
            .env_remove("AUTOBAHN_WORKER")
            .env("AUTOBAHN_TEST_SERVICE_EVERY_MS", "200")
            .env("AUTOBAHN_TEST_RESUME_EVERY_MS", "200")
            .envs(vars.iter().copied())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .kill_on_drop(true)
            .process_group(0);
        Self {
            child: cmd.spawn().unwrap(),
            log,
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// The exit status, waiting up to `secs`.
    async fn exit_within(&mut self, secs: u64) -> Option<i32> {
        tokio::time::timeout(Duration::from_secs(secs), self.child.wait())
            .await
            .ok()
            .map(|r| r.unwrap().code().unwrap_or(-1))
    }

    async fn stop(mut self) {
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
    }
}

/// Wait until job `id` is done and task `t` has one attempt.
async fn wait_recovered(s: &Setup, t: &str, id: &str, svc: &ServiceProc, secs: u64) {
    let t0 = std::time::Instant::now();
    while state(s, id)["phase"] != "done" || attempts(s, t).await.is_empty() {
        assert!(
            t0.elapsed() < Duration::from_secs(secs),
            "job {id} was not recovered{}\nservice log:\n{}",
            job_report(&s.tmp.path().join("state"), id),
            svc.log()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// AB-51: a job whose supervisor was SIGKILLed, with no MCP client
/// running, is left alone until the service starts; the service recovers
/// it, pushes the work, releases the task to review and uploads its
/// attempt.
#[tokio::test]
async fn the_service_recovers_a_dead_supervisors_job_with_no_mcp_client() {
    let s = setup().await;
    let cfg = client_toml(&s);
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor_and_finish(&s, &job.id).await;
    drop(d);
    // Nothing else looks at the state directory: the job stays unfinished.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_ne!(state(&s, &job.id)["phase"], "done");
    assert!(attempts(&s, "WEB-1").await.is_empty());

    // Started as `service install` starts it: its tokens in an env file.
    let svc = ServiceProc::start_env_file(&s, &cfg, 1);
    wait_recovered(&s, "WEB-1", &job.id, &svc, 60).await;
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review", "{}", svc.log());
    let body = t["latest_handoff"]["body"].as_str().unwrap();
    assert!(
        body.starts_with(&format!("The supervisor of job {} died", job.id)),
        "{body}"
    );
    assert!(body.contains("UNPRINTED-LINE"), "{body}");
    let tip = remote_tip(&s, "task/web-1");
    assert_eq!(
        git(&s.remote, &["show", &format!("{tip}:work.txt")]),
        "work"
    );
    assert_eq!(attempts(&s, "WEB-1").await.len(), 1);
    svc.stop().await;
}

/// AB-51: with no MCP client, the service dispatches a parked experiment
/// task in `[resume.projects]` again once its experiment finishes, and the
/// job runs to review.
#[tokio::test]
async fn the_service_resumes_a_parked_experiment_task_with_no_mcp_client() {
    let s = setup().await;
    let id = "01a251f1-1111-7222-8333-444455556666";
    let parked = parked_experiment_task(&s, "Finished", id).await;
    let lab = s.tmp.path().join("lab");
    std::fs::create_dir_all(&lab).unwrap();
    std::fs::write(lab.join(id), "running").unwrap();
    let cfg = resume_config(&s, &lab);
    let svc = ServiceProc::start(&s, &cfg, 1);
    // Still running: several passes leave it blocked.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let t = task(&s, &parked).await;
    assert_eq!(t["task"]["state"], "blocked", "{t}");
    assert!(attempts(&s, &parked).await.is_empty());
    std::fs::write(lab.join(id), "success").unwrap();
    let t0 = std::time::Instant::now();
    while task(&s, &parked).await["task"]["state"] != "review"
        || attempts(&s, &parked).await.is_empty()
    {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the service did not resume {parked}: {}\nservice log:\n{}",
            task(&s, &parked).await["task"],
            svc.log()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let a = attempts(&s, &parked).await;
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].worker.as_deref(), Some("writeup"));
    svc.stop().await;
}

/// AB-51: the service and an MCP client started together on one state
/// directory with a dead supervisor's job recover it once: one release
/// after the job's claim, and one attempt.
#[tokio::test]
async fn the_service_and_an_mcp_client_recover_a_job_once() {
    let s = setup().await;
    let cfg = client_toml(&s);
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    kill_supervisor_and_finish(&s, &job.id).await;
    drop(d);
    let svc = ServiceProc::start(&s, &cfg, 1);
    let mut client = McpProc::start(&s, &cfg).await;
    // Both keep looking while the recovery runs: the client on every
    // `job_status`, the service on every pass.
    let t0 = std::time::Instant::now();
    while state(&s, &job.id)["phase"] != "done" || attempts(&s, "WEB-1").await.is_empty() {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "job {} was not recovered{}\nservice log:\n{}",
            job.id,
            job_report(&s.tmp.path().join("state"), &job.id),
            svc.log()
        );
        client.call("job_status", json!({ "job": job.id })).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // More passes and calls after the end change nothing.
    for _ in 0..5 {
        client.call("job_status", json!({ "job": job.id })).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let t = task(&s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    let releases = after_claim(&t, &job.id)
        .into_iter()
        .filter(|e| e["kind"] == "task_released")
        .count();
    assert_eq!(releases, 1, "{}", t["history"]);
    assert_eq!(attempts(&s, "WEB-1").await.len(), 1);
    client.stdin = None;
    let _ = client.child.wait().await;
    svc.stop().await;
}

/// AB-51: a second service on one state directory waits for the first's
/// lock and takes over when the first stops (an exit 0 would leave it down:
/// neither launchd nor systemd restarts a successful exit), and a service
/// in a dispatched worker's environment exits 2.
#[tokio::test]
async fn a_second_service_waits_and_a_workers_service_exits() {
    let s = setup().await;
    let cfg = client_toml(&s);
    let exe: &Path = env!("CARGO_BIN_EXE_autobahn-client").as_ref();
    let first = ServiceProc::start(&s, &cfg, 1);
    let lock = s.tmp.path().join("state/service.lock");
    let t0 = std::time::Instant::now();
    while !first.log().contains("a pass every") {
        assert!(t0.elapsed() < Duration::from_secs(30), "{}", first.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(lock.exists());
    // The second has no token: it waits on the lock, not on the token, and
    // once it holds the lock it waits for a token.
    let mut c = tokio::process::Command::new(exe);
    c.arg("service").env_remove("AUTOBAHN_TOKEN");
    let mut second = ServiceProc::spawn(&s, &cfg, 2, c, &[]);
    let t0 = std::time::Instant::now();
    while !second.log().contains("another service holds") {
        assert!(t0.elapsed() < Duration::from_secs(30), "{}", second.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(second.exit_within(1).await, None, "{}", second.log());
    assert!(!second.log().contains("a pass every"), "{}", second.log());
    assert_eq!(
        second.log().matches("another service holds").count(),
        1,
        "{}",
        second.log()
    );
    first.stop().await;
    let t0 = std::time::Instant::now();
    while !second.log().contains("no token") {
        assert!(t0.elapsed() < Duration::from_secs(30), "{}", second.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // `--once` while a service holds the lock exits 0.
    let mut c = tokio::process::Command::new(exe);
    c.arg("service").arg("--once").args(["--token", &s.token]);
    let mut once = ServiceProc::spawn(&s, &cfg, 5, c, &[]);
    assert_eq!(once.exit_within(30).await, Some(0), "{}", once.log());
    assert!(
        once.log().contains("another service holds"),
        "{}",
        once.log()
    );
    second.stop().await;
    let mut worker = ServiceProc::start_with(&s, &cfg, 3, exe, &[("AUTOBAHN_WORKER", "job")]);
    assert_eq!(worker.exit_within(30).await, Some(2), "{}", worker.log());
    // `--once` with what it cannot use exits 1 rather than waiting, so a
    // timer's next run can start; `--help` and a flag where the env file's
    // path belongs are answered by clap, before any env file is read.
    let run = |args: &[&str], vars: &[(&str, &str)]| {
        let mut c = std::process::Command::new(exe);
        c.arg("service")
            .args(args)
            .env_remove("AUTOBAHN_WORKER")
            .env_remove("AUTOBAHN_TOKEN")
            .envs(vars.iter().copied())
            .arg("--state-dir")
            .arg(s.tmp.path().join("state-once"))
            .arg("--config")
            .arg(&cfg);
        c.output().unwrap()
    };
    let o = run(&["--once"], &[]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("no token"),
        "{o:?}"
    );
    let missing = s.tmp.path().join("missing.env");
    let o = run(&["--once", "--env-file", missing.to_str().unwrap()], &[]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    let o = run(&["--env-file", missing.to_str().unwrap(), "--help"], &[]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let o = run(&["--env-file", "--once"], &[]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
}

/// Copies the executable `src` to `dst` with a `cp` child process, for a test
/// that then executes the copy (AB-1281). `std::fs::copy` would hold the
/// copy's write descriptor in this process, and a child another test thread
/// forks in that window inherits it (`O_CLOEXEC` closes it only at that
/// child's exec). Until that child execs, exec of the copy fails with
/// ETXTBSY. `cp` opens the descriptor in a single-threaded process that
/// forks nothing, so no other process holds it once `cp` has exited.
fn copy_exe(src: &Path, dst: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let st = Command::new("cp").arg(src).arg(dst).status().unwrap();
    assert!(st.success(), "cp: {st}");
    std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// AB-51: the service exits 75 when its binary changes on disk.
#[tokio::test]
async fn the_service_exits_75_when_its_binary_changes() {
    let s = setup().await;
    let cfg = client_toml(&s);
    let exe = s.tmp.path().join("bin/autobahn-client");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    copy_exe(Path::new(env!("CARGO_BIN_EXE_autobahn-client")), &exe);
    let mut svc = ServiceProc::start_with(&s, &cfg, 1, &exe, &[]);
    let t0 = std::time::Instant::now();
    while !svc.log().contains("a pass every") {
        assert!(t0.elapsed() < Duration::from_secs(30), "{}", svc.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Several passes with the binary unchanged: still running.
    assert_eq!(svc.exit_within(1).await, None, "{}", svc.log());
    // Replaced as `cargo install` replaces it: a new file renamed over it.
    let new = s.tmp.path().join("bin/autobahn-client.new");
    std::fs::copy(&exe, &new).unwrap();
    std::fs::rename(&new, &exe).unwrap();
    assert_eq!(svc.exit_within(30).await, Some(75), "{}", svc.log());
}

/// AB-51: a service started through a symlink watches the binary through
/// it, so pointing the symlink at a new version makes it exit 75 (on Linux
/// `current_exe` names the symlink's target, which does not change).
#[tokio::test]
async fn the_service_exits_75_when_its_symlink_is_repointed() {
    let s = setup().await;
    let cfg = client_toml(&s);
    let bin = s.tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for v in ["v1", "v2"] {
        copy_exe(
            Path::new(env!("CARGO_BIN_EXE_autobahn-client")),
            &bin.join(v),
        );
    }
    let link = bin.join("autobahn-client");
    std::os::unix::fs::symlink(bin.join("v1"), &link).unwrap();
    let mut svc = ServiceProc::start_with(&s, &cfg, 1, &link, &[]);
    let t0 = std::time::Instant::now();
    while !svc.log().contains("a pass every") {
        assert!(t0.elapsed() < Duration::from_secs(30), "{}", svc.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(svc.exit_within(1).await, None, "{}", svc.log());
    let tmp_link = bin.join("autobahn-client.new");
    std::os::unix::fs::symlink(bin.join("v2"), &tmp_link).unwrap();
    std::fs::rename(&tmp_link, &link).unwrap();
    assert_eq!(svc.exit_within(30).await, Some(75), "{}", svc.log());
}

/// AB-51: `service --once` honours `[resume] interval_minutes = 0`: a
/// parked task whose experiment finished stays blocked. Without the line,
/// the same run dispatches it.
#[tokio::test]
async fn service_once_leaves_resume_off_when_its_interval_is_0() {
    let s = setup().await;
    let id = "01a251f1-1111-7222-8333-444455556666";
    let parked = parked_experiment_task(&s, "Finished", id).await;
    let lab = s.tmp.path().join("lab");
    std::fs::create_dir_all(&lab).unwrap();
    std::fs::write(lab.join(id), "success").unwrap();
    let cfg = resume_config(&s, &lab);
    let on = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(&cfg, format!("{on}\n[resume]\ninterval_minutes = 0\n")).unwrap();
    let once = |n: u32| {
        let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_autobahn-client"));
        c.arg("service")
            .arg("--once")
            .args(["--token", &s.token])
            .env("WORKER_TOKEN", &s.token);
        ServiceProc::spawn(&s, &cfg, n, c, &[])
    };
    let mut off = once(1);
    assert_eq!(off.exit_within(60).await, Some(0), "{}", off.log());
    // A dispatch would leave a job directory before the supervisor claims
    // the task, so the jobs directory is the check, then the task.
    let jobs = |s: &Setup| {
        std::fs::read_dir(s.tmp.path().join("state/jobs"))
            .map(|d| d.count())
            .unwrap_or(0)
    };
    assert_eq!(jobs(&s), 0, "{}", off.log());
    assert!(!off.log().contains("resume WEB"), "{}", off.log());
    tokio::time::sleep(Duration::from_secs(1)).await;
    let t = task(&s, &parked).await;
    assert_eq!(t["task"]["state"], "blocked", "{t}\n{}", off.log());
    assert!(attempts(&s, &parked).await.is_empty());
    // The control: resume on, the same run dispatches the task.
    std::fs::write(&cfg, on).unwrap();
    let mut run = once(2);
    assert_eq!(run.exit_within(60).await, Some(0), "{}", run.log());
    let t0 = std::time::Instant::now();
    while task(&s, &parked).await["task"]["state"] != "review"
        || attempts(&s, &parked).await.is_empty()
    {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "{}\n{}",
            task(&s, &parked).await["task"],
            run.log()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// AB-51: a service whose env file lacks a job's worker token does not
/// recover the job (a recovery without the token would give up on pushing
/// and uploading for good); an MCP client that has the token then recovers
/// it in full.
#[tokio::test]
async fn the_service_leaves_a_job_whose_worker_token_it_lacks() {
    let s = setup().await;
    let cfg = client_toml(&s);
    let d = D::new(gated(&s)).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    // A second job whose supervisor is alive: the service neither recovers
    // it nor reports it as left for want of a token.
    let live = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &live.id).join("started"), 30).await;
    kill_supervisor_and_finish(&s, &job.id).await;
    let svc = ServiceProc::start_env_text(&s, &cfg, 1, &format!("AUTOBAHN_TOKEN={}\n", s.token));
    let t0 = std::time::Instant::now();
    while !svc.log().contains("does not resolve") {
        assert!(t0.elapsed() < Duration::from_secs(30), "{}", svc.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_ne!(state(&s, &job.id)["phase"], "done", "{}", svc.log());
    // Logged once, not once per pass, and only for the dead job.
    assert_eq!(
        svc.log().matches("does not resolve").count(),
        1,
        "{}",
        svc.log()
    );
    assert!(!svc.log().contains(&live.id), "{}", svc.log());
    std::fs::write(job_dir(&s, &live.id).join("go"), "").unwrap();
    wait_done(&d, &live.id, 60).await;
    drop(d);
    let mut client = McpProc::start(&s, &cfg).await;
    let t0 = std::time::Instant::now();
    while state(&s, &job.id)["phase"] != "done" || attempts(&s, "WEB-1").await.is_empty() {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "{}",
            job_report(&s.tmp.path().join("state"), &job.id)
        );
        client.call("job_status", json!({ "job": job.id })).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
    client.stdin = None;
    let _ = client.child.wait().await;
    svc.stop().await;
}

/// AB-51: a client.toml that does not parse is waited out, not exited on
/// (an exit would make launchd or systemd restart the service every 10 s);
/// a change to the env file makes the service exit 75 to start again.
#[tokio::test]
async fn a_service_with_a_bad_config_waits_until_its_env_file_changes() {
    let s = setup().await;
    let cfg = s.tmp.path().join("bad.toml");
    std::fs::write(&cfg, "[workers\n").unwrap();
    let mut svc = ServiceProc::start_env_file(&s, &cfg, 1);
    let t0 = std::time::Instant::now();
    while !svc.log().contains("trying again") {
        assert!(t0.elapsed() < Duration::from_secs(30), "{}", svc.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(svc.exit_within(1).await, None, "{}", svc.log());
    assert_eq!(
        svc.log().matches("trying again").count(),
        1,
        "{}",
        svc.log()
    );
    let env = s.tmp.path().join("service-1.env");
    let mut text = std::fs::read_to_string(&env).unwrap();
    text.push_str("EXTRA=1\n");
    std::fs::write(&env, text).unwrap();
    assert_eq!(svc.exit_within(30).await, Some(75), "{}", svc.log());
}

/// Write a meminfo file at `p` with `avail_mib` MiB available (AB-4231).
fn write_meminfo(p: &Path, avail_mib: u64) {
    std::fs::write(
        p,
        format!(
            "MemTotal:       {} kB\nMemAvailable:   {} kB\n",
            128 * 1024 * 1024,
            avail_mib * 1024
        ),
    )
    .unwrap();
}

/// Wait until job `id`'s supervisor log contains `what`.
async fn wait_log(s: &Setup, id: &str, what: &str, secs: u64) {
    let p = ctl(s, id).join("supervisor.log");
    let t = std::time::Instant::now();
    loop {
        if std::fs::read_to_string(&p).is_ok_and(|l| l.contains(what)) {
            return;
        }
        if t.elapsed() >= Duration::from_secs(secs) {
            panic!(
                "{} lacks {what:?} after {secs} s{}",
                p.display(),
                job_report(&s.tmp.path().join("state"), id)
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// AB-4231: under `[host] min_available_mib` a dispatch queues, with a log
/// line naming the gate, though its worker has no `max_jobs`; once the
/// reading is over the floor the queue drains and the job runs.
#[tokio::test]
async fn the_host_floor_queues_a_dispatch_until_memory_frees() {
    let s = setup().await;
    let meminfo = s.tmp.path().join("meminfo");
    write_meminfo(&meminfo, 4096);
    let mut b = D::new(gated(&s));
    b.hooks.meminfo = Some(meminfo.clone());
    b.host.min_available_mib = Some(8192);
    let d = b.build(&s);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    assert_eq!(a.phase.as_deref(), Some("queued"), "{a:?}");
    wait_log(
        &s,
        &a.id,
        "held by the host gate: min_available_mib: 4096 MiB available, under the floor of 8192 MiB",
        30,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!job_dir(&s, &a.id).join("started").exists());
    assert_eq!(state(&s, &a.id)["phase"], "queued");
    write_meminfo(&meminfo, 16384);
    wait_file(&job_dir(&s, &a.id).join("started"), 30).await;
    std::fs::write(job_dir(&s, &a.id).join("go"), "").unwrap();
    wait_done(&d, &a.id, 60).await;
}

/// AB-4231: `[host] max_agent_jobs` caps jobs across workers: at the cap a
/// job of another worker queues, naming the gate, and runs when the first
/// ends.
#[tokio::test]
async fn the_agent_cap_queues_a_dispatch_across_workers() {
    let s = setup().await;
    let wa = gated(&s);
    let wb = wa.clone();
    let mut b = D::new(wa);
    b.workers.push(("pi-b".into(), wb));
    b.hooks.meminfo = Some(PathBuf::from("/nonexistent/meminfo"));
    b.host.max_agent_jobs = Some(1);
    let d = b.build(&s);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &a.id).join("started"), 30).await;
    let q = d.dispatch("WEB-2", "pi-b", &s.repo).await.unwrap();
    assert_eq!(q.phase.as_deref(), Some("queued"), "{q:?}");
    wait_log(
        &s,
        &q.id,
        "held by the host gate: max_agent_jobs: 1 agent session(s) and job(s) running, at the cap of 1",
        30,
    )
    .await;
    assert!(!job_dir(&s, &q.id).join("started").exists());
    std::fs::write(job_dir(&s, &a.id).join("go"), "").unwrap();
    wait_done(&d, &a.id, 60).await;
    wait_file(&job_dir(&s, &q.id).join("started"), 30).await;
    std::fs::write(job_dir(&s, &q.id).join("go"), "").unwrap();
    wait_done(&d, &q.id, 60).await;
}

/// N1 of the second AB-4231 review: a tmux that hangs on the leads' socket
/// held `locks/host.lock` for as long as it hung, so a queued job's cancel
/// took a minute and every other admission waited. Now the lead count gives
/// up after 2 s and falls back to the lead records: the cancel is handled
/// in a few seconds, and another job leaves the queue though every count
/// hangs.
#[tokio::test]
async fn a_tmux_that_hangs_does_not_hold_a_queued_cancel() {
    use std::os::unix::fs::PermissionsExt;
    let s = setup().await;
    let socket = s.tmp.path().join("state/leads/tmux.sock");
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    std::fs::write(&socket, "").unwrap();
    let bin = s.tmp.path().join("hang-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let tmux = bin.join("tmux");
    std::fs::write(&tmux, "#!/bin/sh\nexec sleep 60\n").unwrap();
    std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    let meminfo = s.tmp.path().join("meminfo");
    write_meminfo(&meminfo, 4096);
    let wa = gated(&s);
    let wb = wa.clone();
    let mut b = D::new(wa);
    b.workers.push(("pi-b".into(), wb));
    // The job spec carries it to the supervisor; `extra_env` reaches only
    // the worker.
    b.leads.tmux = Some(tmux);
    b.hooks.meminfo = Some(meminfo.clone());
    b.host.min_available_mib = Some(8192);
    b.host.max_agent_jobs = Some(4);
    let d = b.build(&s);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    assert_eq!(a.phase.as_deref(), Some("queued"), "{a:?}");
    wait_log(
        &s,
        &a.id,
        "timed out after 2s; killed; counting 0 lead session(s) from the lead records",
        30,
    )
    .await;
    wait_log(&s, &a.id, "held by the host gate: min_available_mib", 30).await;
    let t = std::time::Instant::now();
    d.cancel(&a.id).await.unwrap();
    let job = wait_done(&d, &a.id, 60).await;
    assert_eq!(job.end.as_deref(), Some("canceled"), "{job:?}");
    assert!(
        t.elapsed() < Duration::from_secs(15),
        "the cancel took {:?}",
        t.elapsed()
    );
    write_meminfo(&meminfo, 16384);
    let q = d.dispatch("WEB-2", "pi-b", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &q.id).join("started"), 30).await;
    std::fs::write(job_dir(&s, &q.id).join("go"), "").unwrap();
    wait_done(&d, &q.id, 60).await;
}

/// A fake `systemd-run` that records its arguments in `<tmp>/scope-args`
/// (one call per line) and execs the command after `--`; with `fail` set,
/// it refuses every call, as a host without a user manager does.
fn fake_systemd_run(s: &Setup, fail: bool) -> PathBuf {
    let log = s.tmp.path().join("scope-args");
    let body = format!(
        "#!/bin/sh\necho \"$*\" >> {log:?}\n{}\
         while [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n",
        if fail {
            "echo 'Failed to connect to bus' >&2; exit 1\n"
        } else {
            ""
        }
    );
    let p = s.tmp.path().join("fake-systemd-run");
    std::fs::write(&p, body).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

/// AB-4231: a job's supervisor starts in a scope of its own carrying the
/// `[host]` job memory bounds; without bounds no scope is started, and a
/// `systemd-run` that refuses leaves the job running unscoped, as before.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn job_scopes_carry_the_host_memory_bounds() {
    let s = setup().await;
    let log = s.tmp.path().join("scope-args");
    // Bounds set: the probe and the run, both with the properties.
    let mut b = D::new(quick(&s));
    b.hooks.systemd_run = Some(fake_systemd_run(&s, false));
    b.host.job_memory_high_mib = Some(1024);
    b.host.job_memory_max_mib = Some(2048);
    let d = b.build(&s);
    let j = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let done = wait_done(&d, &j.id, 60).await;
    assert_eq!(done.end.as_deref(), Some("succeeded"), "{done:?}");
    let calls = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = calls.lines().collect();
    assert_eq!(lines.len(), 2, "{calls}");
    assert!(lines[0].contains("--unit=probe-1-autobahn-job-") && lines[0].ends_with("-- true"));
    let run = lines[1];
    for want in [
        "--user",
        "--scope",
        "--property=OOMPolicy=continue",
        "--property=MemoryHigh=1024M",
        "--property=MemoryMax=2048M",
        "--expand-environment=no",
        &format!("--unit=autobahn-job-{}-", j.id),
        "run-job",
    ] {
        assert!(run.contains(want), "{run} lacks {want}");
    }
    assert!(!run.contains("/proc/self/exe"), "{run}");
    // No bounds: no scope.
    std::fs::remove_file(&log).unwrap();
    let mut b = D::new(quick(&s));
    b.hooks.systemd_run = Some(fake_systemd_run(&s, false));
    let d = b.build(&s);
    let j = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    let done = wait_done(&d, &j.id, 60).await;
    assert_eq!(done.end.as_deref(), Some("succeeded"), "{done:?}");
    assert!(!log.exists());
    // A refusing systemd-run: both probes fail, the job runs bare.
    let mut b = D::new(quick(&s));
    b.hooks.systemd_run = Some(fake_systemd_run(&s, true));
    b.host.job_memory_max_mib = Some(2048);
    let d = b.build(&s);
    let j = d.dispatch("WEB-3", "pi-local", &s.repo).await.unwrap();
    let done = wait_done(&d, &j.id, 60).await;
    assert_eq!(done.end.as_deref(), Some("succeeded"), "{done:?}");
    let calls = std::fs::read_to_string(&log).unwrap();
    assert_eq!(calls.lines().count(), 2, "{calls}");
    assert!(calls.lines().all(|l| l.ends_with("-- true")), "{calls}");
    // M1 of the review: lead bounds alone still give a job its own scope,
    // with no memory bounds of its own, so a lead's jobs leave its scope.
    std::fs::remove_file(&log).unwrap();
    let mut b = D::new(quick(&s));
    b.hooks.systemd_run = Some(fake_systemd_run(&s, false));
    b.host.lead_memory_max_mib = Some(4096);
    let d = b.build(&s);
    let j = d.dispatch("WEB-4", "pi-local", &s.repo).await.unwrap();
    let done = wait_done(&d, &j.id, 60).await;
    assert_eq!(done.end.as_deref(), Some("succeeded"), "{done:?}");
    let calls = std::fs::read_to_string(&log).unwrap();
    let run = calls.lines().nth(1).unwrap();
    assert!(run.contains("--property=OOMPolicy=continue"), "{run}");
    assert!(!run.contains("MemoryMax"), "{run}");
}

/// B2 and M8 of the AB-4231 review: a job the floor holds logs the hold
/// once while the reading moves, not once per poll, and `job_status` names
/// the gate though the worker has no `max_jobs` (no slots to show).
#[tokio::test]
async fn a_held_job_logs_once_per_gate_and_its_status_names_the_gate() {
    let s = setup().await;
    let meminfo = s.tmp.path().join("meminfo");
    write_meminfo(&meminfo, 4096);
    let mut b = D::new(gated(&s));
    b.hooks.meminfo = Some(meminfo.clone());
    b.host.min_available_mib = Some(8192);
    let d = b.build(&s);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_log(&s, &a.id, "held by the host gate: min_available_mib", 30).await;
    let q = d.job(&a.id).await.unwrap().queue.unwrap();
    assert_eq!(q.slots, 0);
    assert!(
        q.held_by
            .as_deref()
            .is_some_and(|h| h.contains("min_available_mib: 4096 MiB available")),
        "{q:?}"
    );
    // New readings under the same gate: polls every second, no new line.
    for avail in [4000, 3900, 3800] {
        write_meminfo(&meminfo, avail);
        tokio::time::sleep(Duration::from_millis(1500)).await;
    }
    let log = std::fs::read_to_string(ctl(&s, &a.id).join("supervisor.log")).unwrap();
    assert_eq!(log.matches("held by the host gate").count(), 1, "{log}");
    write_meminfo(&meminfo, 16384);
    wait_file(&job_dir(&s, &a.id).join("started"), 30).await;
    assert!(state(&s, &a.id).get("host_hold").is_none());
    std::fs::write(job_dir(&s, &a.id).join("go"), "").unwrap();
    wait_done(&d, &a.id, 60).await;
}

/// B3 of the AB-4231 review: at exactly the floor, a burst of dispatches
/// used to start together on one reading. Now each admission starts the
/// settle time, and the next job leaves the queue only after it.
#[tokio::test]
async fn a_burst_at_the_floor_starts_one_job_per_settle_time() {
    let s = setup().await;
    let meminfo = s.tmp.path().join("meminfo");
    write_meminfo(&meminfo, 8192);
    let mut b = D::new(gated(&s));
    b.hooks.meminfo = Some(meminfo.clone());
    b.host.min_available_mib = Some(8192);
    // Long enough that the worker start-up of a loaded host does not hide
    // it; the third job is held after the second admission too.
    b.host.admission_settle_secs = Some(5);
    let d = b.build(&s);
    let mut ids = Vec::new();
    for t in ["WEB-1", "WEB-2", "WEB-3"] {
        ids.push(d.dispatch(t, "pi-local", &s.repo).await.unwrap().id);
    }
    let started = |id: &str| job_dir(&s, id).join("started");
    wait_file(&started(&ids[0]), 30).await;
    wait_log(
        &s,
        &ids[1],
        "held by the host gate: admission_settle_secs",
        30,
    )
    .await;
    assert!(!started(&ids[1]).exists() && !started(&ids[2]).exists());
    wait_file(&started(&ids[1]), 60).await;
    wait_file(&started(&ids[2]), 60).await;
    for id in &ids {
        std::fs::write(job_dir(&s, id).join("go"), "").unwrap();
    }
    for id in &ids {
        wait_done(&d, id, 60).await;
    }
}

/// A surviving mutant of the AB-4231 review (the lock released early): a
/// job leaving the queue holds
/// `locks/host.lock` until it is `starting`, so no other admission decides
/// on a count without it.
#[tokio::test]
async fn a_job_leaving_the_queue_holds_the_host_lock() {
    let s = setup().await;
    let pause = s.tmp.path().join("leave");
    let mut b = D::new(gated(&s));
    b.hooks.meminfo = Some(PathBuf::from("/nonexistent/meminfo"));
    b.hooks.leave_queue_pause = Some(pause.clone());
    b.host.max_agent_jobs = Some(2);
    let d = b.build(&s);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&s.tmp.path().join("leave.paused"), 30).await;
    let state_dir = s.tmp.path().join("state");
    assert!(
        autobahn_client::host::try_lock(&state_dir)
            .unwrap()
            .is_none(),
        "the host lock is held while the job leaves the queue"
    );
    std::fs::write(&pause, "").unwrap();
    wait_file(&job_dir(&s, &a.id).join("started"), 30).await;
    assert!(
        autobahn_client::host::try_lock(&state_dir)
            .unwrap()
            .is_some()
    );
    std::fs::write(job_dir(&s, &a.id).join("go"), "").unwrap();
    wait_done(&d, &a.id, 60).await;
}

/// M2 and M5 of the AB-4231 review: a live lead session on the state
/// directory's tmux server counts toward `max_agent_jobs` for a dispatch;
/// once its server is gone it does not, though tmux leaves the socket file
/// and nobody has marked the lead's record ended (P1 of the third review).
#[tokio::test]
async fn a_live_lead_session_counts_toward_the_agent_cap() {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("no tmux here; skipped");
        return;
    }
    let s = setup().await;
    let socket = s.tmp.path().join("state/leads/tmux.sock");
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let tmux = |args: &[&str]| {
        Command::new("tmux")
            .arg("-S")
            .arg(&socket)
            .args(args)
            .status()
            .unwrap()
    };
    assert!(tmux(&["new-session", "-d", "-s", "lead-AB", "sleep 600"]).success());
    let mut b = D::new(gated(&s));
    b.hooks.meminfo = Some(PathBuf::from("/nonexistent/meminfo"));
    b.host.max_agent_jobs = Some(1);
    let d = b.build(&s);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_log(
        &s,
        &a.id,
        "held by the host gate: max_agent_jobs: 1 agent session(s) and job(s) running",
        30,
    )
    .await;
    assert!(!job_dir(&s, &a.id).join("started").exists());
    let lead = s.tmp.path().join("state/leads/AB");
    std::fs::create_dir_all(&lead).unwrap();
    let pd = autobahn_client::leads::state::ProjectDir::new(&s.tmp.path().join("state"), "AB");
    let record = json!({
        "session": "s-AB", "started_ms": 1, "argv": ["claude"], "client": "c",
        "converted": false,
    });
    pd.set_current(Some(&serde_json::from_value(record).unwrap()))
        .unwrap();
    tmux(&["kill-server"]);
    wait_file(&job_dir(&s, &a.id).join("started"), 30).await;
    std::fs::write(job_dir(&s, &a.id).join("go"), "").unwrap();
    wait_done(&d, &a.id, 60).await;
}
