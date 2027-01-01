//! The detached process that owns one dispatched job (docs/design.md, "Job
//! supervisors"). `dispatch` starts it as `autobahn-client run-job <id>`;
//! it forks once more and calls `setsid`, so it is never a descendant of the
//! MCP process, then spawns the worker through the start gate
//! (`exec-worker`), waits for it, commits, pushes, releases the task and
//! uploads the attempt. Its progress is in `state.json` in the job's control
//! directory, which every client reads.
//!
//! A supervisor that dies is found by the next client that looks (the
//! `flock` on `supervisor.lock` is free and the phase is not `done`), which
//! starts `run-job <id> --recover`: recovery kills what is left of the job,
//! and may release the task and upload the attempt.

use std::collections::BTreeMap;
use std::fs::File;
use std::future::Future;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use autobahn_types::{AgentInfo, AttemptOutcome, CodeRef, Handoff, NewAttempt, NewHandoff};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;

use crate::dispatch::{
    self, FinishFail, FinishHooks, HANDOFF_FILE, HANDOFF_FILE_BYTES, Job, JobState,
    PROMPT_TEMPLATE_NAME, REJECTED_ATTEMPT_FILE, RENEW_EVERY, TRAJECTORY_DIR,
    TRAJECTORY_STDOUT_FILE, UploadMode, cap, handoff_body, read_regular_limited, truncated,
};
use crate::gc;
use crate::git::{PushTarget, Repo};
use crate::jobfiles::{
    self, CANCEL_FILE, End, FinishInput, LOCK_FILE, Layout, Owner, Phase, START_TIMEOUT_FILE,
    SUPERVISOR_LOG, SideBranch, Spec, State, WorkerProc,
};
use crate::lease;
use crate::procs::{self, ProcRead, SUPERVISOR_ENV};
use crate::progress::{
    CLAUDE_STREAM_JSON, Deadline, Kind, PROGRESS_EVERY, Probe, ResultEvent, ResultWatch, TERM_GRACE,
};
use crate::push_repo::BundlePush;
use crate::roles::JobAuth;
use crate::shared_state::{self, Snapshot};
use crate::tracker::{RetryPolicy, Tracker, is_refusal, is_unauthorized, is_unreachable};

/// Test hooks the supervisor and recovery processes honour in debug builds
/// (subsection 8). They travel on stdin, never in a file a worker could
/// rewrite.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Hooks {
    /// A named point at which the process kills itself with SIGKILL.
    pub exit_after: Option<String>,
    /// A named point and a path: at the point, create `<path>.paused` and
    /// wait until `<path>` exists.
    pub pause: Option<(String, PathBuf)>,
    /// Overrides the worker's timeout.
    pub timeout_ms: Option<u64>,
    /// A delay before each queue round.
    pub queue_poll_offset_ms: Option<u64>,
    /// `finish` fails after its `release_task` succeeded.
    #[serde(default)]
    pub release_response_lost: bool,
    /// `finish`'s push fails after `git push` and its check succeeded.
    #[serde(default)]
    pub push_error_after_push: bool,
    /// The first fallback release is not sent and counts as no response.
    #[serde(default)]
    pub fallback_release_no_response: bool,
    /// The intermediate exits 1 right after `fork`.
    #[serde(default)]
    pub intermediate_exit_early: bool,
    /// The command `in_finishing_git` starts in place of `sleep 60`. On
    /// macOS the kernel does not return the environment of an Apple
    /// platform binary such as /bin/sleep, so a test that needs the child
    /// matched by its environment passes a program of its own.
    #[serde(default)]
    pub sleep_command: Option<Vec<String>>,
    /// Overrides the first wait of [`RetryPolicy::SUPERVISOR`].
    #[serde(default)]
    pub retry_first_delay_ms: Option<u64>,
    /// Overrides the budget of [`RetryPolicy::SUPERVISOR`]. Renewals do
    /// not use it: their budget is the lease time left less `LEASE_MARGIN`.
    #[serde(default)]
    pub retry_budget_ms: Option<u64>,
    /// Overrides the 10-minute renew interval.
    #[serde(default)]
    pub renew_every_ms: Option<u64>,
    /// Overrides the worker's idle timeout.
    #[serde(default)]
    pub idle_timeout_ms: Option<u64>,
    /// Overrides the 10 s progress check interval.
    #[serde(default)]
    pub progress_every_ms: Option<u64>,
    /// Each progress check's read of the worktree's `HEAD` waits this long
    /// before it starts. Debug builds only.
    #[serde(default)]
    pub head_delay_ms: Option<u64>,
    /// Overrides the 10 s a progress check waits for `HEAD`. Debug builds
    /// only.
    #[serde(default)]
    pub head_timeout_ms: Option<u64>,
    /// Overrides the 60 s between SIGTERM and SIGKILL at the deadline.
    #[serde(default)]
    pub term_grace_ms: Option<u64>,
    /// Overrides the worker's `result_grace_seconds`.
    #[serde(default)]
    pub result_grace_ms: Option<u64>,
    /// At the deadline, before the worker is stopped, move `deadline_ms`
    /// in state.json and the supervisor's record of it this many ms
    /// earlier, as a machine suspended that long after the last poll tick
    /// leaves them.
    #[serde(default)]
    pub stale_deadline_ms: Option<u64>,
    /// The worker stage's poll tick reads no `extend_job` requests, so only
    /// the deadline branch applies one. Debug builds only.
    #[serde(default)]
    pub poll_ignores_extends: bool,
    /// Overrides [`AFTER_WORKER_LIMIT`].
    #[serde(default)]
    pub after_worker_limit_ms: Option<u64>,
    /// The process that started the job (a test binary). Once it is gone,
    /// the supervisor or recovery process kills the worker's group and its
    /// own, so a test binary that dies by a signal leaves no `run-job`
    /// process behind.
    #[serde(default)]
    pub owner_pid: Option<i32>,
    /// The job-end sweep signals only processes whose working directory is
    /// in this directory (`procs::sweep_job_processes`'s `scope`). A test
    /// passes its temporary directory, so that a sweep it runs, or a
    /// mutated one, cannot reach a process the test did not start.
    #[serde(default)]
    pub sweep_scope: Option<PathBuf>,
    /// Added to the wall clock in S2's skew margin test only.
    #[serde(default)]
    pub clock_offset_ms: Option<i64>,
    /// While this path exists, every tracker call of the supervisor or
    /// recovery is treated as getting no response.
    #[serde(default)]
    pub server_unreachable_while: Option<PathBuf>,
    /// Act as a stage-1 supervisor when the server does not respond around
    /// `finish`: push without S2's check, and keep a release that gets no
    /// response in `release.pending.json` instead of exiting at the resume
    /// point. Stage 2 writes that file for no job, so the tests of
    /// `complete_pending_release`, which stays for files a stage-1 owner
    /// left, use this to make one.
    #[serde(default)]
    pub stage1_keep_release: bool,
    /// Overrides [`ENGINE_CHECK_EVERY`].
    #[serde(default)]
    pub engine_every_ms: Option<u64>,
    /// Recovery's `procs::ExitWatch::open` returns an error, as it does on
    /// EMFILE or a seccomp filter that refuses `pidfd_open`.
    #[serde(default)]
    pub watch_open_fails: bool,
    /// Overrides the per-try timeout and the wait between tries of the
    /// gateway's job-end call (`crate::gateway`). Debug builds only.
    #[serde(default)]
    pub gateway_try_ms: Option<u64>,
    /// Push through a bundle and the supervisor's own repository
    /// ([`crate::push_repo`]) as a sandboxed job on Linux does, for a job
    /// with no sandbox. Debug builds only.
    #[serde(default)]
    pub bundle_push: bool,
    /// With the bundle push, replace the bundle after git writes it:
    /// `symlink`, `fifo` or `corrupt`. Debug builds only.
    #[serde(default)]
    pub bundle_tamper: Option<String>,
    /// The file the host gate reads MemAvailable from, in place of
    /// /proc/meminfo (AB-4231). Debug builds only.
    #[serde(default)]
    pub meminfo: Option<PathBuf>,
    /// The `systemd-run` the job scope is started with (AB-4231). Debug
    /// builds only.
    #[serde(default)]
    pub systemd_run: Option<PathBuf>,
    /// A queued job leaving the queue creates `<path>.paused` and waits for
    /// `<path>` before its lease check, with `locks/host.lock` held when the
    /// host gate queued it (AB-4231). Debug builds only.
    #[serde(default)]
    pub leave_queue_pause: Option<PathBuf>,
}

impl Hooks {
    /// The retry policy of a supervisor's calls, and of the uploads a client
    /// resumes at start: [`RetryPolicy::SUPERVISOR`], with the test overrides
    /// in a debug build.
    pub fn supervisor_policy(&self) -> RetryPolicy {
        let mut p = RetryPolicy::SUPERVISOR;
        if cfg!(debug_assertions) {
            if let Some(ms) = self.retry_first_delay_ms {
                p.first_delay = Duration::from_millis(ms);
                p.max_delay = p.max_delay.max(p.first_delay);
            }
            if let Some(ms) = self.retry_budget_ms {
                p.budget = Duration::from_millis(ms);
            }
        }
        p
    }

    fn idle_timeout(&self) -> Option<Duration> {
        self.idle_timeout_ms
            .filter(|_| cfg!(debug_assertions))
            .map(Duration::from_millis)
    }

    fn result_grace(&self) -> Option<Duration> {
        self.result_grace_ms
            .filter(|_| cfg!(debug_assertions))
            .map(Duration::from_millis)
    }

    fn progress_every(&self) -> Duration {
        match self.progress_every_ms {
            Some(ms) if cfg!(debug_assertions) => Duration::from_millis(ms),
            _ => PROGRESS_EVERY,
        }
    }

    fn term_grace(&self) -> Duration {
        match self.term_grace_ms {
            Some(ms) if cfg!(debug_assertions) => Duration::from_millis(ms),
            _ => TERM_GRACE,
        }
    }

    /// The per-try timeout and the wait between tries of the gateway's
    /// job-end call.
    fn gateway_timing(&self) -> (Duration, Duration) {
        match self.gateway_try_ms {
            Some(ms) if cfg!(debug_assertions) => {
                (Duration::from_millis(ms), Duration::from_millis(ms / 6))
            }
            _ => (crate::gateway::TRY_TIMEOUT, crate::gateway::RETRY_DELAY),
        }
    }

    fn renew_every(&self) -> Duration {
        match self.renew_every_ms {
            Some(ms) if cfg!(debug_assertions) => Duration::from_millis(ms),
            _ => RENEW_EVERY,
        }
    }

    fn after_worker_limit(&self) -> Duration {
        match self.after_worker_limit_ms {
            Some(ms) if cfg!(debug_assertions) => Duration::from_millis(ms),
            _ => AFTER_WORKER_LIMIT,
        }
    }

    fn owner_pid(&self) -> Option<i32> {
        self.owner_pid.filter(|_| cfg!(debug_assertions))
    }

    fn engine_every(&self) -> Duration {
        match self.engine_every_ms {
            Some(ms) if cfg!(debug_assertions) => Duration::from_millis(ms),
            _ => ENGINE_CHECK_EVERY,
        }
    }

    fn sweep_scope(&self) -> Option<PathBuf> {
        self.sweep_scope.clone().filter(|_| cfg!(debug_assertions))
    }

    /// Where the host gate reads MemAvailable (AB-4231).
    fn meminfo(&self) -> PathBuf {
        match &self.meminfo {
            Some(p) if cfg!(debug_assertions) => p.clone(),
            _ => PathBuf::from(crate::host::MEMINFO),
        }
    }

    /// What starts the job's scope (AB-4231).
    fn systemd_run(&self) -> PathBuf {
        match &self.systemd_run {
            Some(p) if cfg!(debug_assertions) => p.clone(),
            _ => PathBuf::from("systemd-run"),
        }
    }

    fn watch_open_fails(&self) -> bool {
        self.watch_open_fails && cfg!(debug_assertions)
    }
}

/// How often the supervisor looks for an inference engine among the running
/// worker's processes.
pub const ENGINE_CHECK_EVERY: Duration = Duration::from_secs(30);

/// How long an engine has after SIGTERM before SIGKILL.
const ENGINE_TERM_GRACE: Duration = Duration::from_secs(5);

/// How long a supervisor may take from the end of its worker to the end of
/// the job (`finishing`, `uploading` and the cleanup) before it kills its own
/// process group and leaves the job to recovery. Most steps are bounded on
/// their own: a git command by its 300 s timeout (git.rs), a server call by
/// the 15-minute [`RetryPolicy::SUPERVISOR`] budget plus up to 120 s for its
/// last try (tracker.rs). The longest path makes about five server calls
/// (release, lease check, release again or write_handoff, the attempt upload)
/// and a dozen git commands, about 2.5 h if every one ran to its limit. Some
/// steps are not bounded by any other timer, so this limit is the last bound.
/// A worker that replaces `info/attributes` or `info/exclude` with a FIFO no
/// longer reaches it: `after_worker` checks both files before any git command
/// and fails the job (AB-131).
pub const AFTER_WORKER_LIMIT: Duration = Duration::from_secs(4 * 60 * 60);

/// The file in the job's control directory the backstop writes before it
/// kills the supervisor. It holds the limit, e.g. `4 h`; recovery reports it.
pub const AFTER_WORKER_LIMIT_FILE: &str = "after-worker-limit";

/// A limit as recovery reports it: whole hours as `4 h`, else seconds.
fn limit_text(limit: Duration) -> String {
    let s = limit.as_secs();
    if s > 0 && s.is_multiple_of(3600) {
        format!("{} h", s / 3600)
    } else {
        format!("{s} s")
    }
}

/// Kills this process's group when its limit passes before it is dropped.
struct Backstop {
    _cancel: std::sync::mpsc::Sender<()>,
}

impl Backstop {
    fn start(limit: Duration, id: &str, ctl: &Path) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let id = id.to_string();
        let marker = ctl.join(AFTER_WORKER_LIMIT_FILE);
        // A thread of its own, so a stalled runtime cannot delay it.
        std::thread::spawn(move || {
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(limit) {
                tracing::error!(
                    "job {id}: the job did not end within {} s of its worker's end; killing \
                     this supervisor so recovery finishes the job",
                    limit.as_secs()
                );
                // Recovery reads this to say why the supervisor died.
                let _ = std::fs::write(&marker, limit_text(limit));
                kill_own_group();
            }
        });
        Self { _cancel: tx }
    }
}

/// SIGKILL this process's group: the supervisor (a session and group leader
/// after `setsid`) and any git command it started. The worker leads a group
/// of its own and is not in it.
fn kill_own_group() {
    // SAFETY: killpg and getpgrp have no memory-safety preconditions.
    unsafe {
        libc::killpg(libc::getpgrp(), libc::SIGKILL);
        // Not reached unless killpg failed.
        libc::kill(libc::getpid(), libc::SIGKILL);
    }
}

/// A test hook: once `owner` is gone, kill job `id`'s worker group and this
/// process's group. Checks every 200 ms on a thread of its own.
fn watch_owner(owner: i32, ctl: PathBuf, id: String) {
    std::thread::spawn(move || {
        while procs::pid_exists(owner) {
            std::thread::sleep(Duration::from_millis(200));
        }
        eprintln!("run-job {id}: test hook: owner {owner} is gone; killing the job's processes");
        if let Ok(st) = jobfiles::read_state(&ctl)
            && let Some(w) = &st.worker
        {
            procs::kill_worker_group(w.pid, &w.start, &id, || {});
        }
        kill_own_group();
    });
}

/// What `dispatch` or a finder passes on the supervisor's stdin: what must
/// not be on disk.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Payload {
    /// The worker's own token. A job with a role does not use it: its tokens
    /// are in its control directory ([`crate::roles`]).
    pub token: Option<String>,
    /// The token of each role the dispatching client or finder has one for,
    /// by role name, to mint another supervisor token for this job, or for a
    /// dead job this one finds in its queue.
    #[serde(default)]
    pub role_tokens: BTreeMap<String, String>,
    #[serde(default)]
    pub worker_env: Vec<(String, String)>,
    pub supervisor_fd: Option<RawFd>,
    pub task_fd: Option<RawFd>,
    /// The finder's server, for a recovery from `dispatching`, which has no
    /// `spec.json` to read it from.
    #[serde(default)]
    pub server: Option<String>,
    #[serde(default)]
    pub hooks: Hooks,
}

impl Payload {
    /// What this process acts for the job `st` with.
    fn auth(&self, ctl: &Path, st: &State) -> JobAuth {
        JobAuth::of(
            ctl,
            st,
            || self.token.clone(),
            |r| self.role_tokens.get(r).cloned(),
        )
    }
}

/// The program supervisors and gates are started from: this binary.
pub fn own_program() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        PathBuf::from("/proc/self/exe")
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::current_exe().unwrap_or_else(|_| PathBuf::from("autobahn-client"))
    }
}

// ---------------------------------------------------------------------------
// exec-worker: the start gate.

/// `autobahn-client exec-worker -- <program> <args>`: wait for one byte on
/// descriptor 3, then exec the program. End of file exits 125 without
/// running it; an exec error is written to stderr and as an errno to
/// descriptor 4, and exits 127. Runs before any runtime or thread starts.
pub fn exec_worker_main(args: &[String]) -> i32 {
    // The status pipe's write end closes at exec.
    let _ = procs::set_cloexec(4);
    let rest = match args.iter().position(|a| a == "--") {
        Some(i) => &args[i + 1..],
        None => args,
    };
    let Some(program) = rest.first() else {
        let _ = writeln!(std::io::stderr(), "exec-worker: no program");
        return 127;
    };
    // SAFETY: descriptor 3 is the gate pipe's read end, owned by this
    // process from here on.
    let mut gate = unsafe { File::from_raw_fd(3) };
    let mut b = [0u8; 1];
    let got = loop {
        match gate.read(&mut b) {
            Ok(n) => break n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break 0,
        }
    };
    drop(gate);
    if got == 0 {
        return 125;
    }
    use std::os::unix::process::CommandExt;
    let e = std::process::Command::new(program).args(&rest[1..]).exec();
    let _ = writeln!(std::io::stderr(), "exec {program}: {e}");
    let errno = e.raw_os_error().unwrap_or(libc::ENOEXEC);
    // SAFETY: descriptor 4 is the status pipe's write end.
    let mut status = unsafe { File::from_raw_fd(4) };
    let _ = status.write_all(&errno.to_ne_bytes());
    127
}

// ---------------------------------------------------------------------------
// run-job: the intermediate, the fork, and the supervisor's entry.

/// `autobahn-client run-job <id> --state-dir <dir> [--recover]`. Reads the
/// payload from stdin, forks, and the child (after `setsid`) runs the
/// supervisor or recovery; the intermediate exits once the child has
/// written its byte. Runs before any runtime or thread starts.
pub fn run_job_main(args: &[String]) -> i32 {
    let mut id = None;
    let mut state_dir = None;
    let mut recover = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--state-dir" => state_dir = it.next().map(PathBuf::from),
            "--recover" => recover = true,
            s if id.is_none() => id = Some(s.to_string()),
            s => {
                eprintln!("run-job: unexpected argument {s:?}");
                return 2;
            }
        }
    }
    let (Some(id), Some(state_dir)) = (id, state_dir) else {
        eprintln!("run-job: usage: run-job <id> --state-dir <dir> [--recover]");
        return 2;
    };
    let mut input = Vec::new();
    if let Err(e) = std::io::stdin().read_to_end(&mut input) {
        eprintln!("run-job: reading stdin: {e}");
        return 1;
    }
    let payload: Payload = match serde_json::from_slice(&input) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("run-job: stdin does not parse: {e}");
            return 1;
        }
    };
    let (r, w) = match procs::cloexec_pipe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("run-job: pipe: {e}");
            return 1;
        }
    };
    // SAFETY: this process has one thread (no runtime has started), so the
    // child may run any code after fork.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        eprintln!("run-job: fork: {}", std::io::Error::last_os_error());
        return 1;
    }
    if pid > 0 {
        drop(w);
        if cfg!(debug_assertions) && payload.hooks.intermediate_exit_early {
            return 1;
        }
        let mut f = File::from(r);
        let mut b = [0u8; 1];
        return match f.read(&mut b) {
            Ok(1) => 0,
            _ => 1,
        };
    }
    drop(r);
    // SAFETY: setsid has no memory-safety preconditions; the child is not a
    // group leader, so it succeeds.
    unsafe {
        libc::setsid();
    }
    {
        let mut f = File::from(w);
        // The intermediate may already have exited (EPIPE; SIGPIPE is
        // ignored in a Rust program).
        let _ = f.write_all(&[1]);
    }
    set_process_name();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("run-job: runtime: {e}");
            return 1;
        }
    };
    let layout = Layout::new(&state_dir);
    if let Some(owner) = payload.hooks.owner_pid() {
        watch_owner(owner, layout.ctl(&id), id.clone());
    }
    let ledger_dir = state_dir.clone();
    rt.block_on(async move {
        let ctl = layout.ctl(&id);
        let p = payload.clone();
        let r = if recover {
            recover_main(layout, id.clone(), payload).await
        } else {
            supervise_main(layout, id.clone(), payload).await
        };
        // The credit guard's record of an ended credit-backed job (AB-3041),
        // which outlives the job directory. gc writes it too, before it
        // removes anything of the job, so a failure here is only logged.
        if let Ok(st) = jobfiles::read_state(&ctl)
            && let Ok(spec) = jobfiles::read_spec(&ctl)
            && let Err(e) = crate::dispatch::record_credit_job(
                &ledger_dir,
                &id,
                &st,
                &spec,
                jobfiles::now_ms() as i64,
            )
        {
            tracing::warn!("job {id}: writing its API-credit ledger entry: {e:#}");
        }
        // After `done` and with the job's locks free, so that neither a
        // waiting client nor a new dispatch of the task waits for this call.
        if let Ok(st) = jobfiles::read_state(&ctl)
            && st.role.is_some()
        {
            let hooks = &p.hooks;
            let server = jobfiles::read_spec(&ctl)
                .map(|s| s.server)
                .ok()
                .or(p.server.clone())
                .unwrap_or_default();
            crate::roles::revoke_finished(
                &server,
                &p.auth(&ctl, &st),
                hooks.supervisor_policy(),
                &st,
                &ctl,
                hooks.server_unreachable_while.clone(),
            )
            .await;
        }
        if let Err(e) = r {
            tracing::error!("job {id}: {e:#}");
            return 1;
        }
        0
    })
}

/// On Linux, name the process `autobahn-job` so `pkill autobahn-client`
/// does not match it. macOS takes the name from the executable.
fn set_process_name() {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: PR_SET_NAME reads a NUL-terminated string of at most 16
        // bytes.
        unsafe {
            libc::prctl(
                libc::PR_SET_NAME,
                c"autobahn-job".as_ptr() as libc::c_ulong,
                0,
                0,
                0,
            );
        }
    }
}

/// Take a lock descriptor passed at `fd`: mark it close-on-exec so the
/// worker does not inherit it.
fn adopt_fd(fd: Option<RawFd>) -> Option<File> {
    let fd = fd?;
    procs::set_cloexec(fd).ok()?;
    // SAFETY: the descriptor was placed at `fd` by the parent for this
    // process, which owns it from here on.
    Some(unsafe { File::from_raw_fd(fd) })
}

/// Start `run-job <id>` (with `--recover` for a recovery) by the double
/// fork: spawn the intermediate with the lock descriptors placed at 3 and 4,
/// write `payload` to its stdin, and wait up to 10 s for it to exit. The
/// caller closes its own lock descriptors afterwards.
pub async fn start_detached(
    program: &Path,
    layout: &Layout,
    id: &str,
    recover: bool,
    payload: &Payload,
    fds: &[(RawFd, RawFd)],
) -> Result<std::process::ExitStatus> {
    let ctl = layout.ctl(id);
    let ctl = if ctl.exists() {
        ctl
    } else {
        layout.ctl_tmp(id)
    };
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(ctl.join(SUPERVISOR_LOG))
        .with_context(|| format!("opening {}", ctl.join(SUPERVISOR_LOG).display()))?;
    let placement = procs::FdPlacement::new(fds)?;
    // The job's own scope with the `[host]` memory bounds (AB-4231), when
    // the spec carries them and `systemd-run` works here; else the bare
    // command, as before.
    let mut cmd = match job_scope(&ctl, id, program, &payload.hooks).await {
        Some((run, args)) => {
            let mut c = tokio::process::Command::new(run);
            c.args(args);
            c
        }
        None => tokio::process::Command::new(program),
    };
    cmd.arg("run-job")
        .arg(id)
        .arg("--state-dir")
        .arg(&layout.state_dir);
    if recover {
        cmd.arg("--recover");
    }
    cmd.env(SUPERVISOR_ENV, id)
        .stdin(Stdio::piped())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .kill_on_drop(false);
    // SAFETY: the closure only calls dup2, which is async-signal-safe.
    unsafe {
        cmd.pre_exec(placement.pre_exec());
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("starting {} run-job", program.display()))?;
    drop(placement);
    if let Some(mut si) = child.stdin.take() {
        let bytes = serde_json::to_vec(payload)?;
        let _ = si.write_all(&bytes).await;
        drop(si);
    }
    match tokio::time::timeout(Duration::from_secs(10), child.wait()).await {
        Ok(s) => Ok(s?),
        Err(_) => {
            let _ = child.start_kill();
            Ok(child.wait().await?)
        }
    }
}

/// The program `systemd-run` is to exec for `run-job`. systemd-run execs
/// the command itself, so by then `/proc/self/exe` would name systemd-run's
/// own binary; and the link's target is no good either once the client's
/// binary has been replaced on disk (an upgrade while it runs, design.md
/// "6. Upgrades"): it then reads `<path> (deleted)`. `/proc/<pid>/exe` of
/// this process (`pid`) opens the binary this process runs, replaced or
/// not, and this process is alive at the exec: [`start_detached`] waits
/// for the intermediate, which systemd-run becomes.
fn scope_program(program: &Path, pid: u32) -> PathBuf {
    if program == Path::new("/proc/self/exe") {
        PathBuf::from(format!("/proc/{pid}/exe"))
    } else {
        program.to_path_buf()
    }
}

/// How long the job scope's probe may take before the job runs unscoped.
const SCOPE_TIMEOUT: Duration = Duration::from_secs(10);

/// The systemd scope job `id`'s supervisor is started in (AB-4231), when
/// the job's spec carries `[host]` job memory bounds, or lead memory bounds
/// (a lead's MCP process runs in the lead's scope, and a job started bare
/// from it would count against the lead's limit): the `systemd-run --user
/// --scope` program and arguments, ending with `--` and the program, to put
/// in front of `run-job`'s own arguments. `systemd-run --scope` execs the
/// command in place, so the pid, the lock descriptors placed at 3 and 4,
/// stdio and the exit status are the intermediate's as without it, and the
/// whole job tree (the supervisor after its fork, the worker, its builds)
/// stays in the scope. The scope has `OOMPolicy=continue`, so an OOM kill
/// at `MemoryMax=` takes the kernel's victim inside the scope, not the
/// scope (AB-3891). The unit name gets a unique suffix: a recovery may
/// start while the dead job's worker still holds the old scope's name.
///
/// `None` runs the bare command, as before this field: not Linux, no
/// bounds in the spec, or a probe showing `systemd-run` cannot start a
/// scope from this environment, the last with a warning in the
/// dispatching process's log.
async fn job_scope(
    ctl: &Path,
    id: &str,
    program: &Path,
    hooks: &Hooks,
) -> Option<(PathBuf, Vec<String>)> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let host = jobfiles::read_spec(ctl).ok()?.host;
    let props = host.job_properties();
    if props.is_empty() && !host.lead_bounded() {
        return None;
    }
    let program = scope_program(program, std::process::id());
    let run = hooks.systemd_run();
    let unique = format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    );
    let base = |unit: String| {
        let mut v = vec![
            "--user".to_string(),
            "--scope".into(),
            "--quiet".into(),
            "--collect".into(),
            format!("--unit={unit}"),
            "--property=OOMPolicy=continue".into(),
        ];
        v.extend(props.iter().cloned());
        v
    };
    // As the lead wrapper (AB-3891): first with `--expand-environment=no`
    // (a systemd from 254 on would otherwise expand `${...}` in the
    // arguments), then without it for a systemd-run that refuses the
    // option. The probe runs with the same properties, so a systemd that
    // refuses one runs the job bare rather than failing the start.
    let mut why = String::new();
    for (i, extra) in [Some("--expand-environment=no"), None].iter().enumerate() {
        let mut args = base(format!("probe-{}-autobahn-job-{id}-{unique}.scope", i + 1));
        args.extend(extra.iter().map(|s| s.to_string()));
        let mut c = tokio::process::Command::new(&run);
        c.args(&args)
            .args(["--", "true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        match tokio::time::timeout(SCOPE_TIMEOUT, c.output()).await {
            Ok(Ok(o)) if o.status.success() => {
                let mut args = base(format!("autobahn-job-{id}-{unique}.scope"));
                args.extend(extra.iter().map(|s| s.to_string()));
                args.push("--".into());
                args.push(program.display().to_string());
                return Some((run, args));
            }
            Ok(Ok(o)) => {
                why = format!(
                    "{} ({})",
                    String::from_utf8_lossy(&o.stderr).trim(),
                    o.status
                );
            }
            Ok(Err(e)) => why = format!("running {}: {e}", run.display()),
            Err(_) => why = "the probe timed out".into(),
        }
    }
    tracing::warn!(
        "job {id}: no scope of its own with the [host] memory bounds: {why}; the job \
         runs unscoped"
    );
    None
}

/// Act as a finder for job `id`, whose `supervisor.lock` the caller holds
/// (`lock`) and whose owner is dead: take the task lock if free, write
/// `recovering`, start the recovery process, and return the state written.
#[allow(clippy::too_many_arguments)]
pub async fn start_recovery(
    program: &Path,
    layout: &Layout,
    id: &str,
    lock: File,
    task_lock: Option<File>,
    mut st: State,
    token: Option<String>,
    role_tokens: &BTreeMap<String, String>,
    server: &str,
    hooks: &Hooks,
) -> Result<State> {
    let ctl = layout.ctl(id);
    // Without a token the recovery would give up on the push, the release and
    // the upload for good, and another client may have the role's token.
    if let Some(role) = st.role.clone()
        && !JobAuth::of(&ctl, &st, || None, |r| role_tokens.get(r).cloned()).resolves()
    {
        return leave_unrecoverable(&ctl, id, &role, st).await;
    }
    let task_lock = match task_lock {
        Some(l) => Some(l),
        None => procs::try_lock(&layout.task_lock(&st.job.task))
            .ok()
            .flatten(),
    };
    if st.phase != Phase::Recovering {
        st.recovering_from = Some(st.phase.clone());
        // The phase the first dead owner left (S5); a later finder keeps it.
        if st.lost_phase.is_none() {
            st.lost_phase = Some(st.phase.clone());
        }
    }
    // A schema-1 job found by a stage-2 finder: a stage-1 owner had it
    // (S11). Written before recovery starts, so no stage-1 finder takes it.
    st.upgrade_schema();
    st.phase = Phase::Recovering;
    jobfiles::write_state(&ctl, &mut st, false)?;
    let mut fds = vec![(lock.as_raw_fd(), 3)];
    if let Some(t) = &task_lock {
        fds.push((t.as_raw_fd(), 4));
    }
    let payload = Payload {
        token,
        role_tokens: role_tokens.clone(),
        worker_env: Vec::new(),
        supervisor_fd: Some(3),
        task_fd: task_lock.as_ref().map(|_| 4),
        server: Some(server.to_string()),
        hooks: hooks.clone(),
    };
    let r = start_detached(program, layout, id, true, &payload, &fds).await;
    drop(lock);
    drop(task_lock);
    match r {
        Err(e) => tracing::warn!("job {id}: starting recovery failed: {e:#}"),
        // The intermediate exits 0 once the recovery process is forked off;
        // anything else means it never ran (AB-4231 review: a scope whose
        // program could not be executed failed here without a word).
        Ok(st) if !st.success() => tracing::warn!(
            "job {id}: starting recovery failed: the start process exited {st}; see {}",
            ctl.join(SUPERVISOR_LOG).display()
        ),
        Ok(_) => {}
    }
    Ok(st)
}

// ---------------------------------------------------------------------------
// Shared pieces.

/// The lease check's result (design: "The worker's actor and the lease
/// check").
#[derive(Debug, Clone)]
pub enum LeaseCheck {
    Pass,
    /// Only `lease_expired` events follow the claim and nobody holds the
    /// lease.
    OnlyExpired,
    Fail(String),
    /// No answer, or a refused token (AB-4852).
    NoResponse(lease::NoAnswer),
}

/// The context for a kept release's `call` that got no answer `e`: no
/// response, or a refused token (AB-4042).
fn no_answer_why(call: &str, e: &anyhow::Error) -> String {
    if is_unauthorized(e) {
        format!("{call}: the server refused the token (HTTP 401); kept")
    } else {
        format!("{call} got no response; kept")
    }
}

/// Whether a release by job `job_id` would release the job's own lease,
/// with the `get_task` response it read, when there was one.
async fn lease_check_task(
    tracker: &Tracker,
    task: &str,
    job_id: &str,
    worker_actor: &str,
    budget: Duration,
) -> (LeaseCheck, Option<Value>) {
    let v: Value = match tracker
        .call_within(
            "get_task",
            json!({ "task": task, "detail": "full" }),
            budget,
        )
        .await
    {
        Ok(v) => v,
        Err(e) if is_refusal(&e) => return (LeaseCheck::Fail(format!("{e:#}")), None),
        Err(e) => return (LeaseCheck::NoResponse(lease::NoAnswer::of(&e)), None),
    };
    (lease_check_on(&v, job_id, worker_actor), Some(v))
}

/// The job's own `task_released` into `state`, if it is the first event
/// after the job's claim that fails the lease check: an earlier try of the
/// same release was applied and its response was lost. Returns the event's
/// `handoff_id` (None when it recorded no handoff).
fn own_release(v: &Value, job_id: &str, worker_actor: &str, state: &str) -> Option<Option<String>> {
    let claim = claim_event_id(v, job_id, worker_actor)?;
    let mut after: Vec<&Value> = v["history"]
        .as_array()?
        .iter()
        .filter(|e| e["id"].as_i64().is_some_and(|id| id > claim))
        .filter(|e| match e["kind"].as_str() {
            Some(
                "task_claimed" | "lease_renewed" | "task_released" | "task_completed"
                | "lease_expired",
            ) => true,
            Some("task_updated") => !e["data"]["state"].is_null(),
            _ => false,
        })
        .collect();
    after.sort_by_key(|e| e["id"].as_i64());
    let first = after.first()?;
    (first["kind"] == "task_released"
        && first["actor"].as_str() == Some(worker_actor)
        && first["data"]["state"].as_str() == Some(state))
    .then(|| first["data"]["handoff_id"].as_str().map(str::to_string))
}

fn claim_event_id(v: &Value, job_id: &str, worker_actor: &str) -> Option<i64> {
    v["history"].as_array()?.iter().find_map(|e| {
        (e["kind"] == "task_claimed"
            && e["actor"].as_str() == Some(worker_actor)
            && e["data"]["agent"]["session_id"].as_str() == Some(job_id))
        .then(|| e["id"].as_i64())
        .flatten()
    })
}

fn lease_check_on(v: &Value, job_id: &str, worker_actor: &str) -> LeaseCheck {
    let Some(claim) = claim_event_id(v, job_id, worker_actor) else {
        return LeaseCheck::Fail(format!(
            "condition 1: the history has no claim by {worker_actor} for job {job_id}"
        ));
    };
    let mut failing: Vec<(i64, String, String, u8)> = v["history"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let id = e["id"].as_i64()?;
            if id <= claim {
                return None;
            }
            let kind = e["kind"].as_str()?.to_string();
            let cond = match kind.as_str() {
                "task_claimed" | "lease_renewed" => 2,
                "task_released" | "task_completed" | "lease_expired" => 3,
                "task_updated" if !e["data"]["state"].is_null() => 3,
                _ => return None,
            };
            let actor = e["actor"].as_str().unwrap_or("the server").to_string();
            Some((id, kind, actor, cond))
        })
        .collect();
    failing.sort_by_key(|f| f.0);
    let holder = v["task"]["lease_holder"].as_str();
    if !failing.is_empty() {
        if holder.is_none() && failing.iter().all(|f| f.1 == "lease_expired") {
            return LeaseCheck::OnlyExpired;
        }
        let (id, kind, actor, cond) = &failing[0];
        return LeaseCheck::Fail(format!(
            "condition {cond}: event {id} ({kind} by {actor}) follows the job's claim"
        ));
    }
    if holder != Some(worker_actor) {
        return LeaseCheck::Fail(format!(
            "condition 4: the lease holder is {}, not {worker_actor}",
            holder.unwrap_or("nobody")
        ));
    }
    LeaseCheck::Pass
}

/// Where a finishing job keeps a release that got no response within its
/// budget, in its control directory. A running client or the next client
/// start completes it ([`complete_pending_release`]).
pub const PENDING_RELEASE_FILE: &str = "release.pending.json";
/// A role job's kept release. Clients 0.1.34 and earlier do not read this
/// name, so they cannot send it with the worker's own token, which the
/// server refuses, and set the handoff aside.
pub const ROLE_PENDING_RELEASE_FILE: &str = "role-release.pending.json";

/// The name of a kept release, for a job with a role or without.
pub fn pending_release_name(role: bool) -> &'static str {
    match role {
        true => ROLE_PENDING_RELEASE_FILE,
        false => PENDING_RELEASE_FILE,
    }
}

/// The kept release in `ctl` under the name it has, or
/// [`PENDING_RELEASE_FILE`] when there is none.
pub fn pending_release_in(ctl: &Path) -> PathBuf {
    let role = ctl.join(ROLE_PENDING_RELEASE_FILE);
    match role.is_file() {
        true => role,
        false => ctl.join(PENDING_RELEASE_FILE),
    }
}
/// Where a pending release goes when the server refused it, the task was
/// claimed, released, completed or moved since, or the kept file could not
/// be read, so it is not sent again.
pub const REJECTED_RELEASE_FILE: &str = "release.rejected.json";

/// A release and handoff kept for a running client or the next client start.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingRelease {
    /// The server it is for.
    pub server: String,
    /// The worker config, for its token when the job has no role.
    pub worker: String,
    pub task: String,
    /// The job id, for the lease check.
    pub job: String,
    pub worker_actor: String,
    /// The state to release into.
    pub state: String,
    pub handoff: NewHandoff,
    /// Whether `handoff` is the worker's own (it wrote `.autobahn-handoff.md`
    /// and succeeded). When the release is completed, the job's pending
    /// attempt gets the recorded handoff's id (see
    /// [`complete_pending_release`]). False for a generated or fallback
    /// handoff and for a file written before the field existed.
    #[serde(default)]
    pub workers_handoff: bool,
    /// Whether the job had no error other than this release. When the
    /// release is completed, the job's pending attempt gets the outcome
    /// `succeeded` and no error. False for a fallback release and for a file
    /// written before the field existed.
    #[serde(default)]
    pub worker_succeeded: bool,
}

impl PendingRelease {
    /// Whether completing this release rewrites the job's pending attempt,
    /// so the attempt must not be uploaded before it is completed.
    pub fn updates_attempt(&self) -> bool {
        self.workers_handoff || self.worker_succeeded
    }
}

/// Complete the release kept in `ctl`'s [`PENDING_RELEASE_FILE`], under the
/// same lease check a supervisor uses: release with the handoff if the job
/// still holds the lease, write the handoff alone if the lease expired and
/// nobody has claimed the task since, and give up if someone has. A call
/// that gets no response leaves the file for a later start. The caller
/// holds the job's supervisor lock. Returns what was done.
pub async fn complete_pending_release(
    tracker: &Tracker,
    ctl: &Path,
    p: &PendingRelease,
) -> Result<String> {
    let file = pending_release_in(ctl);
    let set_aside = |why: String| -> anyhow::Error {
        let _ = std::fs::rename(&file, ctl.join(REJECTED_RELEASE_FILE));
        anyhow!("{why}; moved to {REJECTED_RELEASE_FILE}")
    };
    let (check, task) = lease_check_task(
        tracker,
        &p.task,
        &p.job,
        &p.worker_actor,
        tracker.policy().budget,
    )
    .await;
    // The handoff id, when the call's response carries it (`write_handoff`
    // does; `release_task` returns the task).
    let mut recorded: Option<String> = None;
    let (done, released) = match check {
        LeaseCheck::Pass => {
            let r = tracker
                .call::<Value>(
                    "release_task",
                    json!({
                        "task": p.task,
                        "state": p.state,
                        "handoff": p.handoff,
                        "job": p.job,
                    }),
                )
                .await;
            match r {
                Ok(_) => (
                    format!(
                        "released {} into {} with the job's handoff",
                        p.task, p.state
                    ),
                    true,
                ),
                Err(e) if is_refusal(&e) => {
                    return Err(set_aside(format!("the release was refused: {e:#}")));
                }
                Err(e) => {
                    let why = no_answer_why("the release", &e);
                    return Err(e.context(why));
                }
            }
        }
        LeaseCheck::OnlyExpired => {
            let mut args = serde_json::to_value(&p.handoff)?;
            args["task"] = json!(p.task);
            match tracker.call::<Value>("write_handoff", args).await {
                Ok(v) => (
                    {
                        recorded = v["id"].as_str().map(str::to_string);
                        format!(
                            "wrote the job's handoff on {} (its lease had expired)",
                            p.task
                        )
                    },
                    false,
                ),
                Err(e) if is_refusal(&e) => {
                    return Err(set_aside(format!("the handoff was refused: {e:#}")));
                }
                Err(e) => {
                    let why = no_answer_why("the handoff", &e);
                    return Err(e.context(why));
                }
            }
        }
        LeaseCheck::Fail(r) => {
            // An earlier try's `release_task` was applied and its response
            // lost (or the job's own release was kept after a lost response).
            match task
                .as_ref()
                .and_then(|v| own_release(v, &p.job, &p.worker_actor, &p.state))
            {
                Some(handoff_id) => {
                    recorded = handoff_id;
                    (
                        format!(
                            "{} was already released into {} by the job (an earlier try's \
                             response was lost)",
                            p.task, p.state
                        ),
                        true,
                    )
                }
                None => {
                    return Err(set_aside(format!(
                        "released nothing: the lease check failed: {r}"
                    )));
                }
            }
        }
        LeaseCheck::NoResponse(e) => bail!("{}; kept: {e}", e.of_call("the lease check")),
    };
    // The handoff id that a pending attempt may need, before removing
    // the file that another client could see missing.
    let id = if p.updates_attempt() && p.workers_handoff && recorded.is_none() {
        recorded_handoff_id(tracker, p).await
    } else if !p.workers_handoff {
        None
    } else {
        recorded.clone()
    };
    // Rewrite the pending attempt before removing the release file, so a
    // client that sees the release gone finds the attempt already updated.
    let mut done = done;
    if p.updates_attempt()
        && let Some(note) = update_pending_attempt(ctl, p, id.as_deref())
    {
        done = format!("{done}; {note}");
    }
    let _ = std::fs::remove_file(&file);
    if let Ok(mut st) = jobfiles::read_state(ctl) {
        if released {
            st.released = true;
        } else {
            st.handoff_written = true;
        }
        st.job
            .warnings
            .push(format!("a kept release was completed: {done}"));
        let _ = jobfiles::write_state(ctl, &mut st, true);
    }
    Ok(done)
}

/// The id of the handoff a kept release just recorded: the task's newest
/// handoff, if its body and commit are the kept ones. `release_task` returns
/// the task, not the handoff, so `finish` looks it up the same way.
async fn recorded_handoff_id(tracker: &Tracker, p: &PendingRelease) -> Option<String> {
    let v: Value = tracker
        .call("list_handoffs", json!({ "task": p.task, "limit": 1 }))
        .await
        .ok()?;
    let latest: Vec<Handoff> = serde_json::from_value(v["items"].clone()).ok()?;
    kept_handoff_id(latest.into_iter().next()?, &p.handoff)
}

/// `newest`'s id if it is the `kept` handoff (same body and commit). Another
/// actor may have written a handoff after the release.
fn kept_handoff_id(newest: Handoff, kept: &NewHandoff) -> Option<String> {
    let commit = |c: &Option<CodeRef>| c.as_ref().map(|c| c.commit.clone());
    (newest.body == kept.body && commit(&newest.code) == commit(&kept.code)).then_some(newest.id)
}

/// Rewrite the job's pending attempt (`ctl`'s [`PENDING_ATTEMPT_FILE`]) after
/// the kept release `p` was made, to what the job would have uploaded had
/// the release been made in the job: the outcome `succeeded` with no error
/// when the release was the job's only failure (`p.worker_succeeded`), and
/// the recorded handoff's id when it is the worker's own
/// (`p.workers_handoff`; `id` is None when it could not be found). Returns a
/// note, or None when there is no pending attempt (it was uploaded in the
/// job).
fn update_pending_attempt(ctl: &Path, p: &PendingRelease, id: Option<&str>) -> Option<String> {
    let path = dispatch::pending_attempt_in(ctl);
    let bytes = std::fs::read(&path).ok()?;
    let (server, mut attempt) = match dispatch::parse_pending(&bytes) {
        Ok(x) => x,
        Err(e) => return Some(format!("the pending attempt could not be read: {e:#}")),
    };
    let mut notes = Vec::new();
    if p.worker_succeeded {
        attempt.outcome = AttemptOutcome::Succeeded;
        attempt.error = None;
        notes.push("the outcome succeeded".to_string());
    }
    if p.workers_handoff {
        match id {
            Some(id) => {
                attempt.handoff_id = Some(id.to_string());
                notes.push(format!("handoff {id}"));
            }
            None => notes.push("no handoff_id (the recorded handoff was not found)".into()),
        }
    }
    match dispatch::write_pending(&path, &server, &attempt) {
        Ok(()) => Some(format!(
            "the pending attempt now records {}",
            notes.join(" and ")
        )),
        Err(e) => Some(format!("the pending attempt could not be updated: {e:#}")),
    }
}

/// A task state to release into from a recorded prior state.
fn release_state(prior: &str) -> &str {
    match prior {
        "backlog" | "ready" | "review" | "blocked" => prior,
        _ => "ready",
    }
}

/// The state a job's task is released into when its worker started and the
/// job did not succeed (a failed, timed-out or canceled worker, the signal
/// stop path, and recovery of a lost job): `review` or `blocked` if the task
/// was dispatched from that state, else `ready`. The server's lease sweeper
/// sends an expired lease to the same state.
fn lost_state(prior: &str) -> &str {
    match prior {
        "review" | "blocked" => prior,
        _ => "ready",
    }
}

/// The result of `git ls-remote` after a push error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushCheck {
    Made,
    NotMade,
    Failed,
}

impl PushCheck {
    fn as_str(self) -> &'static str {
        match self {
            PushCheck::Made => "made",
            PushCheck::NotMade => "not_made",
            PushCheck::Failed => "failed",
        }
    }
}

/// Whether `<remote>/<remote_branch>` is at `commit`, retried after each of
/// `delays` while `ls-remote` fails. A `no_push` job pushed nothing, so no
/// git runs and the answer is `NotMade`. `ls-remote` runs outside the
/// job's sandbox ([`crate::git::NETWORK_COMMANDS`]), so it never runs in a
/// job's own clone, whose config the worker may write: with `bundle` it
/// runs in the supervisor's own repository, else, for a sandboxed job, in
/// the shared repository, as gc's check does. For an unsandboxed job it
/// runs in the checked tree ([`crate::git::open_job_tree_of`]), so it
/// reads the remote of the job's tree and not of a repository its `.git`
/// names (AB-4850).
async fn check_pushed(
    sup: &Sup,
    bundle: Option<&BundlePush>,
    target: &PushTarget,
    commit: &str,
) -> PushCheck {
    if sup.spec.no_push {
        return PushCheck::NotMade;
    }
    let delays = sup.spec.retry_delays();
    let opened = match bundle {
        Some(b) => b.repo().await,
        None if sup.profile().is_some() => Repo::open(&sup.spec.repo_root).await,
        None => crate::git::open_job_tree_of(sup.worktree(), &sup.spec.repo_root, None)
            .await
            .map(|r| r.with_hooks_path(sup.hooks_dir())),
    };
    let Ok(repo) = opened else {
        return PushCheck::Failed;
    };
    let refname = format!("refs/heads/{}", target.remote_branch);
    let mut tries = 0;
    loop {
        match repo
            .git(&["ls-remote", "--", &target.remote, &refname])
            .await
        {
            Ok(out) => {
                let at = out.split_whitespace().next().unwrap_or("");
                return if at == commit {
                    PushCheck::Made
                } else {
                    PushCheck::NotMade
                };
            }
            Err(e) => {
                let Some(d) = delays.get(tries) else {
                    tracing::warn!("ls-remote failed: {e:#}");
                    return PushCheck::Failed;
                };
                tokio::time::sleep(*d).await;
                tries += 1;
            }
        }
    }
}

/// Remove a job's worktree, its branch, its branch config and its record,
/// skipping parts that do not exist (`dispatch.rs`'s failed-start
/// cleanup).
async fn failed_start_cleanup(repo_root: &Path, worktree: &Path, branch: &str) -> Result<()> {
    if branch.is_empty() {
        return Ok(());
    }
    let repo = Repo::open(repo_root).await?;
    // A sandboxed job's clone holds its branch and config; the shared
    // repository has neither (AB-87).
    if dispatch::is_own_clone(worktree) {
        return dispatch::remove_worktree_parts(&repo, worktree, "").await;
    }
    // `git worktree add -b` makes the branch and the worktree together. With
    // no worktree, a branch of that name is not the job's: a queued job's
    // start fails when someone created the branch after dispatch chose the
    // name, and that branch, its config and its record must stay (the
    // record may be another job's: two tasks whose handoffs name the same
    // branch get the same name). With no such branch, a record is the one
    // `add_job_worktree` wrote before its `worktree add` failed.
    if !dispatch::worktree_present(&repo, worktree).await {
        if !branch_exists(&repo, branch).await? {
            shared_state::forget_job_branch(&repo, branch).await;
        }
        return Ok(());
    }
    let cleanup = dispatch::remove_worktree_parts(&repo, worktree, branch).await;
    for key in ["remote", "merge"] {
        let _ = repo
            .git(&["config", "--unset", &format!("branch.{branch}.{key}")])
            .await;
    }
    dispatch::forget_if_no_entries(&repo, branch).await;
    cleanup
}

/// What a supervisor or recovery process shares across its steps.
struct Sup {
    id: String,
    layout: Layout,
    ctl: PathBuf,
    spec: Spec,
    /// The worker's own token and the roles' tokens, for the recovery of
    /// another job of this worker (`Payload`).
    token: Option<String>,
    role_tokens: BTreeMap<String, String>,
    tracker: Option<Arc<Tracker>>,
    hooks: Hooks,
    state: Arc<Mutex<State>>,
    _lock: Option<File>,
    task_lock: Option<File>,
    slot_lock: Option<File>,
    agent: AgentInfo,
    program: PathBuf,
    /// Set when a watched file in the git directory is a FIFO or device:
    /// no git command runs for the rest of the job (AB-131).
    git_blocked: std::sync::atomic::AtomicBool,
    /// When the job's lease is thought to expire: `LEASE_MINUTES` after the
    /// supervisor started, which is later than the real expiry by the time
    /// between the claim and the supervisor's start, then the expiry the
    /// server returns for each renewal.
    lease_until: Arc<Mutex<tokio::time::Instant>>,
    /// The text of the last `state.json` write error, while writes keep
    /// failing; see [`WriteLog`].
    write_failing: Mutex<WriteLog>,
    /// Whether this process is a recovery: its points are written to
    /// `recovering_from`, with `phase` staying `recovering` (S8).
    recovery: bool,
    /// The gateway token the worker was given (`AUTOBAHN_GATEWAY_TOKEN` in
    /// the payload's `worker_env`), for the job-end call. A recovery has
    /// none and reads `[gateway].token_file` from the spec.
    gateway_token: Option<String>,
}

/// What `Sup::save` logs about a `state.json` write: the first failure, a
/// failure whose text differs from the previous one, and the first success
/// after a failure. A write that fails the same way again logs nothing, since
/// the poll loop retries once a second.
#[derive(Default)]
struct WriteLog {
    last_error: Option<String>,
}

enum WriteNote {
    Failed(String),
    Recovered,
}

impl WriteLog {
    fn note(&mut self, r: Result<(), String>) -> Option<WriteNote> {
        match r {
            Ok(()) => self.last_error.take().map(|_| WriteNote::Recovered),
            Err(e) => {
                if self.last_error.as_deref() == Some(e.as_str()) {
                    return None;
                }
                self.last_error = Some(e.clone());
                Some(WriteNote::Failed(e))
            }
        }
    }
}

/// The end of [`Sup::token_advice`] for a token taken from a variable: the
/// installed service reads its variables from `<state_dir>/service/env`,
/// which `service install` writes and which replaces the inherited value
/// (AB-4852).
///
/// `service install` rewrites the whole env file and the unit from the shell
/// it runs in and its arguments, so a run without the earlier options, or in
/// a shell without every token, drops what the earlier run wrote.
const SERVICE_ADVICE: &str = " (for the installed service, run `autobahn-client service \
                              install` again with the same options, in a shell that has every \
                              token, then the commands it prints)";

impl Sup {
    /// The watched git file (`info/attributes`, `info/exclude`) in the
    /// worktree's common directory that would block git, if any. Sets
    /// `git_blocked`. Run before a git command on a path where the worker may
    /// have planted a FIFO (stop path, recovery).
    fn check_git_blocked(&self) -> Option<String> {
        let b = gc::blocked_git_in(self.worktree());
        self.git_blocked
            .store(b.is_some(), std::sync::atomic::Ordering::Relaxed);
        b
    }

    /// The job's pending attempt, under the name for its role or none.
    fn pending_attempt(&self) -> PathBuf {
        self.ctl
            .join(dispatch::pending_attempt_name(self.st().role.is_some()))
    }

    /// Where the token this process acts with is corrected, for a message
    /// on a refused token (HTTP 401). Names a variable, never a value
    /// (AB-4042). A variable's value reaches the installed service from the
    /// env file `service install` writes, which replaces the inherited one,
    /// so the advice says to run it again (AB-4852). Dispatch keeps
    /// `token_env` in the spec only for a worker without an inline `token`,
    /// which is the one used then.
    fn token_advice(&self) -> String {
        let worker = &self.spec.worker;
        match (&self.st().role, &self.spec.worker_config.token_env) {
            // The supervisor token is minted again with the role's token on
            // a 401, so a 401 left means the role's token is refused.
            (Some(role), _) => format!(
                "correct the variable that [roles.{role}].token_env names in client.toml, \
                 and restart the client{SERVICE_ADVICE}"
            ),
            (None, Some(var)) => format!(
                "correct the variable {var} that client.toml names for worker {worker}, and \
                 restart the client{SERVICE_ADVICE}"
            ),
            (None, None) => format!("correct the token client.toml gives worker {worker}"),
        }
    }

    fn st(&self) -> State {
        self.state
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    fn save(&self, f: impl FnOnce(&mut State)) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut st);
        let done = st.phase == Phase::Done;
        let r = jobfiles::write_state(&self.ctl, &mut st, done);
        let note = self
            .write_failing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .note(r.as_ref().map(|_| ()).map_err(|e| format!("{e:#}")));
        match note {
            Some(WriteNote::Failed(e)) => {
                tracing::error!("job {}: writing state.json: {e}", self.id)
            }
            Some(WriteNote::Recovered) => {
                tracing::info!("job {}: writing state.json works again", self.id)
            }
            None => {}
        }
        r
    }

    fn exit_point(&self, name: &str) {
        // Fires once per job: a recovery started with the same hooks must
        // get past the point the supervisor died at.
        if cfg!(debug_assertions)
            && self.hooks.exit_after.as_deref() == Some(name)
            && std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(self.ctl.join(format!("hook-exited-{name}")))
                .is_ok()
        {
            tracing::warn!("test hook: exit at {name}");
            // SAFETY: kill has no memory-safety preconditions.
            unsafe {
                libc::kill(libc::getpid(), libc::SIGKILL);
            }
        }
    }

    /// The pause point `name`, if a test set one. Errors when a test set
    /// one and never released it ([`crate::faults::HOOK_DEADLINE`]); the
    /// message names the job and its phase, so an unreleased pause is
    /// recorded instead of hanging.
    async fn pause_point(&self, name: &str) -> Result<()> {
        if !cfg!(debug_assertions) {
            return Ok(());
        }
        if let Some((point, path)) = &self.hooks.pause
            && point == name
        {
            let st = self.st();
            let from = st.recovering_from.as_ref().unwrap_or(&st.phase);
            crate::dispatch::pause_at(path, &format!("job {} in phase {from}", self.id)).await?;
        }
        Ok(())
    }

    fn worktree(&self) -> &Path {
        &self.spec.worktree
    }

    /// The job's sandbox, for a sandboxed job: its git in the job's tree
    /// runs under it ([`crate::git::Repo::for_job`]).
    fn profile(&self) -> Option<&crate::sandbox::SandboxSpec> {
        self.spec.sandbox.as_ref()
    }

    /// Where the job's bundle push reads and writes, when its work is
    /// pushed through a bundle and the supervisor's own repository
    /// ([`crate::push_repo`]): a sandboxed job on Linux, whose worker can
    /// write its clone's config and hooks (Landlock cannot re-deny them), or
    /// a test's job with [`Hooks::bundle_push`]. macOS pushes from the
    /// clone, whose config and hooks the profile write-denies.
    fn bundle_push(&self) -> Option<BundlePush> {
        let sandboxed = cfg!(target_os = "linux") && self.spec.sandbox.is_some();
        let test = cfg!(debug_assertions) && self.hooks.bundle_push;
        if self.spec.no_push || !(sandboxed || test) {
            return None;
        }
        let mut b = BundlePush::new(&self.spec.job_dir, &self.ctl, &self.spec.repo_root);
        if cfg!(debug_assertions) {
            b.tamper = self.hooks.bundle_tamper.clone();
        }
        Some(b)
    }

    fn hooks_dir(&self) -> PathBuf {
        self.spec.job_dir.join(shared_state::HOOKS_DIR)
    }

    fn log(&self) -> PathBuf {
        self.spec.job_dir.join("worker.log")
    }

    fn stdout_file(&self) -> Option<PathBuf> {
        self.spec.worker_config.trajectory_stdout.then(|| {
            self.spec
                .job_dir
                .join(TRAJECTORY_DIR)
                .join(TRAJECTORY_STDOUT_FILE)
        })
    }

    fn fallback_kind(&self) -> dispatch::FallbackKind {
        if dispatch::is_antigravity_worker(
            &self.spec.worker_config.agent,
            self.spec.worker_config.trajectory_format.as_deref(),
        ) {
            dispatch::FallbackKind::Antigravity
        } else {
            dispatch::FallbackKind::Standard
        }
    }

    fn handoff_body(
        &self,
        written: Option<&str>,
        error: Option<&str>,
        written_note: Option<&str>,
        exit_code: Option<i32>,
    ) -> String {
        handoff_body(
            written,
            &self.log(),
            self.stdout_file().as_deref(),
            error,
            written_note,
            self.fallback_kind(),
            exit_code,
        )
    }

    fn machine(&self) -> &str {
        self.spec.machine.as_deref().unwrap_or("this machine")
    }

    /// `cancel_job` asked for the job's end, or `dispatch` gave up waiting
    /// for its start.
    fn cancel_requested(&self) -> bool {
        self.ctl.join(CANCEL_FILE).exists() || self.ctl.join(START_TIMEOUT_FILE).exists()
    }

    /// The outcome of a job canceled before its worker ran: only a
    /// `cancel_job` is `canceled`. After `dispatch`'s start-timeout cancel
    /// the job's group slot may be dispatched again.
    fn canceled_outcome(&self) -> JobOutcome {
        if self.ctl.join(CANCEL_FILE).exists() {
            JobOutcome::Canceled
        } else {
            JobOutcome::NotStarted
        }
    }

    /// Whether the job was dispatched with the experiment prompt template.
    /// Only such a job can park its task (`crate::experiment::success_state`).
    fn is_experiment(&self) -> bool {
        self.spec.prompt_template == crate::dispatch::EXPERIMENT_PROMPT_TEMPLATE_NAME
    }

    /// S2's context for this job, or None without a token.
    fn secure(&self) -> Option<lease::Secure> {
        let tracker = self.tracker.clone()?;
        let st = self.st();
        Some(lease::Secure {
            tracker,
            task: self.spec.task.clone(),
            who: lease::Who::of(&self.id, &st),
            agent: self.agent.clone(),
            ctl: self.ctl.clone(),
            state: self.state.clone(),
            group: st.group_job(),
            clock_offset_ms: self
                .hooks
                .clock_offset_ms
                .filter(|_| cfg!(debug_assertions))
                .unwrap_or(0),
            pause_after_reclaim: match &self.hooks.pause {
                Some((p, path)) if p == "after_reclaim" && cfg!(debug_assertions) => {
                    Some(path.clone())
                }
                _ => None,
            },
        })
    }

    /// Write a resume point: `phase` for a supervisor, `recovering_from`
    /// for a recovery (S8), in the same write as `f`.
    fn save_point(&self, point: Phase, f: impl FnOnce(&mut State)) -> Result<()> {
        let recovery = self.recovery;
        self.save(|s| {
            if recovery {
                s.recovering_from = Some(point);
            } else {
                s.phase = point;
            }
            f(s)
        })
    }

    /// Release the task into `state` under S2, with the job's note (S1)
    /// followed by `note`. Returns whether it was released and what
    /// happened, for the job's error or warnings.
    async fn release_checked(
        &self,
        state: &str,
        note: Option<String>,
        with: With<'_>,
    ) -> (bool, String) {
        let (r, what) = self.release_checked_r(state, note, with).await;
        (r == Rel::Released, what)
    }

    /// [`Self::release_checked`], telling a release that got no response
    /// apart from one that was refused or not tried.
    async fn release_checked_r(
        &self,
        state: &str,
        note: Option<String>,
        with: With<'_>,
    ) -> (Rel, String) {
        let Some(secure) = self.secure() else {
            return (Rel::No, "no token, so nothing was released".into());
        };
        if let Some(l) = &self.st().lease_lost {
            return (
                Rel::No,
                format!("released nothing: the lease was lost: {}", l.describe()),
            );
        }
        match secure
            .run(&format!("job {} releasing", self.id), true)
            .await
        {
            lease::Secured::Go => {}
            lease::Secured::Released { .. } => {
                let _ = self.save(|s| s.released = true);
                return (
                    Rel::Released,
                    "the job's release was already applied (an earlier try's response was lost)"
                        .into(),
                );
            }
            lease::Secured::Lost(l) => {
                return (
                    Rel::No,
                    format!("released nothing: the lease was lost: {}", l.describe()),
                );
            }
            lease::Secured::NoResponse(e) => {
                return (
                    Rel::NoResponse {
                        token_refused: e.token_refused,
                    },
                    format!(
                        "released nothing: the server {} before the release: {e}",
                        if e.token_refused {
                            "refused the token"
                        } else {
                            "did not respond"
                        }
                    ),
                );
            }
        }
        let note = match note {
            Some(n) => lease::release_note_with(&self.id, &n),
            None => lease::release_note(&self.id),
        };
        let mut args = json!({
            "task": self.spec.task,
            "state": state,
            "note": note,
            "job": self.id,
        });
        match with {
            With::Handoff(h) => args["handoff"] = json!(h),
            With::NoRun(o) => args["job_outcome"] = json!(o.as_str()),
        }
        match secure.tracker.call::<Value>("release_task", args).await {
            Ok(_) => {
                self.exit_point("after_release_call");
                let _ = self.save(|s| s.released = true);
                (Rel::Released, format!("released the task into {state}"))
            }
            Err(e) if is_refusal(&e) => (Rel::No, format!("the release failed: {e:#}")),
            Err(e) => {
                let token_refused = is_unauthorized(&e);
                let why = if token_refused {
                    "refused the token for"
                } else {
                    "did not respond to"
                };
                (
                    Rel::NoResponse { token_refused },
                    format!("released nothing: the server {why} the release: {e:#}"),
                )
            }
        }
    }

    /// The other jobs of the group that this job's trajectory mentions.
    /// `None` outside a group. The siblings' ids come from the state
    /// directory, so a server that does not answer changes nothing.
    fn sibling_refs(&self) -> Option<Vec<autobahn_types::SiblingRef>> {
        let group = self.st().group?;
        let siblings: Vec<String> = crate::groups::local_jobs(&self.layout, &group)
            .into_iter()
            .map(|(id, _)| id)
            .filter(|id| *id != self.id)
            .collect();
        crate::sibling_refs::search(
            &dispatch::trajectory_files(&self.spec.job_dir, self.stdout_file().is_some()),
            self.spec.worker_config.trajectory_format.as_deref(),
            &siblings,
            &self.spec.autobahn_mcp_servers,
        )
    }

    fn new_attempt(
        &self,
        job: &Job,
        fi: &FinishInput,
        code: Option<CodeRef>,
        handoff: Option<&Handoff>,
        diff: Option<String>,
        key: String,
    ) -> (NewAttempt, Vec<String>) {
        let worktree = self.worktree().to_path_buf();
        let job_dir = self.spec.job_dir.clone();
        let mut attempt = NewAttempt {
            task: self.spec.task.clone(),
            agent: self.agent.clone(),
            worker: Some(self.spec.worker.clone()),
            outcome: if job.error.is_none() {
                AttemptOutcome::Succeeded
            } else {
                AttemptOutcome::Failed
            },
            error: job.error.as_deref().map(|e| truncated(e, 4000).to_string()),
            base_commit: job.base_commit.clone(),
            code,
            handoff_id: handoff
                .filter(|_| fi.handoff_is_workers)
                .map(|h| h.id.clone()),
            duration_ms: fi.duration_ms,
            prompt: self.spec.prompt.clone(),
            prompt_sources: self.spec.prompt_sources.clone(),
            // A spec written before the experiment template existed has
            // no name.
            prompt_template: Some(if self.spec.prompt_template.is_empty() {
                PROMPT_TEMPLATE_NAME.to_string()
            } else {
                self.spec.prompt_template.clone()
            }),
            prompt_template_version: Some(self.spec.prompt_template_version.clone()),
            trajectory: None,
            trajectory_format: self.spec.worker_config.trajectory_format.clone(),
            diff,
            usage: None,
            job_id: Some(job.id.clone()),
            served_models: None,
            agent_session_id: None,
            sibling_refs: self.sibling_refs(),
            default_branch_commit: self.st().default_branch_commit,
            delivered_memories: self.spec.delivered_memories.clone(),
            memory_arm: self.spec.memory_arm,
            memory_fetch_status: self.spec.memory_fetch_status,
            idempotency_key: Some(key),
        };
        let notes = dispatch::attach_trajectory(
            &mut attempt,
            &worktree,
            &job_dir,
            self.stdout_file().is_some(),
        );
        (attempt, notes)
    }

    async fn upload(&self, attempt: &NewAttempt, mode: UploadMode) -> Result<String> {
        let Some(tracker) = &self.tracker else {
            bail!("no token for the worker");
        };
        let on_uploaded = || self.exit_point("after_upload");
        let a = dispatch::upload_attempt_with(
            tracker,
            &self.spec.server,
            attempt,
            &self.pending_attempt(),
            &self.spec.retry_delays(),
            mode,
            &on_uploaded,
        )
        .await?;
        Ok(a.id)
    }
}

/// Load the spec and state, take the passed locks, and build the context.
fn load(layout: Layout, id: &str, payload: &Payload) -> Result<Sup> {
    let ctl = layout.ctl(id);
    let lock = adopt_fd(payload.supervisor_fd);
    let task_lock = adopt_fd(payload.task_fd);
    jobfiles::clean_stale_state_tmp(&ctl);
    let st = jobfiles::read_state(&ctl)?;
    let dispatching = st.recovering_from.as_ref().unwrap_or(&st.phase) == &Phase::Dispatching;
    let spec = match (jobfiles::read_spec(&ctl), &payload.server) {
        (Ok(s), _) => s,
        (Err(_), Some(server)) if dispatching && !ctl.join(jobfiles::SPEC_FILE).exists() => {
            jobfiles::Spec::from_dispatching_state(&st, id, server, layout.job_dir(id))
        }
        (Err(e), _) => return Err(e),
    };
    let tracker = payload
        .auth(&ctl, &st)
        .tracker(
            &spec.server,
            payload.hooks.supervisor_policy(),
            &ctl,
            &spec.task,
            id,
            payload.hooks.server_unreachable_while.clone(),
        )
        .map(Arc::new);
    // Every handoff a stage-2 job writes is tagged with the job id, so a
    // later owner finds the job's own handoffs in the history (S1).
    let agent = AgentInfo {
        agent: spec.worker_config.agent.clone(),
        model: spec.worker_config.model.clone(),
        session_id: Some(id.to_string()),
        machine: spec.machine.clone(),
    };
    Ok(Sup {
        id: id.to_string(),
        layout,
        ctl,
        spec,
        token: payload.token.clone(),
        role_tokens: payload.role_tokens.clone(),
        tracker,
        hooks: if cfg!(debug_assertions) {
            payload.hooks.clone()
        } else {
            Hooks::default()
        },
        state: Arc::new(Mutex::new(st)),
        _lock: lock,
        task_lock,
        slot_lock: None,
        agent,
        program: own_program(),
        git_blocked: std::sync::atomic::AtomicBool::new(false),
        lease_until: Arc::new(Mutex::new(
            tokio::time::Instant::now() + Duration::from_secs(60 * dispatch::LEASE_MINUTES as u64),
        )),
        write_failing: Mutex::new(WriteLog::default()),
        recovery: false,
        gateway_token: payload
            .worker_env
            .iter()
            .find(|(k, _)| k == "AUTOBAHN_GATEWAY_TOKEN")
            .map(|(_, v)| v.clone()),
    })
}

/// How long before the lease is thought to expire a renewal stops being
/// retried. It covers a clock difference between this machine and the
/// server's, and the last try's own duration.
const LEASE_MARGIN: Duration = Duration::from_secs(2 * 60);

/// Retry budget of the lease check and `log_progress` a queued job makes
/// when it takes a worker slot. One try may still take up to 60 s once it
/// holds the connection (30 s to connect and 30 s for the call;
/// `try_timeout` in `tracker.rs`), after any wait for a renewal's try on it.
const QUEUE_CALL_BUDGET: Duration = Duration::from_secs(10);

/// Renews the job's lease with `log_progress` in a task of its own, so a
/// renewal retried while the server is down does not hold up the loop that
/// watches the worker and the cancel file. A renewal is retried until
/// `LEASE_MARGIN` before the lease is thought to expire; one that still
/// fails is logged and the worker keeps running. If the lease expires
/// before the server is back, the lease check when the job finishes
/// decides what is released (docs/design.md, "Retrying server calls").
struct Renewer {
    tracker: Option<Arc<Tracker>>,
    task: String,
    job: String,
    lease_until: Arc<Mutex<tokio::time::Instant>>,
    inflight: Option<tokio::task::JoinHandle<()>>,
    /// S2, run when a renewal shows the lease lost (S4).
    secure: Option<lease::Secure>,
}

impl Renewer {
    fn new(sup: &Sup) -> Self {
        Self {
            tracker: sup.tracker.clone(),
            task: sup.spec.task.clone(),
            job: sup.id.clone(),
            lease_until: sup.lease_until.clone(),
            inflight: None,
            secure: sup.secure(),
        }
    }

    /// Start a renewal with `note`, unless the last one is still retrying.
    /// After the job's lease is lost it renews nothing: a renewal by the
    /// worker's actor would extend another session's lease (S3).
    fn renew(&mut self, note: String) {
        let Some(tracker) = self.tracker.clone() else {
            return;
        };
        if let Some(sec) = &self.secure
            && sec
                .state
                .lock()
                .map(|s| s.lease_lost.is_some())
                .unwrap_or(false)
        {
            return;
        }
        if self.inflight.as_ref().is_some_and(|h| !h.is_finished()) {
            tracing::warn!(
                "job {}: the last lease renewal is still being retried; not starting another",
                self.job
            );
            return;
        }
        let (task, job, lease_until) = (
            self.task.clone(),
            self.job.clone(),
            self.lease_until.clone(),
        );
        let secure = self.secure.clone();
        self.inflight = Some(tokio::spawn(async move {
            let until = *lease_until.lock().unwrap_or_else(|e| e.into_inner());
            let budget = until
                .saturating_duration_since(tokio::time::Instant::now())
                .saturating_sub(LEASE_MARGIN);
            let r: anyhow::Result<Value> = tracker
                .call_within(
                    "log_progress",
                    json!({ "task": task, "note": note }),
                    budget,
                )
                .await;
            // S4: a renewal whose response names another holder or job, or
            // that the server refuses because the lease ended or is another
            // session's, runs S2 at once: an `Own` lease is re-claimed, a
            // touched one is lost.
            let lost = match &r {
                Ok(t) => {
                    if let Some(left) = lease_left(t, jobfiles::now_ms()) {
                        *lease_until.lock().unwrap_or_else(|e| e.into_inner()) =
                            tokio::time::Instant::now() + left;
                    }
                    secure.as_ref().is_some_and(|s| !lease::holds(t, &s.who))
                }
                Err(e) => {
                    let expired = lease::is_lease_refusal(e);
                    if !expired {
                        tracing::warn!(
                            "job {job}: lease renewal failed; the worker keeps running, and the \
                             lease is secured again before the push: {e:#}"
                        );
                    }
                    expired
                }
            };
            if lost && let Some(sec) = secure {
                match sec.run(&note, false).await {
                    lease::Secured::Go => {
                        tracing::info!("job {job}: the lease was lost and is the job's again");
                        *lease_until.lock().unwrap_or_else(|e| e.into_inner()) =
                            tokio::time::Instant::now()
                                + Duration::from_secs(60 * dispatch::LEASE_MINUTES as u64);
                    }
                    lease::Secured::Lost(l) => tracing::warn!(
                        "job {job}: the lease was lost ({}); the worker keeps running and its \
                         output goes to the side branch",
                        l.describe()
                    ),
                    lease::Secured::Released { .. } => {}
                    lease::Secured::NoResponse(e) => tracing::warn!(
                        "job {job}: {}; the worker keeps running: {e}",
                        e.of_call("securing the lease")
                    ),
                }
            }
        }));
    }
}

/// How long the lease in task `t` (a `log_progress` result) has left at
/// `now_ms`, from its `lease_expires_at`, which the server writes as RFC 3339
/// (`2026-12-03T15:19:00Z`). Zero if it has passed; `None` if the field is
/// missing or does not parse.
fn lease_left(t: &Value, now_ms: u64) -> Option<Duration> {
    let expires = chrono::DateTime::parse_from_rfc3339(t["lease_expires_at"].as_str()?).ok()?;
    let expires = u64::try_from(expires.timestamp_millis()).ok()?;
    Some(Duration::from_millis(expires.saturating_sub(now_ms)))
}

impl Drop for Renewer {
    fn drop(&mut self) {
        if let Some(h) = self.inflight.take() {
            h.abort();
        }
    }
}

fn me(kind: &str) -> Owner {
    let pid = std::process::id() as i32;
    Owner {
        kind: kind.to_string(),
        pid,
        start: match procs::start_time(pid) {
            ProcRead::Found(s) => Some(s),
            _ => None,
        },
    }
}

// ---------------------------------------------------------------------------
// Signals.

const MODE_RACE: u8 = 0;
const MODE_RECORD: u8 = 1;
const MODE_IGNORE: u8 = 2;

struct Signals {
    rx: watch::Receiver<Option<&'static str>>,
    mode: Arc<AtomicU8>,
    /// The phase a signal arrived in while only recording.
    seen_in: Arc<Mutex<Option<String>>>,
}

impl Signals {
    /// Install the handlers. In race mode a signal only wakes the stage
    /// race; in record mode it writes `stopped_by`; in ignore mode nothing.
    fn install(state: Arc<Mutex<State>>, ctl: PathBuf) -> Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        let mut int = signal(SignalKind::interrupt())?;
        let mut hup = signal(SignalKind::hangup())?;
        // After tokio's handlers exist: this one records the sender and calls them.
        procs::install_sender_capture()?;
        let (tx, rx) = watch::channel(None);
        let mode = Arc::new(AtomicU8::new(MODE_RACE));
        let seen_in = Arc::new(Mutex::new(None));
        let (m, seen) = (mode.clone(), seen_in.clone());
        tokio::spawn(async move {
            loop {
                let name = tokio::select! {
                    _ = term.recv() => "SIGTERM",
                    _ = int.recv() => "SIGINT",
                    _ = hup.recv() => "SIGHUP",
                };
                if tx.borrow().is_none() {
                    tx.send_replace(Some(name));
                }
                if m.load(Ordering::SeqCst) == MODE_RECORD {
                    record_signal(&state, &ctl, &seen, name);
                }
            }
        });
        Ok(Self { rx, mode, seen_in })
    }

    /// The sender of `name`, with its executable path resolved here, outside
    /// the handler. SIGHUP's sender is not captured.
    fn sender(name: &str) -> Option<procs::SignalSender> {
        match name {
            "SIGTERM" => procs::SIGTERM_SENDER.get(),
            "SIGINT" => procs::SIGINT_SENDER.get(),
            _ => None,
        }
    }

    /// Switch to record mode; a signal that already arrived is recorded.
    fn record_only(&self, state: &Arc<Mutex<State>>, ctl: &Path) {
        self.mode.store(MODE_RECORD, Ordering::SeqCst);
        if let Some(name) = *self.rx.borrow() {
            record_signal(state, ctl, &self.seen_in, name);
        }
    }

    fn ignore(&self) {
        self.mode.store(MODE_IGNORE, Ordering::SeqCst);
    }

    /// Run `f`, unless a signal arrives first.
    async fn race<T>(
        &mut self,
        f: impl Future<Output = T>,
    ) -> std::result::Result<T, &'static str> {
        let rx = &mut self.rx;
        let wait = async {
            loop {
                if let Some(s) = *rx.borrow_and_update() {
                    return s;
                }
                if rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        };
        tokio::select! {
            biased;
            v = f => Ok(v),
            s = wait => Err(s),
        }
    }
}

fn record_signal(
    state: &Arc<Mutex<State>>,
    ctl: &Path,
    seen: &Arc<Mutex<Option<String>>>,
    name: &str,
) {
    // Resolved before the lock: it reads /proc or calls proc_pidpath.
    let sender = Signals::sender(name);
    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    if st.stopped_by.is_some() {
        return;
    }
    st.stopped_by = Some(name.to_string());
    st.stopped_by_sender = sender;
    if let Ok(mut s) = seen.lock() {
        *s = Some(st.phase.to_string());
    }
    let _ = jobfiles::write_state(ctl, &mut st, false);
}

// ---------------------------------------------------------------------------
// The supervisor.

/// The gate process and its pipes, owned outside the stage futures so the
/// stop path can use them after a stage was dropped.
#[derive(Default)]
struct Gate {
    child: Option<tokio::process::Child>,
    pgid: Option<u32>,
    gate_w: Option<OwnedFd>,
    status: StatusPipe,
    spawned_at: Option<tokio::time::Instant>,
}

/// The status pipe's read end and the buffer every read writes into.
#[derive(Default)]
struct StatusPipe {
    read_end: Option<OwnedFd>,
    buf: Arc<Mutex<Vec<u8>>>,
    done: Option<tokio::sync::oneshot::Receiver<()>>,
    finished: bool,
}

impl StatusPipe {
    /// Start reading to end of file, on a thread that writes each read
    /// straight into the buffer.
    fn start(&mut self) {
        let Some(fd) = self.read_end.take() else {
            return;
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.done = Some(rx);
        let buf = self.buf.clone();
        std::thread::spawn(move || {
            let mut f = File::from(fd);
            let mut b = [0u8; 64];
            loop {
                match f.read(&mut b) {
                    Ok(0) => break,
                    Ok(n) => buf
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .extend_from_slice(&b[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = tx.send(());
        });
    }

    /// Wait until the read reached end of file. The receiver stays in
    /// `self` until it completes, so a wait dropped by the signal race
    /// leaves the stop path's wait something to await.
    async fn wait(&mut self) {
        self.start();
        if let Some(rx) = self.done.as_mut() {
            let _ = rx.await;
            self.done = None;
            self.finished = true;
        }
    }

    fn errno(&self) -> Option<i32> {
        let b = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        if b.is_empty() {
            return None;
        }
        if b.len() >= 4 {
            Some(i32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
        } else {
            Some(libc::EIO)
        }
    }
}

/// How the worker's loop ended.
struct LoopResult {
    worker_end: End,
    exit_code: Option<i32>,
    error: Option<String>,
    duration: Duration,
    /// Set when the worker was stopped after its final result: the note
    /// put at the top of the handoff the job records.
    stop_note: Option<String>,
}

enum Stage {
    Queue,
    Start,
    Worker,
}

/// What a stage returns when no signal won.
enum Next<T> {
    Go(T),
    /// The job ended inside the stage (`done` is written).
    Ended,
}

/// What the start stage prepared, kept for the later steps.
#[derive(Default)]
struct Prepared {
    push_target: Option<PushTarget>,
    base_commit: Option<String>,
    shared_before: Option<Snapshot>,
}

async fn supervise_main(layout: Layout, id: String, payload: Payload) -> Result<()> {
    let mut sup = load(layout, &id, &payload)?;
    let mut sig = Signals::install(sup.state.clone(), sup.ctl.clone())?;
    let max_jobs = sup.spec.worker_config.max_jobs;
    let mut prep = Prepared::default();
    let mut gate = Gate::default();

    // A job of a worker with `max_jobs` waits for a slot; any job under a
    // `[host]` admission gate (AB-4231) waits for the gate too. Both wait
    // in `queued`.
    if max_jobs.is_some() || sup.spec.host.gates() {
        let ticket = take_ticket(&sup.layout, &sup.spec.worker)?;
        sup.save(|s| {
            s.owner = Some(me("supervisor"));
            s.queue_ticket = Some(ticket);
            s.phase = Phase::Queued;
            s.job.phase = Some("queued".into());
        })?;
        match sig
            .race(queue_stage(&mut sup, max_jobs.map(|m| m.max(1))))
            .await
        {
            Err(name) => return stop(&mut sup, &sig, Stage::Queue, name, &mut gate, &prep).await,
            Ok(Err(e)) => return Err(e),
            Ok(Ok(Next::Ended)) => return Ok(()),
            Ok(Ok(Next::Go(()))) => {}
        }
    } else {
        sup.save(|s| {
            s.owner = Some(me("supervisor"));
            s.phase = Phase::Starting;
        })?;
    }

    match sig
        .race(start_stage(
            &mut sup,
            &payload.worker_env,
            &mut prep,
            &mut gate,
        ))
        .await
    {
        Err(name) => return stop(&mut sup, &sig, Stage::Start, name, &mut gate, &prep).await,
        Ok(Err(e)) => return Err(e),
        Ok(Ok(Next::Ended)) => return Ok(()),
        Ok(Ok(Next::Go(()))) => {}
    }
    let lr = match sig.race(worker_stage(&mut sup, &mut gate, &prep)).await {
        Err(name) => return stop(&mut sup, &sig, Stage::Worker, name, &mut gate, &prep).await,
        Ok(Err(e)) => return Err(e),
        Ok(Ok(Next::Ended)) => return Ok(()),
        Ok(Ok(Next::Go(lr))) => lr,
    };
    sig.record_only(&sup.state, &sup.ctl);
    after_worker(&mut sup, &sig, lr, &prep).await
}

/// The next queue ticket for `worker`, read and incremented under the
/// file's `flock`.
fn take_ticket(layout: &Layout, worker: &str) -> Result<u64> {
    let p = layout.queue_seq(worker);
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&p)?;
    procs::lock_blocking(&f)?;
    let mut s = String::new();
    f.read_to_string(&mut s)?;
    let n: u64 = s.trim().parse().unwrap_or(0);
    use std::io::Seek;
    f.set_len(0)?;
    f.seek(std::io::SeekFrom::Start(0))?;
    write!(f, "{}", n + 1)?;
    f.sync_all()?;
    Ok(n)
}

/// The queue stage (subsection 4). `max` is the worker's `max_jobs`;
/// `None` when only the `[host]` gate (AB-4231) queued the job.
async fn queue_stage(sup: &mut Sup, max: Option<u32>) -> Result<Next<()>> {
    let worker = sup.spec.worker.clone();
    let mut renew = tokio::time::interval(sup.hooks.renew_every());
    renew.tick().await;
    let mut renewer = Renewer::new(sup);
    // What the host gate last held on, so the log gets one line per
    // change of gate, not one per second.
    let mut gate_log = GateLog::default();
    loop {
        if let Some(ms) = sup.hooks.queue_poll_offset_ms {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        // 1. Recover dead jobs of the same worker.
        for id in sup.layout.job_ids() {
            if id == sup.id {
                continue;
            }
            find_if_dead(sup, &id, |s| s.job.worker == worker).await;
        }
        // 2. The queued jobs of this worker with a live owner, by ticket.
        let mut queued: Vec<(u64, String)> = Vec::new();
        for id in sup.layout.job_ids() {
            let ctl = sup.layout.ctl(&id);
            let Ok(s) = jobfiles::read_state(&ctl) else {
                continue;
            };
            if s.job.worker != worker || s.phase != Phase::Queued {
                continue;
            }
            if matches!(procs::try_lock_existing(&ctl.join(LOCK_FILE)), Ok(None)) {
                queued.push((s.queue_ticket.unwrap_or(u64::MAX), id));
            }
        }
        queued.sort();
        let position = queued.iter().position(|(_, i)| *i == sup.id).unwrap_or(0);
        // 3. The first may try the host gate and the slots.
        if position == 0 {
            match try_admission(sup, max, &mut gate_log).await? {
                SlotTry::Took => return Ok(Next::Go(())),
                SlotTry::Ended => return Ok(Next::Ended),
                SlotTry::Wait => {}
            }
        }
        // 4. Cancel.
        if sup.cancel_requested() {
            let st = sup.st();
            let (released, what) = sup
                .release_checked(
                    release_state(&st.prior_state),
                    Some(format!("job {} canceled while queued", sup.id)),
                    With::NoRun(sup.canceled_outcome()),
                )
                .await;
            tracing::info!("job {}: canceled while queued; {what}", sup.id);
            let error = if released {
                "canceled".to_string()
            } else {
                format!("canceled; {what}")
            };
            // No worker ran; this removes scratch only.
            let gc_notes = job_end_cleanup(sup).await;
            sup.save(|s| {
                s.job.warnings.extend(gc_notes);
                finish_done(s, End::Canceled, Some(error));
            })?;
            return Ok(Next::Ended);
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = renew.tick() => renewer.renew(format!(
                "queued for worker {worker} (position {}){}",
                position + 1,
                gate_log
                    .held
                    .as_ref()
                    .map(|h| format!("; held by the host gate, {}", h.why))
                    .unwrap_or_default(),
            )),
        }
    }
}

enum SlotTry {
    Took,
    Wait,
    Ended,
}

/// What the queue stage last said about the host gate (AB-4231), so the
/// log gets a line when the gate that holds changes, not on every poll
/// while the reading moves.
#[derive(Default)]
struct GateLog {
    /// The gate that held at the last try, and its text.
    held: Option<crate::host::Hold>,
    /// Whether the job said the floor does not gate on this OS.
    warned_no_reading: bool,
    /// Whether the job said the lead count fell back to the lead records.
    warned_fallback: bool,
}

/// The host gate (AB-4231), then the worker's slots. The gate is checked
/// and the queue left under `locks/host.lock`, one per state directory
/// across every worker and the leads service, so two admissions cannot pass
/// one free slot or one reading together: the first holds the lock until
/// its phase is `starting`, which the next one's count then sees, and
/// records the admission, which starts the settle time the floor holds the
/// next one for.
async fn try_admission(sup: &mut Sup, max: Option<u32>, gate_log: &mut GateLog) -> Result<SlotTry> {
    let host_lock = if sup.spec.host.gates() {
        let Some(l) = crate::host::try_lock(&sup.layout.state_dir)? else {
            // Another queued job or a lead launch is at the gate.
            return Ok(SlotTry::Wait);
        };
        // On a thread of its own: counting the leads runs tmux, bounded
        // by `host::LEADS_COUNT_TIMEOUT`, which must not stall this
        // runtime's other tasks while it waits.
        let (host, state_dir, meminfo, tmux, id) = (
            sup.spec.host.clone(),
            sup.layout.state_dir.clone(),
            sup.hooks.meminfo(),
            sup.spec.leads_tmux(),
            sup.id.clone(),
        );
        let (reading, fallback) = tokio::task::spawn_blocking(move || {
            crate::host::Reading::now(&host, &state_dir, &meminfo, &tmux, Some(&id))
        })
        .await
        .context("reading the host gate")?;
        if let Some(why) = fallback
            && !gate_log.warned_fallback
        {
            gate_log.warned_fallback = true;
            tracing::warn!("job {}: [host] max_agent_jobs: {why}", sup.id);
        }
        if sup.spec.host.min_available_mib.is_some()
            && reading.available_mib.is_none()
            && !gate_log.warned_no_reading
        {
            gate_log.warned_no_reading = true;
            tracing::warn!(
                "job {}: [host] min_available_mib is set but {} has no MemAvailable \
                 reading on this OS; only max_agent_jobs gates",
                sup.id,
                sup.hooks.meminfo().display()
            );
        }
        if let Some(hold) = crate::host::blocked(&sup.spec.host, &reading) {
            if gate_log.held.as_ref().map(|h| h.gate) != Some(hold.gate) {
                // The state first, so whoever sees the line sees the
                // reason in `job_status` too.
                let why = hold.why.clone();
                sup.save(|s| s.host_hold = Some(why))?;
                tracing::info!(
                    "job {}: waiting in the queue, held by the host gate: {}",
                    sup.id,
                    hold.why
                );
            }
            gate_log.held = Some(hold);
            return Ok(SlotTry::Wait);
        }
        if gate_log.held.take().is_some() {
            sup.save(|s| s.host_hold = None)?;
        }
        Some(l)
    } else {
        None
    };
    let r = match max {
        Some(max) => try_slots(sup, max).await,
        // No `max_jobs`: only the host gate queued this job, and it is
        // open, so leave the queue without a slot.
        None => leave_queue(sup, None).await,
    };
    if host_lock.is_some() && matches!(r, Ok(SlotTry::Took)) {
        crate::host::record_admission(&sup.layout.state_dir);
    }
    drop(host_lock);
    r
}

async fn try_slots(sup: &mut Sup, max: u32) -> Result<SlotTry> {
    let worker = sup.spec.worker.clone();
    for n in 0..max {
        let Some(slot) = procs::try_lock(&sup.layout.slot_lock(&worker, n))? else {
            continue;
        };
        // The slot check.
        for id in sup.layout.job_ids() {
            if id == sup.id {
                continue;
            }
            let ctl = sup.layout.ctl(&id);
            let Ok(s) = jobfiles::read_state(&ctl) else {
                continue;
            };
            if s.job.worker != worker || s.slot != Some(n) || s.phase == Phase::Done {
                continue;
            }
            match procs::try_lock_existing(&ctl.join(LOCK_FILE)) {
                Ok(Some(lock)) => {
                    // Read the state again under the lock: the copy above
                    // may predate a recovery that has since written `done`.
                    let Ok(s) = jobfiles::read_state(&ctl) else {
                        continue;
                    };
                    if s.job.worker != worker || s.slot != Some(n) || s.phase == Phase::Done {
                        continue;
                    }
                    drop(slot);
                    // A job in a phase this client does not know, or written
                    // by a newer client, keeps its slot and is not recovered
                    // here (subsection 6).
                    if matches!(s.phase, Phase::Unknown(_)) || s.schema > jobfiles::SCHEMA {
                        return Ok(SlotTry::Wait);
                    }
                    let token = sup.token.clone();
                    let _ = start_recovery(
                        &sup.program,
                        &sup.layout,
                        &id,
                        lock,
                        None,
                        s,
                        token,
                        &sup.role_tokens,
                        &sup.spec.server,
                        &sup.hooks,
                    )
                    .await;
                    return Ok(SlotTry::Wait);
                }
                _ => {
                    drop(slot);
                    return Ok(SlotTry::Wait);
                }
            }
        }
        return leave_queue(sup, Some((n, slot))).await;
    }
    Ok(SlotTry::Wait)
}

/// The start of the warning a queued job has while the server refuses its
/// token (AB-4852).
const QUEUE_REFUSED: &str = "the server refused the token for the queue's lease check";

/// A lease check of a queued job that got no answer `e`. A refused token
/// (HTTP 401) adds one warning, and one log line, that names it and what to
/// do, however many checks it refuses; the job waits in the queue either
/// way, and the warning goes at the next answer ([`queue_answered`]) or when
/// the job ends ([`finish_done`]). No response changes nothing: it does not
/// say whether the token works.
///
/// The advice is not [`Sup::token_advice`] alone: this process acts with the
/// token of its start payload and never reads it again, so a corrected token
/// reaches only a new dispatch. The server does not accept a revoked token
/// again (AB-4852; AB-6298 is filed for a job that recovers by itself).
fn queue_no_answer(sup: &Sup, e: &anyhow::Error) {
    let e = lease::NoAnswer::of(e);
    if !e.token_refused
        || sup
            .st()
            .job
            .warnings
            .iter()
            .any(|w| w.starts_with(QUEUE_REFUSED))
    {
        return;
    }
    // The sentence only: the error can carry the server's URL or a
    // proxy's 401 body.
    let w = format!(
        "{QUEUE_REFUSED} (HTTP 401); this job keeps the token it was dispatched with, so \
         correcting it does not help this job: {}, then cancel this job and dispatch the task \
         again once its lease has ended; the job stays queued and starts by itself only if the \
         server accepts its token again",
        sup.token_advice()
    );
    tracing::warn!("job {}: {w} ({e})", sup.id);
    let _ = sup.save(|s| s.job.warnings.push(w));
}

/// The server answered both of a queued job's lease-check calls: a
/// refused-token warning from an earlier check goes.
fn queue_answered(sup: &Sup) -> Result<()> {
    let refused = |w: &String| w.starts_with(QUEUE_REFUSED);
    if !sup.st().job.warnings.iter().any(refused) {
        return Ok(());
    }
    tracing::info!("job {}: the server accepts the token again", sup.id);
    sup.save(|s| s.job.warnings.retain(|w| !refused(w)))
}

/// Leave the queue: the lease check, then `starting`. `slot` is the
/// per-worker slot taken, or `None` when only the host gate queued the job
/// (AB-4231), which takes no slot.
async fn leave_queue(sup: &mut Sup, slot: Option<(u32, File)>) -> Result<SlotTry> {
    let worker = sup.spec.worker.clone();
    if cfg!(debug_assertions)
        && let Some(p) = sup.hooks.leave_queue_pause.clone()
    {
        crate::faults::wait_for_release(&p, &format!("job {} leaving the queue", sup.id)).await?;
    }
    let Some(tracker) = sup.tracker.clone() else {
        drop(slot);
        sup.save(|s| {
            finish_done(
                s,
                End::Failed,
                Some("the lease was lost while queued: no token for the worker".into()),
            )
        })?;
        return Ok(SlotTry::Ended);
    };
    let st = sup.st();
    // Short budgets: the queue loop checks the cancel file only between
    // these calls. A job that gets no answer stays queued and tries
    // again on the next poll.
    let budget = QUEUE_CALL_BUDGET.min(tracker.policy().budget);
    let class = match tracker
        .call_within::<Value>(
            "get_task",
            json!({ "task": st.job.task, "detail": "full" }),
            budget,
        )
        .await
    {
        Ok(v) => Ok(lease::classify(&v, &lease::Who::of(&sup.id, &st))),
        Err(e) if is_refusal(&e) => Err(Some(format!("{e:#}"))),
        Err(e) => {
            queue_no_answer(sup, &e);
            Err(None)
        }
    };
    // The warning goes only once both calls are answered, so that a refused
    // `log_progress` after an answered `get_task` does not remove it and add
    // it again.
    let lost = match class {
        Ok(lease::Class::Own { swept: false }) => {
            match tracker
                .call_within::<Value>(
                    "log_progress",
                    json!({ "task": st.job.task, "note": format!("leaving the queue for worker {worker}") }),
                    budget,
                )
                .await
            {
                Ok(t) if lease::holds(&t, &lease::Who::of(&sup.id, &st)) => None,
                Ok(t) => Some(format!(
                    "the lease holder is {} (session {})",
                    t["lease_holder"].as_str().unwrap_or("nobody"),
                    t["lease_session_id"].as_str().unwrap_or("none")
                )),
                Err(e) if is_refusal(&e) => Some(format!("{e:#}")),
                Err(e) => {
                    queue_no_answer(sup, &e);
                    drop(slot);
                    return Ok(SlotTry::Wait);
                }
            }
        }
        Err(None) => {
            drop(slot);
            return Ok(SlotTry::Wait);
        }
        Err(Some(r)) => Some(r),
        Ok(lease::Class::Own { swept: true }) => {
            Some("the job's lease expired and was cleared".into())
        }
        Ok(c) => Some(c.lost().describe()),
    };
    if let Some(why) = lost {
        drop(slot);
        sup.save(|s| {
            finish_done(
                s,
                End::Failed,
                Some(format!("the lease was lost while queued: {why}")),
            )
        })?;
        return Ok(SlotTry::Ended);
    }
    queue_answered(sup)?;
    let n = slot.as_ref().map(|(n, _)| *n);
    sup.slot_lock = slot.map(|(_, f)| f);
    sup.save(|s| {
        s.phase = Phase::Starting;
        s.slot = n;
    })?;
    Ok(SlotTry::Took)
}

/// A dead role job that this process cannot recover: its token files are
/// gone and it has no token for `role`. The reason goes into the job's
/// warnings once. A `cancel_job` ends the job here, with nothing pushed,
/// released or uploaded: the task stays leased until its lease ends. The
/// worker's group is killed first. A live worker could otherwise go on
/// calling `log_progress`, which extends its lease and its token, while a
/// second job of its worker takes the slot that `done` frees.
async fn leave_unrecoverable(ctl: &Path, id: &str, role: &str, mut st: State) -> Result<State> {
    if ctl.join(CANCEL_FILE).exists() {
        if let Some(w) = st.worker.clone() {
            let other_boot = matches!(
                (w.start.boot_id(), procs::current_boot_id()),
                (Some(a), Some(b)) if a != b
            );
            if !other_boot {
                let jid = id.to_string();
                let r = tokio::task::spawn_blocking(move || {
                    procs::kill_worker_group(w.pid, &w.start, &jid, || {})
                })
                .await
                .unwrap_or_default();
                if !r.left.is_empty() {
                    st.job.warnings.push(format!(
                        "cancel could not read or kill processes {:?} of the worker's group",
                        r.left
                    ));
                }
            }
        }
        let error = format!(
            "canceled while no client had a token for role {role}: nothing was pushed, released \
             or uploaded, and the task stays leased until its lease ends"
        );
        tracing::warn!("job {id}: {error}");
        finish_done(&mut st, End::Canceled, Some(error));
        jobfiles::write_state(ctl, &mut st, false)?;
        return Ok(st);
    }
    let why = format!(
        "not recovered: its token files are gone and the client that found it has no token for \
         role {role}; a client with [roles.{role}].token_env set recovers it, or cancel_job ends \
         it with its task left leased"
    );
    if !st.job.warnings.contains(&why) {
        tracing::warn!("job {id}: {why}");
        st.job.warnings.push(why);
        jobfiles::write_state(ctl, &mut st, false)?;
    }
    Ok(st)
}

/// If job `id`'s owner is dead and `pred` holds for its state, start its
/// recovery with the tokens this supervisor was given.
async fn find_if_dead(sup: &Sup, id: &str, pred: impl Fn(&State) -> bool) {
    let ctl = sup.layout.ctl(id);
    let Ok(Some(lock)) = procs::try_lock_existing(&ctl.join(LOCK_FILE)) else {
        return;
    };
    let Ok(s) = jobfiles::read_state(&ctl) else {
        return;
    };
    if s.phase == Phase::Done
        || matches!(s.phase, Phase::Unknown(_))
        || s.schema > jobfiles::SCHEMA
        || !pred(&s)
    {
        return;
    }
    let _ = start_recovery(
        &sup.program,
        &sup.layout,
        id,
        lock,
        None,
        s,
        sup.token.clone(),
        &sup.role_tokens,
        &sup.spec.server,
        &sup.hooks,
    )
    .await;
}

/// Mark the state `done` with `end` and `error`.
fn finish_done(s: &mut State, end: End, error: Option<String>) {
    s.phase = Phase::Done;
    s.ended_at_ms = Some(jobfiles::now_ms());
    s.job.state = if end == End::Succeeded {
        JobState::Succeeded
    } else {
        JobState::Failed
    };
    if error.is_some() {
        s.job.error = error;
    }
    s.end = Some(end);
    s.slot = None;
    // A queued job's refused-token warning says that the job stays queued;
    // it does not, so the warning goes (AB-4852). The error of a job that
    // ends on the refusal names it.
    s.job.warnings.retain(|w| !w.starts_with(QUEUE_REFUSED));
}

async fn branch_exists(repo: &Repo, branch: &str) -> Result<bool> {
    repo.ref_exists(&format!("refs/heads/{branch}")).await
}

/// Create the job's branch and worktree and set the branch's upstream:
/// the record, then `git worktree add -b`, then the two config entries with a
/// stamp on the record before and after them.
async fn add_job_worktree(
    repo: &Repo,
    branch: &str,
    remote: &str,
    remote_branch: &str,
    wt: &str,
    base_rev: &str,
) -> Result<()> {
    // A branch made after dispatch chose the name is someone else's; stop
    // before writing a record that would cover it.
    if branch_exists(repo, branch).await? {
        bail!(
            "branch {branch} was created after dispatch chose the name; dispatch again and it \
             will pick another name"
        );
    }
    // The record is written before `worktree add -b` creates the branch.
    // Another job's snapshot that sees the new branch then also sees its
    // record, so the upstream set below is not read as one planted on a
    // branch that existed before that job (AB-92). A failed `worktree add`
    // leaves the record for `failed_start_cleanup` to remove.
    shared_state::register_job_branch(
        repo,
        branch,
        remote,
        &format!("refs/heads/{}", remote_branch),
    )
    .await?;
    repo.git(&["worktree", "add", "--quiet", "-b", branch, wt, base_rev])
        .await?;
    // Stamp the record on both sides of the two writes, so that a job running
    // in this repository at the same time does not report these entries
    // (AB-193; see `mark_job_branch_upstreams_set`).
    let merge = format!("refs/heads/{remote_branch}");
    shared_state::mark_job_branch_upstreams_set(repo, branch, remote, &merge).await?;
    repo.git(&["config", &format!("branch.{}.remote", branch), remote])
        .await?;
    repo.git(&["config", &format!("branch.{}.merge", branch), &merge])
        .await?;
    shared_state::mark_job_branch_upstreams_set(repo, branch, remote, &merge).await?;
    Ok(())
}

/// A sandboxed job's own git directory (AB-87, decision 7): a repository
/// at `wt` whose objects come from the shared repository's through
/// `objects/info/alternates`, with the remote's URLs, the remote-tracking
/// refs and tags copied in, and the job's branch checked out at `base_rev`.
/// Nothing in the shared repository is changed: the job's branch, its
/// config and its record exist only in the clone. The profile denies the
/// worker writes to the clone's config, hooks and alternates, which the
/// supervisor's git outside the sandbox reads.
async fn add_job_clone(
    repo: &Repo,
    branch: &str,
    remote: &str,
    remote_branch: &str,
    wt: &str,
    base_rev: &str,
) -> Result<()> {
    let base = repo
        .git(&["rev-parse", "--verify", &format!("{base_rev}^{{commit}}")])
        .await?;
    let common = repo
        .git(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .await?;
    let objects = Path::new(common.trim()).join("objects");
    // The files ref format, whatever the user's `init.defaultRefFormat`:
    // gc reads the clone's loose refs and keeps a reftable clone, which it
    // cannot read, past every retention (AB-5491). A git before 2.45 has
    // no `--ref-format` and no reftable either, so it runs without; its
    // error message is translated, so any failure gets the retry, which
    // fails again unless the option was the cause.
    let init = ["init", "--quiet", "--template=", "--ref-format=files", wt];
    if repo.git(&init).await.is_err() {
        repo.git(&["init", "--quiet", "--template=", wt]).await?;
    }
    let job = Repo::open_job_tree(Path::new(wt)).await?;
    let git_dir = Path::new(wt).join(".git");
    std::fs::create_dir_all(git_dir.join("objects/info"))?;
    std::fs::write(
        git_dir.join("objects/info/alternates"),
        format!("{}\n", objects.display()),
    )?;
    if !remote.is_empty() {
        let url = repo.git(&["remote", "get-url", remote]).await?;
        job.git(&["config", &format!("remote.{remote}.url"), &url])
            .await?;
        for p in repo
            .git(&["remote", "get-url", "--push", "--all", remote])
            .await?
            .lines()
            .filter(|p| *p != url)
        {
            job.git(&["config", "--add", &format!("remote.{remote}.pushurl"), p])
                .await?;
        }
        job.git(&[
            "config",
            &format!("remote.{remote}.fetch"),
            &format!("+refs/heads/*:refs/remotes/{remote}/*"),
        ])
        .await?;
        // A transport the shared repository's own config sets is kept, so
        // the push target reads the same here as there.
        let t = repo.push_transport(remote).await?;
        if let Some(v) = t.ssh_command.filter(|v| v.in_repository()) {
            job.git(&["config", "core.sshCommand", &v.value]).await?;
        }
        if let Some(v) = t.receive_pack.filter(|v| v.in_repository()) {
            job.git(&["config", &format!("remote.{remote}.receivepack"), &v.value])
                .await?;
        }
        // The remote-tracking refs and tags, from the shared repository;
        // its objects are already reachable, so nothing is copied.
        let src = repo.root.to_str().context("repository path is not UTF-8")?;
        job.git(&[
            "fetch",
            "--quiet",
            "--no-write-fetch-head",
            "--",
            src,
            &format!("+refs/remotes/{remote}/*:refs/remotes/{remote}/*"),
            "+refs/tags/*:refs/tags/*",
        ])
        .await?;
    }
    // The worker cannot write the config, so a `git switch -c x origin/y`
    // must not try to set an upstream.
    job.git(&["config", "branch.autoSetupMerge", "false"])
        .await?;
    job.git(&["checkout", "--quiet", "-b", branch, base.trim()])
        .await?;
    if !remote.is_empty() {
        job.git(&["config", &format!("branch.{branch}.remote"), remote])
            .await?;
        job.git(&[
            "config",
            &format!("branch.{branch}.merge"),
            &format!("refs/heads/{remote_branch}"),
        ])
        .await?;
    }
    Ok(())
}

/// The preparation the supervisor makes in `starting`: the worktree (a
/// clone of its own for a sandboxed job), the branch config, the push
/// target, the base commit, the snapshot and the log files.
async fn prepare(sup: &Sup, prep: &mut Prepared) -> Result<(File, File)> {
    let spec = &sup.spec;
    let repo = Repo::open(&spec.repo_root).await?;
    let wt = spec
        .worktree
        .to_str()
        .context("worktree path is not UTF-8")?;
    let (b, r, rb, base) = (
        &spec.branch,
        &spec.remote,
        &spec.remote_branch,
        &spec.base_rev,
    );
    match spec.sandbox.is_some() {
        true => add_job_clone(&repo, b, r, rb, wt, base).await?,
        false => add_job_worktree(&repo, b, r, rb, wt, base).await?,
    }
    // Read the push target in the job's worktree, where the push and its URL
    // check run. With `extensions.worktreeConfig` the two worktrees can
    // resolve a remote differently: `git worktree add` copies
    // `config.worktree`, but a relative `include.path` in the copy resolves
    // against the new worktree's git directory. Reading here in `repo_root`
    // and at finish in the job's worktree would then refuse every dispatch.
    let job_repo = Repo::open_job_tree(&spec.worktree).await?;
    let push_target = job_repo.push_target(&spec.branch).await?;
    // A `no_push` job pushes nothing, so nothing it reads here can redirect
    // a push.
    // The push URLs are compared with the fetch URL of the job's own remote,
    // not of the remote the push goes to, so a `remote.pushDefault` or
    // `branch.<b>.pushRemote` naming another remote is refused too.
    if !spec.no_push {
        let url = job_repo
            .git(&["remote", "get-url", &spec.remote])
            .await
            .with_context(|| format!("no remote named {:?}", spec.remote))?;
        // The remote still fetches from the URL dispatch resolved it by: a
        // worker running while this job waited in its queue can have
        // changed it since (AB-192).
        if let Some(want) = &spec.remote_url
            && crate::git::normalize_url(&url) != crate::git::normalize_url(want)
        {
            bail!(
                "remote {} fetches from {}, not from {want}, the repository dispatch chose it \
                 for; not starting the job (an earlier job's worker can leave a `git remote \
                 set-url` or `url.<base>.insteadOf` in the repository's config)",
                spec.remote,
                autobahn_types::redact_repo_url(&url),
            );
        }
        crate::dispatch::check_push_config(
            &push_target,
            &spec.remote,
            &autobahn_types::redact_repo_url(&url),
            &spec.push,
        )?;
    }
    // The supervisor's own repository for the bundle push, with the push
    // target read above, before the worker can change the job's config.
    if let Some(b) = sup.bundle_push() {
        let common = repo
            .git(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .await?;
        let objects = Path::new(common.trim()).join("objects");
        crate::push_repo::create(&job_repo, &objects, &b.bare, &spec.remote, &push_target)
            .await
            .context("could not make the job's push repository")?;
    }
    let base_commit = job_repo.head().await?;
    let (default_branch_commit, default_branch_warning) = if sup.st().group.is_some()
        && !spec.remote.is_empty()
    {
        match default_branch_head(&job_repo, &spec.remote).await {
            Ok(c) => (Some(c), None),
            Err(e) => (
                None,
                Some(format!(
                    "the head of {}'s default branch at the job's start was not recorded: {e:#}",
                    spec.remote
                )),
            ),
        }
    } else {
        (None, None)
    };
    // Before the snapshot, so this job does not report its own line as a
    // change to `info/exclude`.
    let exclude_repo = match spec.sandbox.is_some() {
        true => &job_repo,
        false => &repo,
    };
    let exclude_warning = shared_state::exclude_handoff_file(exclude_repo)
        .await
        .err()
        .map(|e| {
            format!(
                "could not add {} to the repository's info/exclude, so a worker's \
                 `git add -A` can commit it; the check before pushing still refuses such a \
                 branch: {e:#}",
                HANDOFF_FILE
            )
        });
    let shared_before = Snapshot::take(&repo).await?;
    let log_file = File::create(sup.log())?;
    let stdout = if spec.worker_config.trajectory_stdout {
        File::create(
            spec.job_dir
                .join(TRAJECTORY_DIR)
                .join(TRAJECTORY_STDOUT_FILE),
        )?
    } else {
        log_file.try_clone()?
    };
    prep.push_target = Some(push_target.clone());
    prep.base_commit = Some(base_commit.clone());
    prep.shared_before = Some(shared_before);
    sup.save(|s| {
        s.push_target = Some(push_target);
        s.job.base_commit = base_commit;
        s.default_branch_commit = default_branch_commit;
        s.job.warnings.extend(exclude_warning);
        s.job.warnings.extend(default_branch_warning);
    })?;
    Ok((stdout, log_file))
}

/// How long a group job's start waits for the remote's default branch.
const DEFAULT_BRANCH_TIMEOUT: Duration = Duration::from_secs(30);

/// The remote's default branch's head, read when a group job starts. The
/// jobs of a group start from one base while the default branch moves on.
async fn default_branch_head(repo: &Repo, remote: &str) -> Result<String> {
    tokio::time::timeout(DEFAULT_BRANCH_TIMEOUT, repo.remote_head_commit(remote))
        .await
        .map_err(|_| anyhow!("no answer within {DEFAULT_BRANCH_TIMEOUT:?}"))?
}

/// A start that failed before a worker program ran: clean up, release into
/// the prior state under the lease check, and write `done`.
async fn failed_start(sup: &Sup, end: End, error: String) -> Result<()> {
    let spec = &sup.spec;
    let mut error = error;
    if let Err(c) = failed_start_cleanup(&spec.repo_root, &spec.worktree, &spec.branch).await {
        error = format!("{error}; and removing the job's worktree and branch failed: {c:#}");
    }
    let st = sup.st();
    let outcome = if end == End::Canceled {
        sup.canceled_outcome()
    } else {
        JobOutcome::NotStarted
    };
    if !st.released {
        let (released, what) = sup
            .release_checked(
                release_state(&st.prior_state),
                Some(format!("dispatch failed: {error}")),
                With::NoRun(outcome),
            )
            .await;
        tracing::info!("job {}: {what}", sup.id);
        if !released {
            error = format!("{error}; {what}");
        }
    }
    // No worker program ran, and every caller has reaped the gate.
    let gc_notes = job_end_cleanup(sup).await;
    sup.save(|s| {
        s.worker = None;
        s.job.warnings.extend(gc_notes);
        finish_done(s, end, Some(error));
    })
}

/// The start stage: preparation, the cancel check, the gate's spawn, the
/// `running` write and the gate byte.
async fn start_stage(
    sup: &mut Sup,
    worker_env: &[(String, String)],
    prep: &mut Prepared,
    gate: &mut Gate,
) -> Result<Next<()>> {
    let (stdout, log_file) = match prepare(sup, prep).await {
        Ok(x) => x,
        Err(e) => {
            failed_start(sup, End::StartFailed, format!("{e:#}")).await?;
            return Ok(Next::Ended);
        }
    };
    sup.pause_point("before_gate").await?;
    // The refusal shims of a sandboxed worker report here (AB-87).
    if let Some(sb) = &sup.spec.sandbox {
        tokio::spawn(crate::sandbox::serve_refusals(sb.clone(), sup.ctl.clone()));
    }
    if sup.cancel_requested() {
        failed_start(sup, End::Canceled, "canceled".into()).await?;
        return Ok(Next::Ended);
    }
    let spec = sup.spec.clone();
    let spawned = (|| -> Result<(tokio::process::Child, OwnedFd)> {
        let (gate_r, gate_w) = procs::cloexec_pipe()?;
        let (status_r, status_w) = procs::cloexec_pipe()?;
        let placement =
            procs::FdPlacement::new(&[(gate_r.as_raw_fd(), 3), (status_w.as_raw_fd(), 4)])?;
        let mut cmd = tokio::process::Command::new(&sup.program);
        cmd.arg("exec-worker")
            .arg("--")
            .arg(&spec.program)
            .args(&spec.args)
            .current_dir(&spec.worktree)
            .env_clear()
            .envs(worker_env.iter().map(|(k, v)| (k, v)))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(log_file))
            .stdin(if spec.stdin_prompt {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .process_group(0)
            .kill_on_drop(true);
        // SAFETY: the closure only calls dup2, which is async-signal-safe.
        unsafe {
            cmd.pre_exec(placement.pre_exec());
        }
        let child = cmd
            .spawn()
            .with_context(|| format!("starting worker {} ({})", spec.worker, spec.program))?;
        drop(placement);
        drop(gate_r);
        drop(status_w);
        gate.status.read_end = Some(status_r);
        Ok((child, gate_w))
    })();
    let (mut child, gate_w) = match spawned {
        Ok(x) => x,
        Err(e) => {
            failed_start(sup, End::StartFailed, format!("{e:#}")).await?;
            return Ok(Next::Ended);
        }
    };
    gate.spawned_at = Some(tokio::time::Instant::now());
    let spawned_mono = jobfiles::mono_ms();
    let pid = child.id().map(|p| p as i32);
    gate.pgid = child.id();
    if spec.stdin_prompt
        && let Some(mut si) = child.stdin.take()
    {
        let p = spec.prompt.clone();
        tokio::spawn(async move {
            let _ = si.write_all(p.as_bytes()).await;
        });
    }
    gate.child = Some(child);
    gate.gate_w = Some(gate_w);
    sup.exit_point("after_spawn");
    let start = pid.map(procs::start_time);
    let (Some(pid), Some(ProcRead::Found(start))) = (pid, start) else {
        kill_gate(gate).await;
        failed_start(
            sup,
            End::StartFailed,
            format!(
                "starting worker {} ({}): could not read the gate's start time",
                spec.worker, spec.program
            ),
        )
        .await?;
        return Ok(Next::Ended);
    };
    if let Err(e) = sup.save(|s| {
        s.phase = Phase::Running;
        s.worker = Some(WorkerProc {
            pid,
            start,
            exec_ok: false,
            spawned_mono_ms: Some(spawned_mono),
        });
    }) {
        kill_gate(gate).await;
        failed_start(sup, End::StartFailed, format!("writing state.json: {e:#}")).await?;
        return Ok(Next::Ended);
    }
    sup.exit_point("after_running");
    sup.pause_point("before_byte").await?;
    if let Some(w) = gate.gate_w.take() {
        let mut f = File::from(w);
        let _ = f.write_all(&[1]);
    }
    Ok(Next::Go(()))
}

/// Kill and reap a gate that was never sent the byte.
async fn kill_gate(gate: &mut Gate) {
    gate.gate_w = None;
    if let Some(mut c) = gate.child.take() {
        let _ = c.start_kill();
        let _ = c.wait().await;
    }
}

/// The worker stage: the status read, then the worker's loop.
async fn worker_stage(
    sup: &mut Sup,
    gate: &mut Gate,
    _prep: &Prepared,
) -> Result<Next<LoopResult>> {
    sup.exit_point("after_gate");
    sup.pause_point("before_status_read").await?;
    gate.status.wait().await;
    if let Some(errno) = gate.status.errno() {
        if let Some(mut c) = gate.child.take() {
            let _ = c.wait().await;
        }
        let e = std::io::Error::from_raw_os_error(errno);
        failed_start(
            sup,
            End::StartFailed,
            format!(
                "starting worker {} ({}): {e}",
                sup.spec.worker, sup.spec.program
            ),
        )
        .await?;
        return Ok(Next::Ended);
    }
    let cap = match sup.hooks.timeout_ms {
        Some(ms) => Duration::from_millis(ms),
        None => Duration::from_millis(sup.spec.timeout_ms),
    };
    let idle = sup
        .hooks
        .idle_timeout()
        .or(sup.spec.idle_timeout_ms.map(Duration::from_millis));
    let started = gate.spawned_at.unwrap_or_else(tokio::time::Instant::now);
    let mut dl = Deadline::new(started, cap, idle);
    let pgid = gate.pgid;
    let mut probe = Probe::new(
        sup.log(),
        sup.spec.job_dir.join(TRAJECTORY_DIR),
        sup.worktree().to_path_buf(),
        sup.worktree().join(HANDOFF_FILE),
        pgid.map(|p| p as i32),
    );
    probe.checked_tree(sup.spec.repo_root.clone(), sup.spec.sandbox.clone());
    if cfg!(debug_assertions) {
        probe.slow_head(
            sup.hooks.head_delay_ms.map(Duration::from_millis),
            sup.hooks.head_timeout_ms.map(Duration::from_millis),
        );
    }
    // Where things stand at the start; changes from here are progress.
    probe.check().await;
    // A claude-stream-json worker has finished at its final result event;
    // past that, `result_grace` is how long its process may stay alive.
    let result_grace = sup
        .hooks
        .result_grace()
        .or(sup.spec.result_grace_ms.map(Duration::from_millis))
        .filter(|_| {
            sup.spec.worker_config.trajectory_format.as_deref() == Some(CLAUDE_STREAM_JSON)
        });
    let mut results =
        result_grace.map(|_| ResultWatch::new(sup.stdout_file().unwrap_or_else(|| sup.log())));
    let mut result_at: Option<tokio::time::Instant> = None;
    let result_timer = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(result_timer);
    let mut last_kind = Kind::Started;
    let mut recorded = Recorded::of(&dl, last_kind);
    sup.save(|s| {
        if let Some(w) = &mut s.worker {
            w.exec_ok = true;
        }
        recorded.write(s);
    })?;
    let deadline = tokio::time::sleep_until(dl.at());
    tokio::pin!(deadline);
    let mut renew = tokio::time::interval(sup.hooks.renew_every());
    renew.tick().await;
    let mut renewer = Renewer::new(sup);
    let mut poll = tokio::time::interval(Duration::from_secs(1));
    poll.tick().await;
    let mut check = tokio::time::interval(sup.hooks.progress_every());
    // A check that overran is not followed by one for each tick it missed.
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    check.tick().await;
    let grace = sup.hooks.term_grace();
    let mut engine_check = tokio::time::interval(sup.hooks.engine_every());
    engine_check.tick().await;
    let mut engines = EngineWatch::default();
    // Write the deadline fields again when one moves by more than this:
    // 5 s, or half the check interval when that is shorter (in tests).
    let drift = DEADLINE_DRIFT
        .min(sup.hooks.progress_every() / 2)
        .as_millis() as u64;
    let child = gate.child.as_mut().context("no worker process")?;
    let (worker_end, exit_code, error, stop_note) = loop {
        // Reap an already-exited worker before `select!` can pick a ready
        // timer (`deadline`, `poll.tick()`, `result_timer`, `check.tick()`):
        // a slow `probe.check()` or `engines.check()` can leave timers ready
        // alongside `child.wait()`, and `select!` polls without priority.
        if let Some(status) = child.try_wait().transpose() {
            break worker_exited(pgid, child, status).await;
        }
        tokio::select! {
            status = child.wait() => {
                break worker_exited(pgid, child, status).await;
            }
            _ = &mut deadline => {
                if tokio::time::Instant::now() < dl.at() {
                    deadline.as_mut().reset(dl.at());
                    continue;
                }
                // An `extend_job` request or progress since the last poll or
                // check: `extend_job` accepts a request until the deadline,
                // and the poll reads requests only once a second.
                let extends = apply_extends(sup, &mut dl, " at the deadline");
                let kind = tokio::select! {
                    biased;
                    status = child.wait() => break worker_exited(pgid, child, status).await,
                    k = probe.check() => k,
                };
                if let Some(k) = kind {
                    dl.progress(tokio::time::Instant::now());
                    last_kind = k;
                }
                check.reset();
                if tokio::time::Instant::now() < dl.at() {
                    deadline.as_mut().reset(dl.at());
                    let now = Recorded::of(&dl, last_kind);
                    if sup.save(|s| now.write(s)).is_ok() {
                        recorded = now;
                        // After the write, as in the poll below.
                        for (p, _) in &extends {
                            let _ = std::fs::remove_file(p);
                        }
                    }
                    continue;
                }
                if let Some(status) = child.try_wait().transpose() {
                    break worker_exited(pgid, child, status).await;
                }
                // Test hook: a suspend just before the deadline.
                if let Some(ms) = sup.hooks.stale_deadline_ms.filter(|_| cfg!(debug_assertions)) {
                    recorded.deadline_ms = recorded.deadline_ms.saturating_sub(ms);
                    let _ = sup.save(|s| s.deadline_ms = Some(recorded.deadline_ms));
                }
                write_before_stop(sup, &dl, last_kind, &recorded, drift);
                if let Some(seen) = results.as_mut().and_then(|w| w.poll(tokio::time::Instant::now())) {
                    // Past its result, the worker is not idle or over its
                    // cap: it has finished.
                    let seen = seen.clone();
                    let by = if dl.is_cap() { StopBy::Cap } else { StopBy::Idle };
                    break stop_after_result(sup, pgid, child, grace, seen, by).await;
                }
                let why = timeout_reason(&dl, last_kind);
                let how = match term_then_kill(pgid, child, grace, grace_check(sup)).await {
                    Grace::Exited => "it exited after SIGTERM".to_string(),
                    Grace::Killed => {
                        format!("it got SIGTERM, then SIGKILL {} s later", grace.as_secs())
                    }
                    Grace::Canceled => {
                        break (End::Canceled, None, Some("canceled".to_string()), None)
                    }
                };
                break (
                    End::TimedOut,
                    None,
                    Some(format!("worker timed out: {why}; {how}")),
                    None,
                );
            }
            _ = &mut result_timer, if result_at.is_some() => {
                let now = tokio::time::Instant::now();
                let g = result_grace.unwrap_or_default();
                match results.as_mut().and_then(|w| w.poll(now)) {
                    Some(seen) if seen.1 + g <= now => {
                        if let Some(status) = child.try_wait().transpose() {
                            break worker_exited(pgid, child, status).await;
                        }
                        let seen = seen.clone();
                        write_before_stop(sup, &dl, last_kind, &recorded, drift);
                        break stop_after_result(sup, pgid, child, grace, seen, StopBy::Grace)
                            .await;
                    }
                    // A newer result: the next check sets the timer to it.
                    Some(_) => {}
                    // The stream went on after the result: a new turn.
                    None => result_at = None,
                }
            }
            _ = check.tick() => {
                let kind = tokio::select! {
                    biased;
                    status = child.wait() => break worker_exited(pgid, child, status).await,
                    k = probe.check() => k,
                };
                if let Some(k) = kind {
                    dl.progress(tokio::time::Instant::now());
                    last_kind = k;
                }
                check.reset();
                if let (Some(w), Some(g)) = (results.as_mut(), result_grace) {
                    let at = w.poll(tokio::time::Instant::now()).map(|(_, seen)| *seen + g);
                    if at != result_at {
                        result_at = at;
                        if let Some(at) = at {
                            result_timer.as_mut().reset(at);
                        }
                    }
                }
                deadline.as_mut().reset(dl.at());
                let now = Recorded::of(&dl, last_kind);
                // A failed write (logged by `save`) is tried again next tick.
                if recorded.differs(&now, drift) && sup.save(|s| now.write(s)).is_ok() {
                    recorded = now;
                }
            }
            _ = poll.tick() => {
                if sup.cancel_requested() {
                    if let Some(status) = child.try_wait().transpose() {
                        break worker_exited(pgid, child, status).await;
                    }
                    dispatch::kill_group(pgid, child).await;
                    break (End::Canceled, None, Some("canceled".to_string()), None);
                }
                let extends = if sup.hooks.poll_ignores_extends && cfg!(debug_assertions) {
                    Vec::new()
                } else {
                    apply_extends(sup, &mut dl, "")
                };
                if !extends.is_empty() {
                    deadline.as_mut().reset(dl.at());
                }
                // The timer's clock stops while the machine is suspended and
                // the wall clock does not, so the deadline in wall time moves
                // later by the time spent asleep. Keep `deadline_ms` in step
                // so `notices` does not report a healthy job as overdue.
                let now = Recorded::of(&dl, last_kind);
                if (!extends.is_empty() || recorded.differs(&now, drift))
                    && sup.save(|s| now.write(s)).is_ok()
                {
                    recorded = now;
                    // Removed after the write, so `extend_job` reads the
                    // new deadline once its request is gone. A failed write
                    // leaves them to be applied again next tick.
                    for (p, _) in &extends {
                        let _ = std::fs::remove_file(p);
                    }
                }
            }
            _ = renew.tick() => renewer.renew("worker running".into()),
            _ = engine_check.tick() => engines.check(sup).await,
            _ = tokio::time::sleep_until(engines.next_kill()), if !engines.terminated.is_empty() => {
                engines.kill_due(sup);
            }
        }
    };
    let error = with_stream_error(sup, &worker_end, exit_code, stop_note.is_some(), error);
    Ok(Next::Go(LoopResult {
        worker_end,
        exit_code,
        error,
        duration: started.elapsed(),
        stop_note,
    }))
}

/// `error` with the error text of the worker's last result event added as
/// `": <text>"` ([`dispatch::stream_error`]), for a worker that failed on
/// its own, by exiting with a failing status or by printing a failing
/// result and then being stopped (`stopped_after_result`), and whose
/// last Claude Code result event in its stream (`trajectory_stdout`)
/// reports an error, such as a reached model limit; else `error` as it is.
/// The text is also kept in `worker_error_text`, so that nothing decides
/// on it (the credit guard, [`dispatch::credit_entry_of`]). Not for an
/// Antigravity worker, whose free text is never passed on.
fn with_stream_error(
    sup: &Sup,
    end: &End,
    exit_code: Option<i32>,
    stopped_after_result: bool,
    error: Option<String>,
) -> Option<String> {
    let e = error?;
    // A canceled or timed-out worker did not end on its own.
    let own = *end == End::Failed && (exit_code.is_some() || stopped_after_result);
    if !own || sup.fallback_kind() != dispatch::FallbackKind::Standard {
        return Some(e);
    }
    let Some(text) = sup.stdout_file().and_then(|p| dispatch::stream_error(&p)) else {
        return Some(e);
    };
    // The field is set in memory whether or not this write succeeds, so
    // every later write of the error carries it as well.
    let _ = sup.save(|s| s.worker_error_text = Some(text.clone()));
    Some(format!("{e}: {text}"))
}

/// Clean up the worker's process group after it exited and turn its wait
/// result into the loop's end tuple.
async fn worker_exited(
    pgid: Option<u32>,
    child: &mut tokio::process::Child,
    status: std::io::Result<std::process::ExitStatus>,
) -> (End, Option<i32>, Option<String>, Option<String>) {
    dispatch::kill_group(pgid, child).await;
    match status {
        Ok(s) if s.success() => (End::Succeeded, s.code(), None, None),
        Ok(s) => (
            End::Failed,
            s.code(),
            Some(format!("worker exited with {s}")),
            None,
        ),
        Err(e) => (
            End::Failed,
            None,
            Some(format!("waiting for worker: {e}")),
            None,
        ),
    }
}

/// The inference engines the running worker started that were sent SIGTERM.
/// One still running [`ENGINE_TERM_GRACE`] later gets SIGKILL. Nothing waits
/// for them when the worker ends: the job-end sweep kills what is left.
#[derive(Default)]
struct EngineWatch {
    /// Each engine's pid, start time and SIGKILL time, earliest first.
    terminated: Vec<(i32, procs::StartTime, tokio::time::Instant)>,
    /// The engines already sent SIGTERM and named in a warning.
    reported: Vec<(i32, procs::StartTime)>,
    /// Whether a failed check was already logged.
    failed: bool,
}

impl EngineWatch {
    /// Send SIGTERM to each new engine of the job's, and name it in the
    /// job's warnings and the supervisor log.
    async fn check(&mut self, sup: &Sup) {
        let id = sup.id.clone();
        let dir = sup.spec.job_dir.clone();
        let sweep = sup.spec.sweep.clone();
        let scope = sup.hooks.sweep_scope();
        let seen = self.reported.clone();
        let r = tokio::task::spawn_blocking(move || {
            let scope = procs::Scope::new(scope.as_deref())?;
            let mut found = procs::find_job_engines(&id, &dir, &sweep.engines, &sweep.keep)?;
            found.retain(|e| {
                !seen.contains(&(e.process.pid, e.start.clone()))
                    && procs::signal_process(e.process.pid, &e.start, libc::SIGTERM, &scope)
            });
            Ok(found)
        })
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
        let found = match r {
            Ok(f) => f,
            Err(e) => {
                if !std::mem::replace(&mut self.failed, true) {
                    tracing::warn!("job {}: could not check for inference engines: {e}", sup.id);
                }
                return;
            }
        };
        if found.is_empty() {
            return;
        }
        let kill_at = tokio::time::Instant::now() + ENGINE_TERM_GRACE;
        for e in &found {
            self.reported.push((e.process.pid, e.start.clone()));
            self.terminated
                .push((e.process.pid, e.start.clone(), kill_at));
        }
        let processes: Vec<procs::Leftover> = found.into_iter().map(|e| e.process).collect();
        let note = format!(
            "the worker started an inference engine while it ran; sent SIGTERM, and SIGKILL \
             {} s later if still running: {}",
            ENGINE_TERM_GRACE.as_secs(),
            list_leftovers(&processes)
        );
        tracing::warn!("job {}: {note}", sup.id);
        let _ = sup.save(|s| s.job.warnings.push(note));
    }

    /// When the next SIGKILL is due; now when there is none.
    fn next_kill(&self) -> tokio::time::Instant {
        self.terminated
            .first()
            .map_or_else(tokio::time::Instant::now, |t| t.2)
    }

    fn kill_due(&mut self, sup: &Sup) {
        let now = tokio::time::Instant::now();
        let scope = match procs::Scope::new(sup.hooks.sweep_scope().as_deref()) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("job {}: could not stop an inference engine: {e}", sup.id);
                self.terminated.clear();
                return;
            }
        };
        self.terminated.retain(|(pid, start, at)| {
            if *at > now {
                return true;
            }
            procs::signal_process(*pid, start, libc::SIGKILL, &scope);
            false
        });
    }
}

/// Write the deadline fields as of now before the worker is sent SIGTERM.
/// If the machine was suspended with less than a poll tick left, the stop
/// fires on wake before a poll tick moves `deadline_ms` later by the time
/// asleep, and `grace_check` only counts suspended time from the SIGTERM
/// on, so `notices` would report the job as overdue during the grace
/// period. A failed write is logged by `save`; the stop goes on.
fn write_before_stop(sup: &Sup, dl: &Deadline, last_kind: Kind, recorded: &Recorded, drift: u64) {
    let now = Recorded::of(dl, last_kind);
    if recorded.differs(&now, drift) {
        let _ = sup.save(|s| now.write(s));
    }
}

/// Apply the job's pending `extend_job` requests to `dl`. Returns the
/// requests read; the caller removes their files once `state.json` holds
/// the new deadline. `when` ends the log line, so a test can tell the
/// deadline branch's read from the poll's.
fn apply_extends(
    sup: &Sup,
    dl: &mut Deadline,
    when: &str,
) -> Vec<(PathBuf, Option<jobfiles::ExtendRequest>)> {
    let extends = jobfiles::read_extend_requests(&sup.ctl);
    let mut applied = false;
    for r in extends.iter().filter_map(|(_, r)| r.as_ref()) {
        let left = Duration::from_millis(r.until_ms.saturating_sub(jobfiles::now_ms()));
        dl.extend(tokio::time::Instant::now() + left);
        applied = true;
    }
    // A file that does not parse as a request is not logged.
    if applied {
        tracing::info!("job {}: extend_job applied{when}", sup.id);
    }
    extends
}

/// What stopped a worker after its final result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopBy {
    /// `result_grace_seconds` passed after the result.
    Grace,
    /// The idle deadline fired with the result already read.
    Idle,
    /// The cap fired with the result already read.
    Cap,
}

impl StopBy {
    /// The trigger, for messages.
    fn describe(self) -> &'static str {
        match self {
            StopBy::Grace => "(result_grace_seconds)",
            StopBy::Idle => "at its idle deadline",
            StopBy::Cap => "at its cap",
        }
    }

    /// The trigger, for the handoff note's parentheses.
    fn label(self) -> &'static str {
        match self {
            StopBy::Grace => "result_grace_seconds",
            StopBy::Idle => "at its idle deadline",
            StopBy::Cap => "at its cap",
        }
    }
}

/// The note put at the top of the handoff of a job whose worker was
/// stopped `waited` seconds after its final result.
fn stopped_after_result_note(waited: u64, by: StopBy) -> String {
    format!(
        "**Stopped after its final result:** the worker had not exited {waited} s after its \
         last result event ({}) and was stopped; check the handoff for work it meant to resume \
         (a wakeup or cron job).",
        by.label()
    )
}

/// Stop a worker that printed its final result event `seen` (the event and
/// when the supervisor first read it) and has not exited: SIGTERM to its
/// group, SIGKILL after `grace`. `by` is what triggered the stop. The end
/// comes from the event, not from the killed process's exit status, and the
/// job records the stop.
async fn stop_after_result(
    sup: &Sup,
    pgid: Option<u32>,
    child: &mut tokio::process::Child,
    grace: Duration,
    seen: (ResultEvent, tokio::time::Instant),
    by: StopBy,
) -> (End, Option<i32>, Option<String>, Option<String>) {
    let (ev, at) = seen;
    let waited = at.elapsed().as_secs();
    let how = match term_then_kill(pgid, child, grace, grace_check(sup)).await {
        Grace::Exited => "it exited after SIGTERM".to_string(),
        Grace::Killed => format!("it got SIGTERM, then SIGKILL {} s later", grace.as_secs()),
        Grace::Canceled => return (End::Canceled, None, Some("canceled".to_string()), None),
    };
    let note = format!(
        "stopped after its result: the worker printed its final result event \
         ({}, is_error {}) and had not exited {waited} s later {}; {how}",
        ev.subtype(),
        ev.is_error,
        by.describe()
    );
    let handoff_note = Some(stopped_after_result_note(waited, by));
    tracing::info!("job {}: {note}", sup.id);
    // A failed write is logged by `save`; the end does not depend on it.
    let _ = sup.save(|s| {
        s.job.stopped_after_result = true;
        s.job.warnings.push(note.clone());
    });
    if ev.failed() {
        let error = format!(
            "the worker's result event reported an error ({}, is_error {})",
            ev.subtype(),
            ev.is_error
        );
        (End::Failed, None, Some(error), handoff_note)
    } else {
        (End::Succeeded, None, None, handoff_note)
    }
}

/// Why the worker was stopped at its deadline.
fn timeout_reason(dl: &Deadline, last: Kind) -> String {
    if dl.is_cap() {
        return format!(
            "it reached its cap of {} s (max_minutes)",
            dl.cap().as_secs()
        );
    }
    let idle = dl.idle().unwrap_or_default().as_secs();
    let since = dl.last_progress().elapsed().as_secs();
    format!(
        "no progress for {since} s, over its idle timeout of {idle} s (idle_timeout_minutes); \
         the last progress was {}",
        last.as_str()
    )
}

/// How the grace period after SIGTERM ended.
enum Grace {
    /// The worker exited.
    Exited,
    /// The grace period passed.
    Killed,
    /// `cancel_job` was requested.
    Canceled,
}

/// The once-a-second check for `term_then_kill`: whether `cancel_job` was
/// requested. It also moves `deadline_ms` later by the time the machine
/// spends suspended during the grace period, which the grace timer does not
/// count, as the worker stage does before the deadline, so `notices` does
/// not report a job still in its grace period as overdue.
fn grace_check(sup: &Sup) -> impl FnMut() -> bool + '_ {
    let timer = tokio::time::Instant::now();
    let wall = jobfiles::now_ms();
    let mut moved = 0;
    move || {
        let asleep = suspended_ms(wall, jobfiles::now_ms(), timer.elapsed());
        if asleep.saturating_sub(moved) > DEADLINE_DRIFT.as_millis() as u64 {
            let by = asleep - moved;
            let r = sup.save(|s| {
                if let Some(d) = &mut s.deadline_ms {
                    *d = d.saturating_add(by);
                }
            });
            // A failed write (logged by `save`) is tried again next second.
            if r.is_ok() {
                moved = asleep;
            }
        }
        sup.cancel_requested()
    }
}

/// How much more wall time than timer time has passed since the wall clock
/// read `wall_start`: the time the machine spent suspended, plus any step
/// of the wall clock.
fn suspended_ms(wall_start: u64, wall_now: u64, timer_elapsed: Duration) -> u64 {
    wall_now
        .saturating_sub(wall_start)
        .saturating_sub(timer_elapsed.as_millis() as u64)
}

/// Send the worker's group SIGTERM and wait up to `grace` for the group to
/// empty, running `cancel_requested` once a second, then SIGKILL the group.
/// The wait goes on after the worker process exits while other members of
/// its group are still running, so an agent started by a wrapper that dies
/// on SIGTERM still gets the grace period to write its handoff.
///
/// The groups of the worker's descendants in other groups (running tool
/// calls, [`procs::outside_groups`]) get SIGTERM with the worker and SIGKILL
/// with its group (AB-104). They are found before the SIGTERM and again
/// each second while the worker is unreaped or its group has a live
/// member, because a descendant is
/// reparented once its parent exits and can no longer be traced. The grace
/// period ends when the worker's group is empty, whether or not those
/// groups are.
async fn term_then_kill(
    pgid: Option<u32>,
    child: &mut tokio::process::Child,
    grace: Duration,
    mut cancel_requested: impl FnMut() -> bool,
) -> Grace {
    let mut outside = procs::OutsideGroups::default();
    if let Some(pid) = pgid {
        if let Ok(o) = procs::outside_groups(pid as i32) {
            outside = o;
        }
        // SAFETY: killpg has no memory-safety preconditions; a stale pid
        // fails with ESRCH, which is ignored.
        unsafe {
            libc::killpg(pid as libc::pid_t, libc::SIGTERM);
        }
        outside.signal(libc::SIGTERM);
    }
    let end = tokio::time::sleep(grace);
    tokio::pin!(end);
    let mut poll = tokio::time::interval(Duration::from_secs(1));
    poll.tick().await;
    let mut exited = false;
    let mut group_poll = tokio::time::interval(Duration::from_millis(500));
    let how = loop {
        tokio::select! {
            _ = child.wait(), if !exited => {
                exited = true;
                if !group_alive(pgid) {
                    break Grace::Exited;
                }
            }
            _ = group_poll.tick(), if exited => {
                if !group_alive(pgid) {
                    break Grace::Exited;
                }
            }
            _ = &mut end => break Grace::Killed,
            _ = poll.tick() => {
                if cancel_requested() {
                    break Grace::Canceled;
                }
                // Once the worker is reaped, the group id is held only by
                // the group's other members; when it is empty the id can
                // be reused, so do not walk it.
                if exited && !group_alive(pgid) {
                    break Grace::Exited;
                }
                // A tool call started since the SIGTERM.
                if let Some(g) = pgid
                    && let Ok(now) = procs::outside_groups(g as i32)
                {
                    let new = procs::OutsideGroups {
                        pgids: now
                            .pgids
                            .iter()
                            .copied()
                            .filter(|p| outside.pgids.binary_search(p).is_err())
                            .collect(),
                        pids: now.pids.clone(),
                    };
                    new.signal(libc::SIGTERM);
                    outside.merge(now);
                }
            }
        }
    };
    // The rest of the group, the worker if it ignored SIGTERM, and the
    // descendants' groups.
    dispatch::kill_group_with(pgid, child, outside).await;
    how
}

/// Whether a live (not zombie) process is left in group `pgid`; false
/// without a group or when the process table cannot be read, which ends the
/// grace period early.
fn group_alive(pgid: Option<u32>) -> bool {
    pgid.is_some_and(|g| procs::group_has_live_member(g as i32).unwrap_or(false))
}

/// The deadline fields of `state.json` as last written.
#[derive(Clone, Copy)]
struct Recorded {
    deadline_ms: u64,
    max_deadline_ms: u64,
    last_progress_ms: u64,
    kind: Kind,
    /// The two deadlines in ms of the monotonic clock (S6).
    deadline_mono_ms: u64,
    max_deadline_mono_ms: u64,
}

impl Recorded {
    /// The wall-clock values of `dl` now.
    fn of(dl: &Deadline, kind: Kind) -> Self {
        let now = tokio::time::Instant::now();
        let now_ms = jobfiles::now_ms();
        let mono = jobfiles::mono_ms();
        Self {
            deadline_mono_ms: wall_deadline_ms(mono, dl.at().saturating_duration_since(now)),
            max_deadline_mono_ms: wall_deadline_ms(
                mono,
                dl.cap_at().saturating_duration_since(now),
            ),
            deadline_ms: wall_deadline_ms(now_ms, dl.at().saturating_duration_since(now)),
            max_deadline_ms: wall_deadline_ms(now_ms, dl.cap_at().saturating_duration_since(now)),
            last_progress_ms: now_ms.saturating_sub(
                now.saturating_duration_since(dl.last_progress())
                    .as_millis() as u64,
            ),
            kind,
        }
    }

    /// Whether `now` is worth a write: a value moved by more than
    /// `drift_ms`, or the kind of progress changed.
    fn differs(&self, now: &Recorded, drift_ms: u64) -> bool {
        self.deadline_ms.abs_diff(now.deadline_ms) > drift_ms
            || self.max_deadline_ms.abs_diff(now.max_deadline_ms) > drift_ms
            || self.last_progress_ms.abs_diff(now.last_progress_ms) > drift_ms
            || self.kind != now.kind
    }

    fn write(&self, s: &mut State) {
        s.deadline_ms = Some(self.deadline_ms);
        s.max_deadline_ms = Some(self.max_deadline_ms);
        s.last_progress_ms = Some(self.last_progress_ms);
        s.last_progress = Some(self.kind.as_str().to_string());
        s.deadline_mono_ms = Some(self.deadline_mono_ms);
        s.max_deadline_mono_ms = Some(self.max_deadline_mono_ms);
    }
}

/// How far a recorded deadline value may drift from its current value
/// before the worker stage records it again. Progress seen at each 10 s
/// check moves the deadline by about 10 s, so a worker making progress
/// has its deadline written at every check.
const DEADLINE_DRIFT: Duration = Duration::from_secs(5);

/// The deadline in ms since the epoch: `now_ms` plus the time left on the
/// worker's timer.
fn wall_deadline_ms(now_ms: u64, remaining: Duration) -> u64 {
    now_ms.saturating_add(remaining.as_millis() as u64)
}

/// Read the worker's handoff file: the text, or the note that it was too
/// long.
fn read_handoff_file(path: &Path) -> (Option<String>, Option<String>) {
    match read_regular_limited(path, HANDOFF_FILE_BYTES + 1) {
        Some(b) if (b.len() as u64) > HANDOFF_FILE_BYTES => (
            None,
            Some(format!(
                "The worker's handoff file was over {HANDOFF_FILE_BYTES} bytes and was not used."
            )),
        ),
        Some(b) => (String::from_utf8(b).ok(), None),
        None => (None, None),
    }
}

/// The most processes one warning of [`sweep_notes`] lists.
const LEFTOVERS_LISTED: usize = 10;

/// `items` joined with ", ", at most [`LEFTOVERS_LISTED`] of them, then
/// "and N more".
fn list_leftovers(items: &[procs::Leftover]) -> String {
    let mut out: Vec<String> = items
        .iter()
        .take(LEFTOVERS_LISTED)
        .map(ToString::to_string)
        .collect();
    if items.len() > LEFTOVERS_LISTED {
        out.push(format!("and {} more", items.len() - LEFTOVERS_LISTED));
    }
    out.join(", ")
}

/// The warnings for a job-end sweep's result.
fn sweep_notes(r: std::io::Result<procs::SweepReport>) -> Vec<String> {
    let r = match r {
        Ok(r) => r,
        Err(e) => {
            return vec![format!(
                "could not check for processes the worker left running: {e}"
            )];
        }
    };
    let mut notes = Vec::new();
    if !r.killed.is_empty() {
        notes.push(format!(
            "the worker left {} process(es) running outside its process group; killed: {}",
            r.killed.len(),
            list_leftovers(&r.killed)
        ));
    }
    if !r.kept.is_empty() {
        notes.push(format!(
            "the worker left {} process(es) on the [sweep] keep list; kept running: {}",
            r.kept.len(),
            list_leftovers(&r.kept)
        ));
    }
    if !r.left.is_empty() {
        notes.push(format!(
            "processes the worker started were still running after the job-end kill: {}",
            list_leftovers(&r.left)
        ));
    }
    if !r.in_dir.is_empty() {
        notes.push(format!(
            "processes not found to be this job's (docs/design.md, \"Ending a job's \
             processes\") have their working directory in the job directory and were left \
             running: {}",
            list_leftovers(&r.in_dir)
        ));
    }
    notes
}

/// End every process the worker started that outlived its process group
/// (docs/design.md, "Ending a job's processes"), and record what was found
/// in the job's warnings. A failed write is logged by `save`.
async fn sweep_leftovers(sup: &Sup) {
    let id = sup.id.clone();
    let dir = sup.spec.job_dir.clone();
    let start = sup.st().worker.map(|w| w.start);
    let scope = sup.hooks.sweep_scope();
    let keep = sup.spec.sweep.keep.clone();
    let r = tokio::task::spawn_blocking(move || {
        procs::sweep_job_processes(&id, &dir, start.as_ref(), &keep, scope.as_deref())
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
    let notes = sweep_notes(r);
    if !notes.is_empty() {
        for n in &notes {
            tracing::warn!("job {}: {n}", sup.id);
        }
        let _ = sup.save(|s| s.job.warnings.extend(notes));
    }
}

/// Tell the inference gateway that the job has ended, for a `gateway = true`
/// worker (docs/inference-gateway.md, A1 item 10), so it frees the slots it
/// holds for the job. Called after the job-end sweep. A process the sweep
/// leaves running can still send a request, and the endpoint then holds a
/// slot for the job until it frees it by itself. Normally made once per job:
/// a later recovery reads `gateway_ended`, so only a supervisor lost during
/// the call makes it twice. The answer never changes the job's outcome; a
/// failure other than a 404 is logged and added to the job's warnings. The
/// token is in no message.
async fn end_gateway_job(sup: &Sup) {
    let Some(g) = sup.spec.gateway.clone() else {
        return;
    };
    if sup.st().gateway_ended {
        return;
    }
    let token = match &sup.gateway_token {
        Some(t) => Ok(t.clone()),
        None => crate::gateway::read_token(&g.token_file),
    };
    let (try_timeout, retry_delay) = sup.hooks.gateway_timing();
    let r = match token {
        Ok(t) => crate::gateway::end_job(
            &g.url,
            &t,
            &sup.id,
            try_timeout,
            crate::gateway::TRIES,
            retry_delay,
        )
        .await
        .map_err(|e| format!("{e:#}")),
        Err(e) => Err(format!("{e:#}; not sent")),
    };
    let note = match r {
        Ok(crate::gateway::Ended::Freed) => {
            tracing::info!("job {}: the gateway freed what it held for the job", sup.id);
            None
        }
        Ok(crate::gateway::Ended::NotFound) => None,
        Err(e) => {
            let n = format!("the job-end call to the inference gateway failed: {e}");
            tracing::warn!("job {}: {n}", sup.id);
            Some(n)
        }
    };
    let _ = sup.save(|s| {
        s.gateway_ended = true;
        s.job.warnings.extend(note);
    });
}

/// The stop path (subsection 3).
async fn stop(
    sup: &mut Sup,
    sig: &Signals,
    stage: Stage,
    name: &'static str,
    gate: &mut Gate,
    prep: &Prepared,
) -> Result<()> {
    sig.ignore();
    let phase_before = sup.st().phase.to_string();
    // 1.
    let sender = Signals::sender(name);
    let from = sender
        .as_ref()
        .map(|s| format!(" from {}", s.describe()))
        .unwrap_or_default();
    sup.save(|s| {
        s.phase = Phase::Stopping;
        s.stopped_by = Some(name.to_string());
        s.stopped_by_sender = sender;
    })?;
    sup.exit_point("after_stopping");
    // 2.
    let mut in_worker = matches!(stage, Stage::Worker);
    let mut written = (None, None);
    match stage {
        Stage::Queue => {}
        Stage::Start => {
            kill_gate(gate).await;
            sup.save(|s| s.worker = None)?;
            let spec = &sup.spec;
            let _ = failed_start_cleanup(&spec.repo_root, &spec.worktree, &spec.branch).await;
        }
        Stage::Worker => {
            if let Some(c) = gate.child.as_mut() {
                dispatch::kill_group(gate.pgid, c).await;
            }
            sweep_leftovers(sup).await;
            let exec_ok = sup.st().worker.as_ref().is_some_and(|w| w.exec_ok);
            if !exec_ok {
                gate.status.wait().await;
                if gate.status.errno().is_some() {
                    if let Some(mut c) = gate.child.take() {
                        let _ = c.wait().await;
                    }
                    sup.save(|s| s.worker = None)?;
                    let spec = &sup.spec;
                    let _ =
                        failed_start_cleanup(&spec.repo_root, &spec.worktree, &spec.branch).await;
                    in_worker = false;
                }
            }
            if in_worker {
                written = read_handoff_file(&sup.worktree().join(HANDOFF_FILE));
            }
        }
    }
    let st = sup.st();
    let side = prep
        .push_target
        .as_ref()
        .map(|t| side_branch_name(t, &sup.id));
    // A FIFO the worker put at `info/attributes` or `info/exclude` blocks every
    // git command until its 300 s timeout. With one there, run no git.
    let blocked = if in_worker {
        sup.check_git_blocked()
    } else {
        None
    };
    let blocked_note = blocked
        .as_ref()
        .map(|b| format!("no git command was run (no side-branch push, no diff), because {b}"));
    // 3.
    let mut not_released = None;
    // The server gave no response before the release or the side-branch
    // handoff: the job is left in `stopping` for the next recovery (S2
    // step 5), after the side-branch push, which needs no server.
    let mut no_response: Option<lease::NoAnswer> = None;
    if !st.released {
        if in_worker {
            let target = prep.push_target.clone();
            let what_happens = match &blocked {
                Some(b) => format!(
                    "No git command was run, because {b}; the worker's output is only in \
                     worktree {} on {}.",
                    sup.worktree().display(),
                    sup.machine()
                ),
                None => format!(
                    "The worker's output is being pushed to `{}/{}`; that branch has it if the \
                     push completed, otherwise worktree {} on {} has it.",
                    target
                        .as_ref()
                        .map(|t| t.remote.as_str())
                        .unwrap_or("origin"),
                    side.as_deref().unwrap_or(""),
                    sup.worktree().display(),
                    sup.machine()
                ),
            };
            let body = cap(format!(
                "**The job was stopped by {name}** (job {}). {what_happens}\n\n{}",
                sup.id,
                sup.handoff_body(written.0.as_deref(), None, written.1.as_deref(), None)
            ));
            let h = NewHandoff {
                body,
                code: sup.spec.base_code.clone(),
                agent: Some(sup.agent.clone()),
            };
            let (released, what) = sup
                .release_checked_r(
                    lost_state(&st.prior_state),
                    Some(format!("stopped by {name}")),
                    With::Handoff(&h),
                )
                .await;
            tracing::info!("job {}: stop path: {what}", sup.id);
            match released {
                Rel::Released => sup.exit_point("after_stop_released"),
                Rel::No => not_released = Some(what),
                r @ Rel::NoResponse { .. } => no_response = r.no_answer(&what),
            }
        } else {
            let (released, what) = sup
                .release_checked_r(
                    release_state(&st.prior_state),
                    Some(format!(
                        "job {} was stopped by {name} before its worker started",
                        sup.id
                    )),
                    With::NoRun(JobOutcome::NotStarted),
                )
                .await;
            tracing::info!("job {}: stop path: {what}", sup.id);
            match released {
                Rel::Released => {}
                Rel::No => not_released = Some(what),
                r @ Rel::NoResponse { .. } => no_response = r.no_answer(&what),
            }
        }
    }
    let mut code = None;
    if in_worker {
        // After the release, so a gateway that is slow to answer does not
        // delay it (docs/inference-gateway.md, A4).
        end_gateway_job(sup).await;
        // 4.
        if let (Some(target), Some(side)) = (prep.push_target.clone(), side.clone())
            && blocked.is_none()
            && !sup.spec.no_push
        {
            if let Some(w) = gc::cache_dirs_warning(sup.worktree(), Some(&sup.spec)).await {
                let _ = sup.save(|s| s.job.warnings.push(w));
            }
            let pushed = push_side_branch(sup, &target, &side).await;
            let (commit, ok) = match &pushed {
                Ok(c) => (Some(c.clone()), true),
                Err((c, e)) => {
                    tracing::warn!("job {}: side branch push failed: {e:#}", sup.id);
                    let w = format!("side branch push refused: {e:#}");
                    let _ = sup.save(|s| s.job.warnings.push(w));
                    (c.clone(), false)
                }
            };
            if ok {
                code = commit.as_ref().map(|c| CodeRef {
                    repo: target.url.clone(),
                    branch: Some(side.clone()),
                    commit: c.clone(),
                });
            }
            sup.save(|s| {
                s.side_branch = Some(SideBranch {
                    remote_branch: side.clone(),
                    commit,
                    pushed: ok,
                })
            })?;
            // S3: with the lease lost, no stop handoff was released; a
            // handoff names the side branch instead.
            let st = sup.st();
            if !st.released && st.lease_lost.is_some() && no_response.is_none() {
                let c = code.as_ref().map(|c| c.commit.clone());
                let tail = sup.handoff_body(written.0.as_deref(), None, written.1.as_deref(), None);
                match side_handoff(sup, &target, &side, c.as_deref(), &tail).await {
                    Ok(n) => {
                        not_released = Some(match not_released {
                            Some(w) => format!("{w}; {n}"),
                            None => n,
                        })
                    }
                    Err(e) => no_response = Some(e.during("the side-branch handoff")),
                };
            }
        }
    }
    if let Some(what) = no_response {
        exit_no_response(sup, "the stop path finished", what)?;
        return Ok(());
    }
    if in_worker {
        // 5.
        let mut error = format!("stopped by {name}{from} in phase {phase_before}");
        if let Some(n) = &blocked_note {
            error = format!("{error}; {n}");
        }
        let mut job = sup.st().job;
        job.error = Some(error.clone());
        let fi = FinishInput {
            worker_end: None,
            exit_code: None,
            duration_ms: gate
                .spawned_at
                .map(|t| t.elapsed().as_millis().min(u64::MAX as u128) as u64),
            error: Some(error),
            body: None,
            handoff_is_workers: false,
            recovered: false,
            succeeded: None,
        };
        let diff = if blocked.is_some() {
            None
        } else {
            dispatch::worktree_diff(
                sup.worktree(),
                &sup.spec.repo_root,
                &sup.hooks_dir(),
                &job.base_commit,
                sup.profile(),
            )
            .await
        };
        let key = format!("{}-{}", sup.id, now_nanos());
        let (attempt, notes) = sup.new_attempt(&job, &fi, code, None, diff, key);
        let r = sup.upload(&attempt, UploadMode::InJob).await;
        sup.save(|s| {
            s.job.warnings.extend(notes);
            match r {
                Ok(a) => s.job.attempt = Some(a),
                Err(e) => s
                    .job
                    .warnings
                    .push(format!("the attempt was not recorded on the server: {e:#}")),
            }
        })?;
    }
    // 6.
    let mut error = format!("stopped by {name}{from} in phase {phase_before}");
    if let Some(n) = blocked_note {
        error = format!("{error}; {n}");
    }
    if let Some(what) = not_released {
        error = format!("{error}; {what}");
    }
    // The worker's group is killed, and the attempt is uploaded (or was
    // refused); what it was built from stays. Before the `done` write, as
    // on the other paths, so a caller that sees `done` sees the cleanup and
    // the task lock is free. A SIGKILL during it leaves the job in
    // `stopping`, which recovery finishes; the sweep removes what is left.
    let mut gc_notes = job_end_cleanup(sup).await;
    gc_notes.extend(forget_group_branch(sup).await);
    sup.save(|s| {
        s.job.warnings.extend(gc_notes);
        finish_done(s, End::Terminated, Some(error));
    })
}

/// The job's side branch on the push target's remote: where the stop path
/// pushes, and where `finish` pushes a head that does not fast-forward a task
/// branch someone else moved during the job.
fn side_branch_name(target: &PushTarget, id: &str) -> String {
    // A job continuing on an earlier job's side branch names its own side
    // branch from the branch that one was named from, so the names do not
    // nest and stay under MAX_JOB_BRANCH_LEN.
    let mut base = target.remote_branch.as_str();
    while let Some(b) = strip_job_suffix(base) {
        base = b;
    }
    format!("{base}-{id}")
}

/// `branch` without a trailing `-<job id>` (the four-part form of
/// [`crate::shared_state::is_job_id`]), if it has one and something is left.
fn strip_job_suffix(branch: &str) -> Option<&str> {
    let mut cut = branch.len();
    for _ in 0..4 {
        cut = branch[..cut].rfind('-')?;
    }
    let (head, id) = (&branch[..cut], &branch[cut + 1..]);
    (!head.is_empty() && id.split('-').count() == 4 && crate::shared_state::is_job_id(id))
        .then_some(head)
}

/// Commit what the worker left and push it to the side branch. On failure,
/// the commit made (if any) and the error.
async fn push_side_branch(
    sup: &Sup,
    target: &PushTarget,
    side: &str,
) -> std::result::Result<String, (Option<String>, anyhow::Error)> {
    // Checked as at finish (`git::open_job_tree_of`, AB-4850): a tree whose
    // `.git` names another clone gets no commit there; the refusal is the
    // job's "side branch push refused" warning, and the worktree, with the
    // worker's files, is kept with the job's error.
    let repo = crate::git::open_job_tree_of(sup.worktree(), &sup.spec.repo_root, sup.profile())
        .await
        .map(|r| r.with_hooks_path(sup.hooks_dir()))
        .map_err(|e| {
            let e = e.context(format!(
                "nothing was committed or pushed; the worker's files are kept in {}",
                sup.worktree().display()
            ));
            (None, e)
        })?;
    let branch = repo.branch().await.map_err(|e| (None, e))?;
    let mut message = format!("wip({}): worker output", sup.spec.task);
    if let Some(a) = sup.spec.worker_config.attribution_line() {
        message.push_str("\n\n");
        message.push_str(&a);
    }
    let cache = gc::cache_dirs_in(&repo).await;
    let mut exclude = vec![HANDOFF_FILE];
    exclude.extend(cache.iter().map(String::as_str));
    repo.commit_all(&branch, &message, true, &exclude)
        .await
        .map_err(|e| (None, e))?;
    let tip = repo.head().await.map_err(|e| (None, e))?;
    let base = sup.st().job.base_commit;
    // With the bundle push, git runs in the supervisor's own repository
    // from here on, never in the worktree.
    let repo = match sup.bundle_push() {
        Some(b) => b
            .load(&repo, &tip, &base, &target.remote)
            .await
            .map_err(|e| (Some(tip.clone()), e))?,
        None => repo,
    };
    dispatch::refuse_handoff_in_history(&repo, &target.remote, &base, &tip)
        .await
        .map_err(|e| (Some(tip.clone()), e))?;
    dispatch::check_remote_unchanged(&repo, target)
        .await
        .map_err(|e| (Some(tip.clone()), e))?;
    let side_target = PushTarget {
        remote: target.remote.clone(),
        url: target.url.clone(),
        push_urls: target.push_urls.clone(),
        transport: target.transport.clone(),
        remote_branch: side.to_string(),
        set_upstream: false,
    };
    repo.push_no_verify(&side_target, &tip)
        .await
        .map_err(|e| (Some(tip.clone()), e))?;
    Ok(tip)
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// "After the worker" (subsection 1): the `finishing` writes, then
/// [`finish_job`].
async fn after_worker(sup: &mut Sup, sig: &Signals, lr: LoopResult, prep: &Prepared) -> Result<()> {
    let _backstop = Backstop::start(sup.hooks.after_worker_limit(), &sup.id, &sup.ctl);
    sup.pause_point("after_loop").await?;
    // The worker's group is dead; what it started elsewhere is ended
    // before the handoff and the worktree are read.
    sweep_leftovers(sup).await;
    // 1.
    let duration_ms = lr.duration.as_millis().min(u64::MAX as u128) as u64;
    sup.save(|s| {
        s.phase = Phase::Finishing;
        s.slot = None;
        s.finish_input = Some(FinishInput {
            worker_end: Some(lr.worker_end.clone()),
            exit_code: lr.exit_code,
            duration_ms: Some(duration_ms),
            error: lr.error.clone(),
            body: None,
            handoff_is_workers: false,
            recovered: false,
            succeeded: None,
        });
    })?;
    sup.slot_lock = None;
    // After the `finishing` write, so a supervisor lost during the call
    // leaves the worker's end on disk for recovery, which makes the call
    // again; and after the slot is given up, so the call does not hold it.
    end_gateway_job(sup).await;
    sup.pause_point("in_finishing").await?;
    // 2.
    let handoff_path = sup.worktree().join(HANDOFF_FILE);
    let (written, written_note) = read_handoff_file(&handoff_path);
    let compute = |error: Option<&str>| {
        let is_workers =
            error.is_none() && written.as_deref().is_some_and(|s| !s.trim().is_empty());
        let body = sup.handoff_body(
            written.as_deref(),
            error,
            written_note.as_deref(),
            lr.exit_code,
        );
        let body = match &lr.stop_note {
            Some(n) => cap(format!("{n}\n\n{body}")),
            None => body,
        };
        (body, is_workers)
    };
    let mut error = lr.error.clone();
    let (body, is_workers) = compute(error.as_deref());
    sup.save(|s| {
        if let Some(fi) = &mut s.finish_input {
            fi.body = Some(body.clone());
            fi.handoff_is_workers = is_workers;
        }
    })?;
    let mut removal_failed = false;
    match std::fs::symlink_metadata(&handoff_path) {
        Ok(m) if m.file_type().is_dir() => {
            if let Err(e) = std::fs::remove_dir_all(&handoff_path) {
                removal_failed = true;
                error = Some(match error {
                    Some(prev) => format!(
                        "{prev}; then removing the handoff directory {}: {e}",
                        handoff_path.display()
                    ),
                    None => format!(
                        "removing the handoff directory {}: {e}",
                        handoff_path.display()
                    ),
                });
            }
        }
        _ => {
            let _ = std::fs::remove_file(&handoff_path);
        }
    }
    sup.exit_point("after_handoff_removed");
    let mut shared_notes = Vec::new();
    let bad_watched = blocked_watched(sup).await;
    if bad_watched.is_none() {
        shared_notes.extend(gc::cache_dirs_warning(sup.worktree(), Some(&sup.spec)).await);
    }
    if bad_watched.is_none()
        && let (Ok(repo), Some(before)) = (
            Repo::open(&sup.spec.repo_root).await,
            prep.shared_before.as_ref(),
        )
        && let Ok(after) = Snapshot::take(&repo).await
    {
        if !after.warnings.is_empty() {
            shared_notes.push(format!(
                "Watched files that could not be read (not compared): {}",
                after.warnings.join("; ")
            ));
        }
        let changes = after.changes_since(before);
        if !changes.is_empty() {
            shared_notes.push(shared_state::report(&changes));
        }
        let recorded = after.record_only_since(before);
        if !recorded.is_empty() {
            shared_notes.push(shared_state::report_recorded(&recorded));
        }
        let removed = after.removed_since(before);
        if !removed.is_empty() {
            shared_notes.push(shared_state::report_removed(&removed));
        }
    }
    let (body, is_workers) = if removal_failed {
        compute(error.as_deref())
    } else {
        (body, is_workers)
    };
    sup.save(|s| {
        s.job.warnings.extend(shared_notes);
        s.shared_compared = true;
        if let Some(fi) = &mut s.finish_input {
            fi.error = error.clone();
            fi.body = Some(body.clone());
            fi.handoff_is_workers = is_workers;
        }
    })?;
    in_finishing_git_hook(sup);
    let tail = sup.handoff_body(
        written.as_deref(),
        None,
        written_note.as_deref(),
        lr.exit_code,
    );
    let tail = match &lr.stop_note {
        Some(n) => format!("{n}\n\n{tail}"),
        None => tail,
    };
    let succeeded = error.is_none();
    let args = FinishArgs {
        body,
        error,
        succeeded,
        exit_code: lr.exit_code,
        tail,
    };
    finish_job(sup, args, Some(sig), EndRule::Result).await?;
    Ok(())
}

/// The `in_finishing_git` test hook: stand in for a git command in flight,
/// a child in this process's group that inherits AUTOBAHN_SUPERVISOR, and
/// leave `index.lock` in the worktree's git directory, then die.
fn in_finishing_git_hook(sup: &Sup) {
    if !(cfg!(debug_assertions) && sup.hooks.exit_after.as_deref() == Some("in_finishing_git")) {
        return;
    }
    let argv = sup
        .hooks
        .sleep_command
        .clone()
        .unwrap_or_else(|| vec!["sleep".into(), "60".into()]);
    if let Ok(c) = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .spawn()
    {
        let _ = std::fs::write(sup.ctl.join("hook-sleep.pid"), c.id().to_string());
    }
    // The dead owner's git ran wherever the tree's `.git` pointed, so this
    // stand-in asks git too (debug builds only; recovery does not).
    if let Ok(out) = std::process::Command::new("git")
        .args(["rev-parse", "--git-path", "index.lock"])
        .current_dir(sup.worktree())
        .output()
    {
        let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !p.is_empty() {
            let _ = std::fs::write(sup.worktree().join(p), b"");
        }
    }
    sup.exit_point("in_finishing_git");
}

/// git reads `info/attributes` and `info/exclude` and blocks on a FIFO
/// until its own 300 s timeout, once per command. The one that is a FIFO or
/// device, if any; sets `git_blocked`. The file is in the user's
/// repository, so it is left as it is.
async fn blocked_watched(sup: &Sup) -> Option<String> {
    let bad = match Repo::open(&sup.spec.repo_root).await {
        Ok(repo) => shared_state::blocking_watched_file(&repo)
            .await
            .unwrap_or(None),
        Err(_) => None,
    };
    sup.git_blocked
        .store(bad.is_some(), std::sync::atomic::Ordering::Relaxed);
    bad
}

/// What [`finish_job`] needs from the worker's end.
struct FinishArgs {
    /// The handoff body the job releases with.
    body: String,
    /// The job's error so far.
    error: Option<String>,
    /// Whether the task goes to `review` (or `blocked`) as for a worker that
    /// succeeded.
    succeeded: bool,
    exit_code: Option<i32>,
    /// The worker's text and log tail, for a fallback handoff.
    tail: String,
}

/// How [`finish_job`] decides the job's end.
#[derive(Clone)]
enum EndRule {
    /// The result rule (`result_end`): a supervisor, or a recovery that ran
    /// `finish` from a `finish_input` the dead supervisor recorded (S9,
    /// S14 question 2), which adds `warning`.
    Result,
    /// A recovery that ran `finish` from a `finish_input` it recorded: the
    /// job ends from `kill_reason`, else `supervisor_lost` (S7).
    Recovered,
}

/// How [`finish_job`] ended.
#[derive(Debug, PartialEq, Eq)]
enum Ended {
    /// `done` is written.
    Done,
    /// The server gave no response before a push or a release; the job is
    /// left at its resume point for the next recovery (S2 step 5).
    Exit,
}

/// Why a job is released with no handoff: its worker never ran
/// (docs/design.md, "Attempt groups", section 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobOutcome {
    Canceled,
    NotStarted,
}

impl JobOutcome {
    fn as_str(self) -> &'static str {
        match self {
            JobOutcome::Canceled => "canceled",
            JobOutcome::NotStarted => "not_started",
        }
    }
}

/// What a release carries: a handoff once the worker ran, else why it did
/// not run.
#[derive(Clone, Copy)]
enum With<'a> {
    Handoff(&'a NewHandoff),
    NoRun(JobOutcome),
}

/// What [`Sup::release_checked_r`] did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Rel {
    Released,
    /// Not released: no token, the lease was lost, or the server refused.
    No,
    /// The server gave no response within the retry budget, or refused the
    /// token ([`lease::NoAnswer`]).
    NoResponse {
        token_refused: bool,
    },
}

impl Rel {
    /// For a [`Rel::NoResponse`], the [`lease::NoAnswer`] with `what` it
    /// returned with.
    fn no_answer(self, what: &str) -> Option<lease::NoAnswer> {
        match self {
            Rel::NoResponse { token_refused } => Some(lease::NoAnswer {
                error: what.to_string(),
                token_refused,
            }),
            _ => None,
        }
    }
}

/// Record that the server did not respond before `what`, and leave the job
/// at its resume point (S2 step 5).
fn exit_no_response(sup: &Sup, what: &str, e: impl Into<lease::NoAnswer>) -> Result<Ended> {
    let e: lease::NoAnswer = e.into();
    let head = format!(
        "{}; the next recovery retries",
        e.before(what, &sup.token_advice())
    );
    let w = format!("{head} ({e})");
    tracing::warn!("job {}: {w}", sup.id);
    sup.save(|s| {
        // The `supervisor_gone` notice reads it: a refused token is the
        // owner's to correct, so the notice says so. Without the error,
        // which may carry the server's URL or a proxy's body.
        s.token_refused = e.token_refused.then_some(head);
        s.job.warnings.push(w)
    })?;
    Ok(Ended::Exit)
}

/// The job's handoff `id`, from `list_handoffs`.
async fn handoff_by_id(tracker: &Tracker, task: &str, id: &str) -> Option<Handoff> {
    let v: Value = tracker
        .call("list_handoffs", json!({ "task": task, "limit": 20 }))
        .await
        .ok()?;
    let items: Vec<Handoff> = serde_json::from_value(v["items"].clone()).ok()?;
    items.into_iter().find(|h| h.id == id)
}

/// S2 found the job's own release already applied: record `released`, and
/// `job.handoff` and `job.code` from its handoff (`code`, when given, is
/// what this owner pushed).
async fn record_released(
    sup: &Sup,
    handoff_id: Option<String>,
    code: Option<CodeRef>,
    a: &FinishArgs,
) -> Result<()> {
    let h = match (&sup.tracker, &handoff_id) {
        (Some(t), Some(id)) => handoff_by_id(t, &sup.spec.task, id).await,
        _ => None,
    };
    let code = code.or_else(|| h.as_ref().and_then(|h| h.code.clone()));
    sup.save(|s| {
        s.finish_returned = true;
        s.released = true;
        s.job.code = code;
        s.job.handoff = h;
        s.job.error = a.error.clone();
        s.job.exit_code = a.exit_code;
        s.job.warnings.push(
            "the job's release had already been applied (an earlier try's response was lost)"
                .into(),
        );
    })
}

/// S3 step 2: write the handoff naming the side branch, unless one of the
/// three tests says not to. `Ok` holds the note for the job's error; `Err`
/// the server gave no response, or refused the token.
async fn side_handoff(
    sup: &Sup,
    target: &PushTarget,
    side: &str,
    commit: Option<&str>,
    body: &str,
) -> std::result::Result<String, lease::NoAnswer> {
    let Some(tracker) = sup.tracker.clone() else {
        return Ok("no handoff was written (no token)".into());
    };
    sup.pause_point("before_side_handoff")
        .await
        .map_err(|e| lease::NoAnswer::of(&e))?;
    let st = sup.st();
    let v: Value = match tracker
        .call(
            "get_task",
            json!({ "task": sup.spec.task, "detail": "full" }),
        )
        .await
    {
        Ok(v) => v,
        Err(e) if is_refusal(&e) => {
            return Ok(format!("no handoff names it: get_task was refused: {e:#}"));
        }
        Err(e) => return Err(lease::NoAnswer::of(&e)),
    };
    let who = lease::Who::of(&sup.id, &st);
    if let Some(why) = lease::side_handoff_skip(&v, &who, st.lease_lost.as_ref()) {
        return Ok(format!("no handoff was written: {why}"));
    }
    let lost = st
        .lease_lost
        .as_ref()
        .map(|l| l.describe())
        .unwrap_or_default();
    let at = commit.unwrap_or("(not pushed)");
    let h = NewHandoff {
        body: cap(format!(
            "**The job's lease was lost ({lost}); the worker's output is on `{}/{side}` at \
             {at}** (job {}). The task branch was not changed.\n\n{body}",
            target.remote, sup.id
        )),
        code: commit.map(|c| CodeRef {
            repo: target.url.clone(),
            branch: Some(side.to_string()),
            commit: c.to_string(),
        }),
        agent: Some(sup.agent.clone()),
    };
    let mut args = serde_json::to_value(&h).unwrap_or_default();
    args["task"] = json!(sup.spec.task);
    match tracker.call::<Value>("write_handoff", args).await {
        Ok(_) => {
            sup.exit_point("after_side_handoff");
            let _ = sup.save(|s| s.handoff_written = true);
            Ok("a handoff names the side branch".into())
        }
        Err(e) if is_refusal(&e) => Ok(format!(
            "the handoff naming the side branch was refused: {e:#}"
        )),
        Err(e) => Err(lease::NoAnswer::of(&e)),
    }
}

/// S3: the lease is lost. Commit what the worker left, push it to the side
/// branch, write the handoff naming it (S3 step 2), and record the job's
/// error and code. Releases nothing.
async fn side_path(sup: &Sup, target: &PushTarget, a: &FinishArgs) -> Result<Ended> {
    let side = side_branch_name(target, &sup.id);
    let st = sup.st();
    let lost = st
        .lease_lost
        .as_ref()
        .map(|l| l.describe())
        .unwrap_or_else(|| "the lease was lost".into());
    let mut notes: Vec<String> = Vec::new();
    let mut commit = None;
    let mut pushed = false;
    if sup.git_blocked.load(std::sync::atomic::Ordering::Relaxed) {
        notes.push("no git command was run, so nothing was pushed".into());
    } else if sup.spec.no_push {
        notes.push("the job was dispatched with no_push, so nothing was pushed".into());
    } else {
        match push_side_branch(sup, target, &side).await {
            Ok(c) => {
                commit = Some(c);
                pushed = true;
            }
            Err((c, e)) => {
                commit = c;
                notes.push(format!("the side branch push failed: {e:#}"));
            }
        }
        let (c, p) = (commit.clone(), pushed);
        sup.save(|s| {
            s.side_branch = Some(SideBranch {
                remote_branch: side.clone(),
                commit: c,
                pushed: p,
            })
        })?;
    }
    let pushed_commit = commit.as_deref().filter(|_| pushed);
    match side_handoff(sup, target, &side, pushed_commit, &a.body).await {
        Ok(n) => notes.push(n),
        Err(e) => return exit_no_response(sup, "the side-branch handoff", &e),
    }
    let code = pushed_commit.map(|c| CodeRef {
        repo: target.url.clone(),
        branch: Some(side.clone()),
        commit: c.to_string(),
    });
    let where_ = match pushed_commit {
        Some(c) => format!("the worker's output is on {}/{side} at {c}", target.remote),
        None => format!(
            "the worker's output is in worktree {} on {}",
            sup.worktree().display(),
            sup.machine()
        ),
    };
    let msg = format!(
        "the job's lease was lost ({lost}); {where_}; {}",
        notes.join("; ")
    );
    let error = match &a.error {
        Some(prev) => format!("{prev}; {msg}"),
        None => msg,
    };
    tracing::warn!("job {}: {error}", sup.id);
    sup.save(|s| {
        s.finish_returned = true;
        s.job.code = code;
        s.job.error = Some(error.clone());
        s.job.exit_code = a.exit_code;
    })?;
    Ok(Ended::Done)
}

/// `finish` (commit and push), S2, the release, the fallback, the attempt,
/// `uploading`, the cleanup and the upload, for a supervisor after its
/// worker and for a recovery resumed from `finishing` with
/// `finish_returned` false (S9).
async fn finish_job(
    sup: &mut Sup,
    a: FinishArgs,
    sig: Option<&Signals>,
    rule: EndRule,
) -> Result<Ended> {
    let target = sup.st().push_target.context("no push target")?;
    let base_commit = sup.st().job.base_commit;
    let secure = sup.secure().context("no token")?;
    let tracker = secure.tracker.clone();
    let bad_watched = blocked_watched(sup).await;
    let error = a.error.clone();
    // S2 before the push.
    let mut ended = None;
    if sup.st().lease_lost.is_some() {
        ended = Some(side_path(sup, &target, &a).await?);
    } else if bad_watched.is_none() {
        match secure.run(&format!("job {} pushing", sup.id), true).await {
            lease::Secured::Go => {}
            lease::Secured::Released { handoff_id } => {
                record_released(sup, handoff_id, None, &a).await?;
                ended = Some(Ended::Done);
            }
            lease::Secured::Lost(_) => ended = Some(side_path(sup, &target, &a).await?),
            lease::Secured::NoResponse(_) if sup.hooks.stage1_keep_release => {}
            lease::Secured::NoResponse(e) => return exit_no_response(sup, "the push", &e),
        }
    }
    if ended == Some(Ended::Exit) {
        return Ok(Ended::Exit);
    }
    if ended.is_none() {
        let after_push = || sup.exit_point("after_push");
        let after_release = || sup.exit_point("after_release_call");
        let fhooks = FinishHooks {
            release_response_lost: sup.hooks.release_response_lost,
            push_error_after_push: sup.hooks.push_error_after_push,
            after_push: Some(&after_push),
            after_release: Some(&after_release),
        };
        let pushed = if let Some(why) = &bad_watched {
            Err(dispatch::FinishError {
                err: anyhow!(
                    "{why}; no git command was run and the worktree is kept. Remove or \
                     replace the file in the repository's git directory"
                ),
                at: dispatch::FinishFail::BeforePush,
            })
        } else {
            dispatch::finish(
                sup.worktree(),
                &sup.spec.repo_root,
                &sup.hooks_dir(),
                sup.spec.worker_config.attribution_line().as_deref(),
                &sup.spec.task,
                target.clone(),
                &base_commit,
                &side_branch_name(&target, &sup.id),
                !sup.spec.no_push,
                sup.spec.sandbox.as_ref(),
                sup.bundle_push().as_ref(),
                &fhooks,
            )
            .await
        };
        // S2 before the release.
        let finished = match pushed {
            Err(fe) => Err(Some(fe)),
            Ok(p) => {
                let mut tries = 0;
                loop {
                    tries += 1;
                    match secure.run(&format!("job {} releasing", sup.id), true).await {
                        lease::Secured::Go => {}
                        lease::Secured::Released { handoff_id } => {
                            record_released(sup, handoff_id, Some(p.code.clone()), &a).await?;
                            break Err(None);
                        }
                        lease::Secured::Lost(_) => {
                            if side_path(sup, &target, &a).await? == Ended::Exit {
                                return Ok(Ended::Exit);
                            }
                            break Err(None);
                        }
                        lease::Secured::NoResponse(e) if sup.hooks.stage1_keep_release => {
                            keep_release_as_stage1(sup, &a, &p, &e.error)?;
                            break Err(None);
                        }
                        lease::Secured::NoResponse(e) => {
                            return exit_no_response(sup, "the release", &e);
                        }
                    }
                    let r = dispatch::release_after_finish(
                        &tracker,
                        &sup.spec.task,
                        &sup.agent,
                        a.body.clone(),
                        a.succeeded,
                        sup.is_experiment(),
                        lost_state(&sup.st().prior_state),
                        p.code.clone(),
                        p.push_note.clone(),
                        &lease::release_note(&sup.id),
                        &fhooks,
                    )
                    .await;
                    match r {
                        // A release sent with no response is not sent again:
                        // S2 runs again and its classification says whether
                        // it was applied (S2 step 4).
                        Err(fe)
                            if matches!(fe.at, FinishFail::Release { .. })
                                && !is_refusal(&fe.err)
                                && !fhooks.release_response_lost
                                && tries < 3 =>
                        {
                            if is_unreachable(&fe.err) {
                                return exit_no_response(sup, "the release", &fe.err);
                            }
                            continue;
                        }
                        r => break r.map_err(Some),
                    }
                }
            }
        };
        match finished {
            Err(None) => {}
            Ok(f) => {
                sup.save(|s| {
                    s.finish_returned = true;
                    s.job.code = Some(f.code);
                    s.job.handoff = f.handoff;
                    s.job.warnings.extend(f.push_note);
                    s.job.warnings.extend(f.park_note);
                    s.job.error = error.clone();
                    s.job.exit_code = a.exit_code;
                    s.released = true;
                })?;
            }
            Err(Some(fe)) => {
                if fallback(sup, &a, &target, fe, &secure).await? == Ended::Exit {
                    return Ok(Ended::Exit);
                }
            }
        }
    }
    sup.exit_point("after_released");
    // 4.
    let st = sup.st();
    let fi = st.finish_input.clone().unwrap_or_default();
    let diff = if sup.git_blocked.load(std::sync::atomic::Ordering::Relaxed) {
        None
    } else {
        dispatch::worktree_diff(
            sup.worktree(),
            &sup.spec.repo_root,
            &sup.hooks_dir(),
            &st.job.base_commit,
            sup.profile(),
        )
        .await
    };
    let key = format!("{}-{}", sup.id, now_nanos());
    let (attempt, notes) = sup.new_attempt(
        &st.job,
        &fi,
        st.job.code.clone(),
        st.job.handoff.as_ref(),
        diff,
        key,
    );
    let pending = sup.pending_attempt();
    if let Err(e) = dispatch::write_pending(&pending, &sup.spec.server, &attempt) {
        tracing::warn!("could not save {}: {e:#}", pending.display());
    }
    // 5.
    sup.save_point(Phase::Uploading, |s| s.job.warnings.extend(notes))?;
    sup.pause_point("in_uploading").await?;
    // 6. A `no_push` job whose worker changed the worktree keeps it: what
    // the worker left was not pushed anywhere.
    let unpushed = sup.spec.no_push
        && attempt
            .diff
            .as_deref()
            .is_some_and(|d| !d.trim().is_empty());
    if st.job.error.is_none() && !unpushed {
        let cleaned = remove_job_worktree(&sup.spec).await;
        sup.save(|s| s.job.cleaned_up = cleaned)?;
    }
    // 7.
    let r = sup.upload(&attempt, UploadMode::InJob).await;
    sup.exit_point("after_pending_removed");
    // 8. Build output and worker scratch; the attempt is in the pending
    // file or on the server, and the files it was built from stay.
    let mut gc_notes = job_end_cleanup(sup).await;
    gc_notes.extend(forget_group_branch(sup).await);
    let seen = sig.and_then(|g| g.seen_in.lock().ok().and_then(|s| s.clone()));
    sup.save(|s| {
        s.job.warnings.extend(gc_notes);
        match r {
            Ok(a) => s.job.attempt = Some(a),
            Err(e) => s
                .job
                .warnings
                .push(format!("the attempt was not recorded on the server: {e:#}")),
        }
        if let (Some(name), Some(phase)) = (s.stopped_by.clone(), seen) {
            let from = s
                .stopped_by_sender
                .as_ref()
                .map(|x| format!(" from {}", x.describe()))
                .unwrap_or_default();
            s.job.warnings.push(format!(
                "got {name}{from} in phase {phase} and finished anyway"
            ));
        }
        let end = match rule {
            EndRule::Result => result_end(&s.job.error, &s.finish_input),
            EndRule::Recovered => recovered_end(s),
        };
        finish_done(s, end, None);
    })?;
    Ok(Ended::Done)
}

/// The start of the warning a recovery adds when `whoami` gets no response.
const WHOAMI_WARNING: &str = "the server did not respond to whoami";

/// The start of the warning a recovery adds when the server refuses the
/// token for `whoami` (HTTP 401).
const WHOAMI_REFUSED: &str = "the server refused the token for whoami";

/// Record that `whoami` got no answer the recovery can act on (`e`), and
/// leave the job for the next recovery (S2 step 5): one warning in place of
/// the earlier ones of either kind, and the refused token, or none, for the
/// `supervisor_gone` notice (AB-4042).
fn exit_whoami(sup: &Sup, e: &anyhow::Error) -> Result<()> {
    let e = lease::NoAnswer::of(e);
    let head = if e.token_refused {
        format!(
            "{WHOAMI_REFUSED} (HTTP 401); {}; the next recovery retries",
            sup.token_advice()
        )
    } else {
        format!("{WHOAMI_WARNING}; the next recovery retries")
    };
    let w = format!("{head} ({e})");
    tracing::warn!("job {}: {w}", sup.id);
    sup.save(|s| {
        s.job
            .warnings
            .retain(|x| !x.starts_with(WHOAMI_WARNING) && !x.starts_with(WHOAMI_REFUSED));
        s.job.warnings.push(w);
        s.token_refused = e.token_refused.then_some(head);
    })
}

/// The end of a job whose `finish_input` recovery wrote (S7): `timed_out`,
/// `canceled` or `terminated` from `kill_reason`, else `supervisor_lost`. The job is
/// failed whatever `finish` returned.
fn recovered_end(s: &State) -> End {
    match s.kill_reason.as_deref() {
        Some("timed_out") => End::TimedOut,
        Some("canceled") => End::Canceled,
        Some("terminated") => End::Terminated,
        _ => End::SupervisorLost,
    }
}

/// Step 3 after `finish` failed: record what was pushed, then the fallback
/// release (under S2) with a handoff saying what happened.
async fn fallback(
    sup: &Sup,
    a: &FinishArgs,
    target: &PushTarget,
    fe: dispatch::FinishError,
    secure: &lease::Secure,
) -> Result<Ended> {
    let error = &a.error;
    let mut pushed: Option<CodeRef> = None;
    let mut check = None;
    // Where the push went: the task branch, or the side branch when the
    // worker's head did not fast-forward it.
    let target = match &fe.at {
        FinishFail::Push { target: t, .. } => PushTarget::clone(t),
        FinishFail::Release { code, .. } => PushTarget {
            remote_branch: code.branch.clone().unwrap_or(target.remote_branch.clone()),
            ..target.clone()
        },
        FinishFail::BeforePush => target.clone(),
    };
    let mut push_note = None;
    match &fe.at {
        FinishFail::Release { code, push_note: n } => {
            pushed = Some(code.clone());
            push_note = n.clone();
        }
        FinishFail::Push { tip, .. } => {
            let c = check_pushed(sup, sup.bundle_push().as_ref(), &target, tip).await;
            if c == PushCheck::Made {
                pushed = Some(CodeRef {
                    repo: target.url.clone(),
                    branch: Some(target.remote_branch.clone()),
                    commit: tip.clone(),
                });
            }
            check = Some((c, tip.clone()));
        }
        FinishFail::BeforePush => {}
    }
    let msg = match error {
        Some(prev) => format!("{prev}; then {:#}", fe.err),
        None => format!("{:#}", fe.err),
    };
    sup.save(|s| {
        s.finish_returned = true;
        s.job.code = pushed.clone();
        s.job.error = Some(msg.clone());
        s.job.exit_code = a.exit_code;
        s.push_check = check.as_ref().map(|(c, _)| c.as_str().to_string());
        s.job.warnings.extend(push_note.clone());
    })?;
    sup.exit_point("after_finish_error");
    let tail = &a.tail;
    let fallback = match &pushed {
        Some(c) => NewHandoff {
            body: cap(format!(
                "**The worker's output was pushed to `{}/{}` at {}, but the task was not \
                 released by the job:** {}\n\nIts worktree is {} on {}.\n\n{tail}",
                target.remote,
                target.remote_branch,
                c.commit,
                truncated(&msg, 2048),
                sup.worktree().display(),
                sup.machine(),
            )),
            code: Some(c.clone()),
            agent: Some(sup.agent.clone()),
        },
        None => {
            let maybe = match &check {
                Some((PushCheck::Failed, tip)) => format!(
                    "The push may have reached `{}/{}` at {tip}; checking it failed.\n\n",
                    target.remote, target.remote_branch
                ),
                _ => String::new(),
            };
            NewHandoff {
                body: cap(format!(
                    "**The worker's output could not be pushed:** {}\n\n{maybe}Its \
                     worktree is {} on {}.\n\n{tail}",
                    truncated(&msg, 2048),
                    sup.worktree().display(),
                    sup.machine(),
                )),
                code: sup.spec.base_code.clone(),
                agent: Some(sup.agent.clone()),
            }
        }
    };
    let fallback_state = lost_state(&sup.st().prior_state).to_string();
    let mut released = false;
    let mut extra: Vec<String> = Vec::new();
    if sup.st().lease_lost.is_some() {
        extra.push("the fallback release was not made: the lease was lost".into());
    } else {
        let mut first = true;
        loop {
            match secure.run(&format!("job {} releasing", sup.id), true).await {
                lease::Secured::Go => {}
                lease::Secured::Released { .. } => {
                    released = true;
                    break;
                }
                lease::Secured::Lost(l) => {
                    extra.push(format!(
                        "the fallback release was not made: the lease was lost: {}",
                        l.describe()
                    ));
                    break;
                }
                lease::Secured::NoResponse(e) => {
                    return exit_no_response(sup, "the fallback release", &e);
                }
            }
            let r = if first && sup.hooks.fallback_release_no_response {
                Err(anyhow!("fallback release not sent (test hook)"))
            } else {
                secure
                    .tracker
                    .call::<Value>(
                        "release_task",
                        json!({
                            "task": sup.spec.task,
                            "state": fallback_state,
                            "handoff": fallback,
                            "note": lease::release_note(&sup.id),
                            "job": sup.id,
                        }),
                    )
                    .await
            };
            match r {
                Ok(_) => {
                    sup.exit_point("after_release_call");
                    released = true;
                    break;
                }
                Err(e) if is_refusal(&e) => {
                    extra.push(format!("the fallback release was refused: {e:#}"));
                    break;
                }
                Err(e) if is_unreachable(&e) => {
                    return exit_no_response(sup, "the fallback release", &e);
                }
                // Sent with no response: classify again (S2 step 4).
                Err(e) if !first => {
                    extra.push(format!("the fallback release failed: {e:#}"));
                    break;
                }
                Err(_) => first = false,
            }
        }
    }
    sup.save(|s| {
        s.released = released;
        if !extra.is_empty() {
            let prev = s.job.error.take().unwrap_or_default();
            s.job.error = Some(format!("{prev}; {}", extra.join("; ")));
        }
    })?;
    Ok(Ended::Done)
}

/// The `stage1_keep_release` test hook: what a stage-1 supervisor left when
/// its release ran out of budget. It writes `release.pending.json` and the
/// job's error as stage 1 did, and the job goes on to its attempt.
fn keep_release_as_stage1(sup: &Sup, a: &FinishArgs, p: &dispatch::Pushed, e: &str) -> Result<()> {
    let st = sup.st();
    let state = if a.error.is_none() {
        crate::experiment::success_state(&a.body, sup.is_experiment())
    } else {
        lost_state(&st.prior_state)
    };
    let fi = st.finish_input.clone().unwrap_or_default();
    let pending = PendingRelease {
        server: sup.spec.server.clone(),
        worker: sup.spec.worker.clone(),
        task: sup.spec.task.clone(),
        job: sup.id.clone(),
        worker_actor: st.worker_actor.clone(),
        state: state.to_string(),
        handoff: NewHandoff {
            body: a.body.clone(),
            code: Some(p.code.clone()),
            agent: Some(sup.agent.clone()),
        },
        workers_handoff: fi.handoff_is_workers,
        worker_succeeded: a.error.is_none(),
    };
    let path = sup.ctl.join(pending_release_name(sup.st().role.is_some()));
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&pending)?)?;
    std::fs::rename(&tmp, &path)?;
    let msg = format!(
        "{e}; the release into {state} and its handoff are kept in {}, and sent by a \
         running client, or when a client next starts",
        path.display()
    );
    sup.save(|s| {
        s.finish_returned = true;
        s.job.code = Some(p.code.clone());
        s.job.warnings.extend(p.push_note.clone());
        s.job.error = Some(match &a.error {
            Some(prev) => format!("{prev}; then {msg}"),
            None => msg.clone(),
        });
        s.job.exit_code = a.exit_code;
    })
}

/// Remove the job's build output and worker scratch (`gc::clean_scratch`)
/// when the job ends. Returns warnings: what could not be removed, and that
/// a kept worktree stays until the sweep's retention.
async fn job_end_cleanup(sup: &Sup) -> Vec<String> {
    let build_dirs = sup
        .spec
        .build_dirs
        .clone()
        .unwrap_or_else(|| crate::config::GcConfig::default().build_dirs());
    let use_git = !sup.git_blocked.load(std::sync::atomic::Ordering::Relaxed);
    let items = gc::clean_scratch(
        &sup.id,
        &sup.spec.job_dir,
        &build_dirs,
        false,
        use_git,
        false,
        Some(&sup.spec),
    )
    .await;
    let mut notes: Vec<String> = items
        .iter()
        .filter(|i| i.action == gc::Action::Kept)
        .map(|i| format!("{}: {}", i.path.display(), i.reason))
        .collect();
    if use_git {
        notes.extend(gc::build_output_unsearched(sup.worktree(), Some(&sup.spec)).await);
    }
    if let Some(sb) = &sup.spec.sandbox {
        notes.extend(crate::sandbox::refusals_warning(&sup.ctl));
        notes.extend(crate::sandbox::cleanup_job(sb));
    }
    if let Some(b) = sup.bundle_push() {
        notes.extend(b.cleanup());
    }
    let freed: u64 = items
        .iter()
        .filter(|i| i.action == gc::Action::Removed)
        .filter_map(|i| i.bytes)
        .sum();
    if freed > 0 {
        tracing::info!(
            "job {}: removed {} of build output and scratch",
            sup.id,
            gc::human(freed)
        );
    }
    if sup.worktree().exists() {
        notes.push(format!(
            "the worktree {} is kept; `autobahn-client gc` and the client's hourly sweep remove it \
             after [gc] worktree_retention_days (default {}) if it has no uncommitted change and \
             no commit missing from every remote",
            sup.worktree().display(),
            crate::config::DEFAULT_WORKTREE_RETENTION_DAYS
        ));
    }
    notes
}

/// For a job of an attempt group whose work is pushed: detach a kept
/// worktree's HEAD, and delete the job's local branch and its
/// remote-tracking ref, so that `git branch -a` in the shared repository does
/// not show a later job of the group this one's work. A `git fetch` brings
/// the ref back (docs/design.md, "Attempts are not independent"). A branch
/// whose tip was not pushed is kept. Returns warnings.
async fn forget_group_branch(sup: &Sup) -> Option<String> {
    let st = sup.st();
    let spec = &sup.spec;
    if st.group.is_none()
        || spec.branch.is_empty()
        || sup.git_blocked.load(std::sync::atomic::Ordering::Relaxed)
    {
        return None;
    }
    let pushed: Vec<String> = st
        .job
        .code
        .iter()
        .map(|c| c.commit.clone())
        .chain(
            st.side_branch
                .iter()
                .filter(|b| b.pushed)
                .filter_map(|b| b.commit.clone()),
        )
        .collect();
    if pushed.is_empty() {
        return None;
    }
    let r: Result<()> = async {
        let repo = Repo::open(&spec.repo_root).await?;
        let local = format!("refs/heads/{}", spec.branch);
        let tip = repo
            .git(&["rev-parse", "--verify", "--quiet", &local])
            .await
            .ok();
        if let Some(t) = &tip {
            if !pushed.contains(t) {
                bail!("its tip {t} was not pushed");
            }
            if spec.worktree.exists() {
                let common = shared_state::common_dir(&repo).await?;
                crate::git::detach_job_head(
                    &spec.worktree,
                    &common,
                    sup.profile(),
                    &spec.branch,
                    t,
                )
                .await?;
            }
            shared_state::delete_job_branch(&repo, &spec.branch).await?;
            shared_state::forget_job_branch(&repo, &spec.branch).await;
        }
        let tracking = format!("refs/remotes/{}/{}", spec.remote, spec.branch);
        if repo
            .git(&["show-ref", "--verify", "--quiet", &tracking])
            .await
            .is_ok()
        {
            repo.git(&["update-ref", "-d", &tracking]).await?;
        }
        Ok(())
    }
    .await;
    r.err()
        .map(|e| format!("the local branch {} is kept: {e:#}", spec.branch))
}

/// The result rule: `succeeded` if `error` is null; otherwise the worker's
/// end if it is not `succeeded`; otherwise `failed`.
fn result_end(error: &Option<String>, fi: &Option<FinishInput>) -> End {
    if error.is_none() {
        return End::Succeeded;
    }
    match fi.as_ref().and_then(|f| f.worker_end.clone()) {
        Some(e) if e != End::Succeeded => e,
        _ => End::Failed,
    }
}

/// Remove a pushed job's worktree and local branch, skipping parts already
/// gone. Returns whether both are gone.
async fn remove_job_worktree(spec: &Spec) -> bool {
    let Ok(repo) = Repo::open(&spec.repo_root).await else {
        return false;
    };
    let ok = dispatch::remove_worktree_parts(&repo, &spec.worktree, &spec.branch)
        .await
        .is_ok();
    if ok {
        shared_state::forget_job_branch(&repo, &spec.branch).await;
    }
    ok
}

// ---------------------------------------------------------------------------
// Recovery (subsection 2).

async fn recover_main(layout: Layout, id: String, payload: Payload) -> Result<()> {
    let mut sup = load(layout, &id, &payload)?;
    sup.recovery = true;
    // The recovery process upgrades a schema-1 file itself: a stage-1
    // finder writes schema 1 and then starts recovery with `current_exe()`,
    // which after an upgrade is this binary (S11).
    let upgraded = {
        let mut st = sup.state.lock().unwrap_or_else(|e| e.into_inner());
        st.upgrade_schema()
    };
    let st = sup.st();
    let from = st
        .recovering_from
        .clone()
        .unwrap_or_else(|| st.phase.clone());
    if upgraded || st.lost_phase.is_none() {
        let f = from.clone();
        sup.save(|s| {
            if s.lost_phase.is_none() {
                s.lost_phase = Some(f);
            }
        })?;
    }
    // An earlier owner's refused token is not this recovery's: it is set
    // again if this one stops on a 401, so a recovery that dies, or stops
    // for another reason, leaves no stale advice in the notice (AB-4042).
    if st.token_refused.is_some() {
        sup.save(|s| s.token_refused = None)?;
    }
    // A recovery that got a signal while it watched writes `kill_reason =
    // terminated` before it kills the worker, then runs the stop path, which
    // writes `stopping`. If it died in between, the job is still at
    // `running`: finish the stop it started (S24), so the worker's output
    // goes to the side branch and the task to its lost state, as for a
    // stopped worker, and the job does not go to `review`.
    let from = if from == Phase::Running && st.kill_reason.as_deref() == Some("terminated") {
        sup.save_point(Phase::Stopping, |_| {})?;
        Phase::Stopping
    } else {
        from
    };
    let st = sup.st();
    let lost_phase = st.lost_phase.clone().unwrap_or_else(|| from.clone());
    let dead_pid = st.owner.as_ref().map(|o| o.pid).unwrap_or(0);
    let limit_note = after_worker_limit_note(&sup.ctl);
    // 1. The dead owner's leftover processes.
    if let Some(o) = &st.owner
        && (o.kind == "supervisor" || o.kind == "recovery")
        && o.pid != std::process::id() as i32
    {
        let (pid, jid, start) = (o.pid, id.clone(), o.start.clone());
        let r =
            tokio::task::spawn_blocking(move || procs::kill_owner_group(pid, start.as_ref(), &jid))
                .await
                .unwrap_or_default();
        if !r.left.is_empty() {
            sup.save(|s| {
                s.job.warnings.push(format!(
                    "recovery could not read or kill processes {:?} of the dead owner's group",
                    r.left
                ))
            })?;
        }
    }
    sup.save(|s| s.owner = Some(me("recovery")))?;
    // S5 step 5: handlers for SIGTERM, SIGINT and SIGHUP. Outside the watch
    // a signal is recorded and recovery goes on.
    let mut sig = Signals::install(sup.state.clone(), sup.ctl.clone())?;
    if from != Phase::Running {
        sig.record_only(&sup.state, &sup.ctl);
    }
    sup.pause_point("before_kill").await?;
    // 2. The worker's group: killed here when a stop was requested (resumed
    // from `stopping`) or a `cancel` file exists, and for a worker that has
    // already ended. A worker resumed from `running` is watched instead (S6).
    let mut written = (None, None);
    if let Some(w) = st.worker.clone() {
        let cancel = sup.cancel_requested();
        if from == Phase::Running && cancel {
            sup.save(|s| {
                if s.kill_reason.is_none() {
                    s.kill_reason = Some("canceled".into());
                }
            })?;
        }
        if from != Phase::Running || cancel {
            kill_worker(&sup, &w, from != Phase::Running).await?;
            sweep_leftovers(&sup).await;
            // From `stopping`, `recover_stopping` makes the call after the
            // release.
            if from != Phase::Stopping {
                end_gateway_job(&sup).await;
            }
            sup.exit_point("after_kill");
        }
        if from != Phase::Running
            && st
                .finish_input
                .as_ref()
                .and_then(|f| f.body.as_ref())
                .is_none()
        {
            written = read_handoff_file(&sup.worktree().join(HANDOFF_FILE));
        }
    }
    if from != Phase::Running {
        sup.save(|s| s.slot = None)?;
    }
    // 3. The task lock, waited for up to 60 s.
    let mut task_locked = sup.task_lock.is_some();
    if !task_locked {
        let path = sup.layout.task_lock(&sup.spec.task);
        for _ in 0..600 {
            if let Ok(Some(l)) = procs::try_lock(&path) {
                sup.task_lock = Some(l);
                task_locked = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    if !task_locked {
        // Another owner of the task may exist in this state directory.
        let lost = jobfiles::LeaseLost {
            reason: Some("another owner holds the task lock".into()),
            ..jobfiles::LeaseLost::default()
        };
        sup.save(|s| {
            if s.lease_lost.is_none() {
                s.lease_lost = Some(lost);
            }
        })?;
    }
    // 4. The token.
    let mut no_token = None;
    // The server gave no response to whoami for a worker that must be
    // watched: watch it with the tracker kept, then ask again.
    let mut whoami_again = false;
    if let Some(t) = &sup.tracker {
        match t.call::<Value>("whoami", json!({})).await {
            Ok(v) if v["actor"]["display"].as_str() == Some(st.worker_actor.as_str()) => {}
            Ok(v) => {
                no_token = Some(format!(
                    "the token's actor is {}, not {}",
                    v["actor"]["display"].as_str().unwrap_or("unknown"),
                    st.worker_actor
                ))
            }
            Err(e) if is_refusal(&e) => no_token = Some(format!("whoami failed: {e:#}")),
            // The server does not respond: leave the job for the next
            // recovery (S2 step 5), unless a worker must be watched first.
            Err(e) if from != Phase::Running => {
                exit_whoami(&sup, &e)?;
                // No release can be made now, so the call delays none, and the
                // endpoint does not wait for the server to come back.
                if from == Phase::Stopping && st.worker.is_some() {
                    end_gateway_job(&sup).await;
                }
                return Ok(());
            }
            Err(e) => {
                let why = if is_unauthorized(&e) {
                    "the server refused the token for whoami (HTTP 401)"
                } else {
                    "the server did not respond to whoami"
                };
                tracing::warn!("job {id}: {why}; watching the worker first ({e:#})");
                whoami_again = true;
            }
        }
    } else {
        no_token = Some("no token for the worker".into());
    }
    if no_token.is_some() {
        sup.tracker = None;
    }
    let mut did: Vec<String> = Vec::new();
    if let Some(r) = &no_token {
        did.push(format!("recovery ran without the server ({r})"));
    }
    let mut from = from;
    // `running`: watch the worker, then S7.
    if from == Phase::Running {
        let w = st.worker.clone();
        let mut observed = None;
        if let Some(w) = &w {
            let watched = sig.race(watch_worker(&mut sup, w)).await;
            match watched {
                Err(name) => {
                    // A signal while watching: the worker-stage stop path.
                    // The reason is written before the first kill (S6).
                    sup.save(|s| {
                        if s.kill_reason.is_none() {
                            s.kill_reason = Some("terminated".into());
                        }
                        if s.stopped_by.is_none() {
                            s.stopped_by = Some(name.to_string());
                        }
                    })?;
                    kill_worker(&sup, w, false).await?;
                    let prep = Prepared {
                        push_target: sup.st().push_target.clone(),
                        ..Prepared::default()
                    };
                    let mut gate = Gate::default();
                    return stop(&mut sup, &sig, Stage::Worker, name, &mut gate, &prep).await;
                }
                Ok(r) => observed = r?,
            }
            sig.record_only(&sup.state, &sup.ctl);
            // S6 step 3: what is left of the worker's group.
            let killed = kill_worker(&sup, w, false).await?;
            if !killed.is_empty() {
                let list: Vec<String> = killed
                    .iter()
                    .map(|(p, exe)| match exe {
                        Some(e) => format!("pid {p} ({e})"),
                        None => format!("pid {p}"),
                    })
                    .collect();
                let n = format!(
                    "recovery killed processes the worker left in its group after it exited: {}",
                    list.join(", ")
                );
                tracing::warn!("job {id}: {n}");
                sup.save(|s| s.job.warnings.push(n))?;
            }
            sweep_leftovers(&sup).await;
        } else {
            sig.record_only(&sup.state, &sup.ctl);
        }
        record_finish_input(&sup, &lost_phase, dead_pid, observed)?;
        // After `finish_input` is written, as in `after_worker`.
        if w.is_some() {
            end_gateway_job(&sup).await;
        }
        sup.exit_point("after_finish_input");
        from = Phase::Finishing;
        if whoami_again && let Some(t) = &sup.tracker {
            match t.call::<Value>("whoami", json!({})).await {
                Ok(v) if v["actor"]["display"].as_str() == Some(st.worker_actor.as_str()) => {}
                Ok(v) => {
                    no_token = Some(format!(
                        "the token's actor is {}, not {}",
                        v["actor"]["display"].as_str().unwrap_or("unknown"),
                        st.worker_actor
                    ))
                }
                Err(e) if is_refusal(&e) => no_token = Some(format!("whoami failed: {e:#}")),
                // Still no response: the job stays at `recovering_from =
                // finishing` for the next recovery (S2 step 5).
                Err(e) => {
                    exit_whoami(&sup, &e)?;
                    return Ok(());
                }
            }
            if let Some(r) = &no_token {
                sup.tracker = None;
                did.push(format!("recovery ran without the server ({r})"));
            }
        }
    }
    let st = sup.st();
    let fr = st.finish_returned;
    if st.kill_reason.is_some() && from != Phase::Finishing {
        did.push("killed processes of the worker's group".into());
    }
    let mut attempt_id: Option<String> = None;
    let mut warnings: Vec<String> = Vec::new();
    let outcome_known;
    match &from {
        Phase::Dispatching => {
            outcome_known = false;
            let claimed = match &sup.tracker {
                Some(t) => match t
                    .call::<Value>(
                        "get_task",
                        json!({ "task": sup.spec.task, "detail": "full" }),
                    )
                    .await
                {
                    Ok(v) => {
                        lease::classify(&v, &lease::Who::of(&id, &st)) != lease::Class::NoClaim
                    }
                    Err(_) => true,
                },
                None => false,
            };
            let _ = std::fs::remove_dir_all(sup.layout.job_dir(&id));
            if claimed {
                sup.pause_point("recovery_before_dispatching_release")
                    .await?;
                let (r, what) = sup
                    .release_checked_r(
                        release_state(&st.prior_state),
                        Some("dispatch died before the supervisor started".into()),
                        With::NoRun(JobOutcome::NotStarted),
                    )
                    .await;
                if let Some(e) = r.no_answer(&what) {
                    exit_no_response(&sup, "the release", e)?;
                    return Ok(());
                }
                did.push(what);
            } else {
                did.push("found no claim by the job, so released nothing".into());
            }
        }
        Phase::Queued | Phase::Starting => {
            outcome_known = false;
            if from == Phase::Starting {
                let spec = &sup.spec;
                let _ = failed_start_cleanup(&spec.repo_root, &spec.worktree, &spec.branch).await;
            }
            let (r, what) = sup
                .release_checked_r(
                    release_state(&st.prior_state),
                    Some(format!("the supervisor died in phase {lost_phase}")),
                    With::NoRun(JobOutcome::NotStarted),
                )
                .await;
            if let Some(e) = r.no_answer(&what) {
                exit_no_response(&sup, "the release", e)?;
                return Ok(());
            }
            did.push(what);
        }
        Phase::Stopping if st.worker.is_none() => {
            // The stop came in the queue or start stage, or the gate
            // reported an exec error: as `starting`.
            outcome_known = false;
            let spec = &sup.spec;
            let _ = failed_start_cleanup(&spec.repo_root, &spec.worktree, &spec.branch).await;
            if !st.released {
                let (r, what) = sup
                    .release_checked_r(
                        release_state(&st.prior_state),
                        Some(format!("the supervisor died in phase {lost_phase}")),
                        With::NoRun(JobOutcome::NotStarted),
                    )
                    .await;
                if let Some(e) = r.no_answer(&what) {
                    exit_no_response(&sup, "the release", e)?;
                    return Ok(());
                }
                did.push(what);
            }
        }
        Phase::Stopping => {
            outcome_known = false;
            if recover_stopping(&mut sup, &written, &mut did).await? == Ended::Exit {
                return Ok(());
            }
            if let Some(a) = sup.st().job.attempt.clone() {
                attempt_id = Some(a);
            }
        }
        Phase::Finishing if !fr => {
            if no_token.is_some() {
                outcome_known = false;
                did.push("nothing was pushed, released or uploaded; the worktree is kept".into());
            } else {
                let fi = st.finish_input.clone().unwrap_or_default();
                let recovered = fi.recovered;
                let rule = if recovered {
                    EndRule::Recovered
                } else {
                    EndRule::Result
                };
                let args = finishing_args(&sup, &fi, &written).await?;
                sup.pause_point("recovery_before_finish").await?;
                let mut notes = did.clone();
                if !recovered {
                    notes.push(format!(
                        "the supervisor died in phase finishing before finish returned; recovery \
                         ran finish{}",
                        limit_note
                            .as_ref()
                            .map(|n| format!(" (the supervisor was {n})"))
                            .unwrap_or_default()
                    ));
                }
                if !sup.st().shared_compared {
                    notes.push(
                        "no shared repository state comparison was made: the supervisor died \
                         before it"
                            .into(),
                    );
                }
                sup.save(|s| s.job.warnings.extend(notes))?;
                finish_job(&mut sup, args, Some(&sig), rule).await?;
                return Ok(());
            }
        }
        Phase::Finishing if !st.released => {
            // finish_returned true, released false.
            outcome_known = true;
            let mut what: Vec<String> = Vec::new();
            if let Some(t) = sup.tracker.clone() {
                let h = recovery_handoff(&sup, &lost_phase, &written).await;
                let to = lost_state(&st.prior_state);
                sup.pause_point("recovery_before_finish_release").await?;
                let (r, w) = sup
                    .release_checked_r(
                        to,
                        Some("recovery after finish failed".into()),
                        With::Handoff(&h),
                    )
                    .await;
                if let Some(e) = r.no_answer(&w) {
                    exit_no_response(&sup, "the release", e)?;
                    return Ok(());
                }
                what.push(if r == Rel::Released {
                    format!("recovery released the task into {to} with a handoff")
                } else {
                    format!("recovery {w}")
                });
                let _ = t;
                match finish_attempt(&mut sup, &id).await {
                    Ok(Some(a)) => {
                        attempt_id = Some(a);
                        what.push("uploaded the attempt".into());
                    }
                    Ok(None) => what.push("uploaded no attempt".into()),
                    Err(e) => what.push(format!("the attempt upload failed: {e:#}")),
                }
            } else {
                what.push(format!(
                    "{}; a pending attempt, if any, stays for the next client start",
                    no_token.clone().unwrap_or_default()
                ));
            }
            warnings.push(format!(
                "the supervisor died after finish failed; {}",
                what.join("; ")
            ));
        }
        Phase::Finishing | Phase::Uploading => {
            // Finishing with released true, or uploading.
            outcome_known = true;
            let pending = sup.pending_attempt();
            let pending_name = pending.file_name().unwrap_or_default().to_string_lossy();
            if from == Phase::Uploading {
                if !pending.is_file() {
                    let rejected = sup.ctl.join(REJECTED_ATTEMPT_FILE);
                    warnings.push(if rejected.is_file() {
                        format!(
                            "no {} was left in uploading; the server refused the attempt \
                             permanently ({})",
                            pending_name,
                            rejected.display()
                        )
                    } else {
                        format!(
                            "no {} was left in uploading: the server accepted the attempt before \
                             the supervisor died, or the file could not be written",
                            pending_name
                        )
                    });
                }
            } else if !pending.is_file() && !sup.ctl.join(REJECTED_ATTEMPT_FILE).is_file() {
                build_recovered_attempt(&mut sup, &id)?;
            }
            if st.job.error.is_none() && st.finish_returned {
                let cleaned = remove_job_worktree(&sup.spec).await;
                sup.save(|s| s.job.cleaned_up = cleaned)?;
            }
            if sup.pending_attempt().is_file() {
                if sup.tracker.is_some() {
                    match resume_pending(&sup).await {
                        Ok(a) => attempt_id = a,
                        Err(e) => warnings
                            .push(format!("the attempt was not recorded on the server: {e:#}")),
                    }
                } else {
                    warnings.push(format!(
                        "{}; the pending attempt stays for the next client start",
                        no_token.clone().unwrap_or_default()
                    ));
                }
            }
            warnings.push(
                "the supervisor died after the worker finished and recovery completed the upload"
                    .into(),
            );
        }
        other => {
            outcome_known = false;
            did.push(format!("phase {other} is not recovered by this client"));
        }
    }
    if !sup.st().shared_compared {
        warnings.push(
            "no shared repository state comparison was made: the supervisor died before it".into(),
        );
    }
    warnings.extend(forget_group_branch(&sup).await);
    let stopped = sup.st().stopped_by.clone();
    sup.save(|s| {
        s.job.warnings.extend(warnings);
        if outcome_known && let Some(n) = &limit_note {
            // The recorded result stands; the reason the supervisor died
            // goes with the warnings.
            s.job.warnings.push(n.clone());
        }
        if let Some(a) = attempt_id {
            s.job.attempt = Some(a);
        }
        if outcome_known {
            // The result keeps the recorded `job.error`, so what recovery
            // did (ran without the server, killed processes) goes into the
            // warnings.
            s.job
                .warnings
                .extend(did.iter().map(|d| match d.strip_prefix("recovery ") {
                    Some(_) => d.clone(),
                    None => format!("recovery {d}"),
                }));
            let end = result_end(&s.job.error, &s.finish_input);
            finish_done(s, end, None);
        } else {
            let mut e =
                format!("supervisor {dead_pid} exited without finishing, in phase {lost_phase}");
            if lost_phase == Phase::Stopping
                && let Some(by) = &stopped
            {
                e.push_str(&format!(" (stopped by {by})"));
            }
            // `terminated`: a recovery got a signal while it watched and
            // died before it finished the stop (S46).
            let end = recovered_end(s);
            if end == End::Terminated {
                e.push_str(&format!(
                    "; a recovery was stopped by {} while it watched the worker",
                    s.stopped_by.as_deref().unwrap_or("a signal")
                ));
            }
            if let Some(n) = &limit_note {
                e.push_str("; ");
                e.push_str(n);
            }
            if !did.is_empty() {
                e.push_str("; ");
                e.push_str(&did.join("; "));
            }
            finish_done(s, end, Some(e));
        }
    })
}

/// Kill what is left of the worker's group. `reason` writes `kill_reason =
/// supervisor_lost` before the first kill unless a reason is recorded: a
/// worker that recovery found running and did not watch. After the watch a
/// leftover kill records no reason, so the result comes from the handoff
/// file (S7).
/// Returns the processes it sent SIGKILL.
async fn kill_worker(
    sup: &Sup,
    w: &WorkerProc,
    reason: bool,
) -> Result<Vec<(i32, Option<String>)>> {
    let skip = matches!(
        (w.start.boot_id(), procs::current_boot_id()),
        (Some(a), Some(b)) if a != b
    );
    if skip {
        return Ok(Vec::new());
    }
    let state = sup.state.clone();
    let ctl = sup.ctl.clone();
    let jid = sup.id.clone();
    let w = w.clone();
    let r = tokio::task::spawn_blocking(move || {
        procs::kill_worker_group(w.pid, &w.start, &jid, || {
            if reason {
                let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
                if s.kill_reason.is_none() {
                    s.kill_reason = Some("supervisor_lost".into());
                    let _ = jobfiles::write_state(&ctl, &mut s, false);
                }
            }
        })
    })
    .await
    .unwrap_or_default();
    if !r.left.is_empty() {
        sup.save(|s| {
            s.job.warnings.push(format!(
                "recovery could not read or kill processes {:?} of the worker's group",
                r.left
            ))
        })?;
    }
    Ok(r.killed)
}

/// A task aborted when this is dropped.
struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            h.abort();
        }
    }
}

/// Whether `w.pid` is still the worker: its start time reads as recorded.
/// A start time that cannot be read counts as the worker, so the watch goes
/// on to the deadline rather than ending early, unless `kill(pid, 0)` fails
/// with `EPERM`: the worker runs as this user, so that pid was reused by
/// another user's process.
fn same_process(w: &WorkerProc) -> bool {
    if let (Some(then), Some(now)) = (w.start.boot_id(), procs::current_boot_id())
        && then != now
    {
        return false;
    }
    match procs::start_time(w.pid) {
        procs::ProcRead::Found(s) => s == w.start,
        procs::ProcRead::Failed => !procs::pid_not_ours(w.pid),
        procs::ProcRead::Gone | procs::ProcRead::Zombie => false,
    }
}

/// The worker's exit as recovery's watch saw it.
struct Observed {
    duration_ms: Option<u64>,
}

/// S6: watch a live worker until it exits, stopping it at its deadline or
/// on `cancel`. Returns `None` when the worker had already exited.
async fn watch_worker(sup: &mut Sup, w: &WorkerProc) -> Result<Option<Observed>> {
    sup.pause_point("before_watch").await?;
    let opened = if sup.hooks.watch_open_fails() {
        Err(std::io::Error::from_raw_os_error(libc::EMFILE))
    } else {
        procs::ExitWatch::open(w.pid, &w.start)
    };
    let watch = match opened {
        Ok(procs::WatchOpen::Watching(x)) => Some(Arc::new(x)),
        Ok(procs::WatchOpen::Exited) => return Ok(None),
        Err(e) => {
            // No exit notification (EMFILE, or EPERM/ENOSYS from pidfd_open
            // under seccomp): poll the worker's start time every second
            // instead. The worker is not killed for it.
            if !same_process(w) {
                return Ok(None);
            }
            let n = format!(
                "recovery could not open an exit watch on the worker {} ({e}); it polls the \
                 worker's start time every second instead",
                w.pid
            );
            tracing::warn!("job {}: {n}", sup.id);
            sup.save(|s| s.job.warnings.push(n))?;
            None
        }
    };
    let st = sup.st();
    let now_mono = jobfiles::mono_ms();
    let now_ms = jobfiles::now_ms();
    let now = tokio::time::Instant::now();
    let at_mono = |m: u64| {
        if m >= now_mono {
            now + Duration::from_millis(m - now_mono)
        } else {
            now.checked_sub(Duration::from_millis(now_mono - m))
                .unwrap_or(now)
        }
    };
    let at_wall = |m: u64| {
        if m >= now_ms {
            now + Duration::from_millis(m - now_ms)
        } else {
            now.checked_sub(Duration::from_millis(now_ms - m))
                .unwrap_or(now)
        }
    };
    let wall = st.max_deadline_mono_ms.is_none();
    let cap_at = match (st.max_deadline_mono_ms, st.max_deadline_ms) {
        (Some(m), _) => at_mono(m),
        (None, Some(m)) => at_wall(m),
        (None, None) => now + Duration::from_millis(sup.spec.timeout_ms),
    };
    let recorded = match (st.deadline_mono_ms, st.deadline_ms) {
        (Some(m), _) => Some(at_mono(m)),
        (None, Some(m)) => Some(at_wall(m)),
        (None, None) => None,
    };
    let idle = sup
        .hooks
        .idle_timeout()
        .or(sup.spec.idle_timeout_ms.map(Duration::from_millis));
    let first = st.watch_started_mono_ms.is_none();
    // The first watch adds one idle period from now (S14 question 5); a
    // later one keeps the recorded deadline.
    let started = match (first, idle, recorded) {
        (false, Some(i), Some(r)) => r.checked_sub(i).unwrap_or(now).min(now),
        _ => now,
    };
    let mut dl = Deadline::new(started, cap_at.saturating_duration_since(started), idle);
    if let Some(r) = recorded {
        dl.extend(r);
    }
    let mut last_kind = Kind::Started;
    let mut rec = Recorded::of(&dl, last_kind);
    sup.save(|s| {
        if first {
            s.watch_started_mono_ms = Some(now_mono);
        }
        rec.write(s);
        if wall {
            s.job.warnings.push(
                "the state file has no monotonic deadlines (written by a stage-1 supervisor); \
                 recovery used the wall-clock deadlines, which count time the machine was asleep"
                    .into(),
            );
        }
    })?;
    let mut probe = Probe::new(
        sup.log(),
        sup.spec.job_dir.join(TRAJECTORY_DIR),
        sup.worktree().to_path_buf(),
        sup.worktree().join(HANDOFF_FILE),
        Some(w.pid),
    );
    probe.checked_tree(sup.spec.repo_root.clone(), sup.spec.sandbox.clone());
    probe.check().await;
    let progress_every = sup.hooks.progress_every();
    let renew_every = sup.hooks.renew_every();
    let drift = DEADLINE_DRIFT.min(progress_every / 2).as_millis() as u64;
    let mut last_check = tokio::time::Instant::now();
    let mut last_renew = tokio::time::Instant::now();
    // Aborted when the watch ends, including when a signal drops this
    // future, so no renewal runs after the stop path's release.
    let mut renewal = AbortOnDrop(None);
    let note = format!("worker running (recovered by pid {})", std::process::id());
    // AB-80: inference engines the worker starts are stopped while recovery
    // watches, as while the supervisor did.
    let engine_every = sup.hooks.engine_every();
    let mut last_engine = tokio::time::Instant::now();
    let mut engines = EngineWatch::default();
    loop {
        let exited = match &watch {
            Some(x) => {
                let wch = x.clone();
                tokio::task::spawn_blocking(move || wch.wait(Duration::from_secs(1)))
                    .await
                    .map_err(|e| anyhow!("watching the worker: {e}"))?
                    .unwrap_or(true)
            }
            None => {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let w = w.clone();
                !tokio::task::spawn_blocking(move || same_process(&w))
                    .await
                    .unwrap_or(true)
            }
        };
        if exited {
            break;
        }
        if sup.cancel_requested() {
            sup.save(|s| s.kill_reason = Some("canceled".into()))?;
            kill_worker(sup, w, false).await?;
            break;
        }
        let extends = apply_extends(sup, &mut dl, "");
        let tnow = tokio::time::Instant::now();
        if tnow.duration_since(last_engine) >= engine_every {
            last_engine = tnow;
            engines.check(sup).await;
        }
        if !engines.terminated.is_empty() && tnow >= engines.next_kill() {
            engines.kill_due(sup);
        }
        if tnow.duration_since(last_check) >= progress_every {
            if let Some(k) = probe.check().await {
                dl.progress(tokio::time::Instant::now());
                last_kind = k;
            }
            last_check = tokio::time::Instant::now();
        }
        let now_rec = Recorded::of(&dl, last_kind);
        if (!extends.is_empty() || rec.differs(&now_rec, drift))
            && sup.save(|s| now_rec.write(s)).is_ok()
        {
            rec = now_rec;
            for (p, _) in &extends {
                let _ = std::fs::remove_file(p);
            }
        }
        if tokio::time::Instant::now() >= dl.at() {
            // Re-check liveness after `probe.check().await`: a worker that
            // exited during a slow git check was not timed out.
            let w_check = w.clone();
            if !tokio::task::spawn_blocking(move || same_process(&w_check))
                .await
                .unwrap_or(true)
            {
                break;
            }
            let why = timeout_reason(&dl, last_kind);
            sup.save(|s| {
                s.kill_reason = Some("timed_out".into());
                s.job
                    .warnings
                    .push(format!("recovery stopped the worker: {why}"));
            })?;
            // SAFETY: killpg has no memory-safety preconditions. The worker
            // leads its group, and its identity was checked above.
            unsafe {
                libc::killpg(w.pid, libc::SIGTERM);
            }
            sup.exit_point("after_first_signal");
            let grace = sup.hooks.term_grace();
            let t = tokio::time::Instant::now();
            while t.elapsed() < grace && group_alive(Some(w.pid as u32)) {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            kill_worker(sup, w, false).await?;
            break;
        }
        if tnow.duration_since(last_renew) >= renew_every {
            last_renew = tnow;
            if renewal.0.as_ref().is_none_or(|h| h.is_finished())
                && sup.st().lease_lost.is_none()
                && let Some(sec) = sup.secure()
            {
                let note = note.clone();
                let id = sup.id.clone();
                renewal.0 = Some(tokio::spawn(async move {
                    match sec.run(&note, false).await {
                        lease::Secured::NoResponse(e) => tracing::warn!(
                            "job {id}: {}; the watch goes on: {e}",
                            e.of_call("lease renewal")
                        ),
                        lease::Secured::Lost(l) => tracing::warn!(
                            "job {id}: the lease was lost ({}); the worker keeps running",
                            l.describe()
                        ),
                        _ => {}
                    }
                }));
            }
        }
    }
    drop(renewal);
    let duration_ms = w
        .spawned_mono_ms
        .map(|s| jobfiles::mono_ms().saturating_sub(s));
    Ok(Some(Observed { duration_ms }))
}

/// S7: decide the result from the handoff file and write `finish_input`
/// with `recovered = true` and `recovering_from = finishing` in one write,
/// then remove the handoff file.
fn record_finish_input(
    sup: &Sup,
    lost_phase: &Phase,
    dead_pid: i32,
    observed: Option<Observed>,
) -> Result<()> {
    let st = sup.st();
    let handoff_path = sup.worktree().join(HANDOFF_FILE);
    let (written, written_note) = read_handoff_file(&handoff_path);
    let usable = written.as_deref().is_some_and(|t| !t.trim().is_empty());
    let reason = st.kill_reason.clone();
    let worker_end = match reason.as_deref() {
        Some("timed_out") => End::TimedOut,
        Some("canceled") => End::Canceled,
        Some("terminated") => End::Terminated,
        _ => End::WorkerUnknown,
    };
    // Any kill reason means recovery or a stop killed the worker, so its
    // handoff file does not say it finished.
    let succeeded = reason.is_none() && usable;
    let how = if observed.is_some() {
        "watched the worker until it exited"
    } else {
        "found the worker already exited"
    };
    let note = format!(
        "The supervisor of job {} died in phase {lost_phase}; recovery {how}, and its exit status \
         is unknown.",
        sup.id
    );
    let error = format!(
        "supervisor {dead_pid} exited without finishing, in phase {lost_phase}; the worker's exit \
         status is unknown"
    );
    let error = match reason.as_deref() {
        Some("timed_out") => format!("{error}; recovery stopped the worker at its deadline"),
        Some("canceled") => format!("{error}; canceled"),
        Some("terminated") => format!("{error}; stopped by a signal"),
        _ => error,
    };
    let body = if succeeded {
        cap(format!(
            "{note}\n\n{}",
            written.as_deref().unwrap_or_default()
        ))
    } else {
        cap(format!(
            "{note}\n\n{}",
            sup.handoff_body(
                written.as_deref(),
                Some(&error),
                written_note.as_deref(),
                None,
            )
        ))
    };
    sup.save_point(Phase::Finishing, |s| {
        s.slot = None;
        s.finish_input = Some(FinishInput {
            worker_end: Some(worker_end),
            exit_code: None,
            duration_ms: observed.and_then(|o| o.duration_ms),
            error: Some(error),
            body: Some(body),
            handoff_is_workers: false,
            recovered: true,
            succeeded: Some(succeeded),
        });
    })?;
    match std::fs::symlink_metadata(&handoff_path) {
        Ok(m) if m.file_type().is_dir() => {
            let _ = std::fs::remove_dir_all(&handoff_path);
        }
        _ => {
            let _ = std::fs::remove_file(&handoff_path);
        }
    }
    Ok(())
}

/// The arguments of [`finish_job`] for a recovery resumed from `finishing`
/// with `finish_returned` false (S9): remove a leftover `index.lock`, and
/// record the body if the dead supervisor did not.
async fn finishing_args(
    sup: &Sup,
    fi: &FinishInput,
    written: &(Option<String>, Option<String>),
) -> Result<FinishArgs> {
    // The dead owner's group and the worker's are dead, so no git process
    // holds it; a commit with it present fails. The git directory is found
    // from the files and checked, not asked of git in the tree, whose `.git`
    // the worker could have pointed at another repository (AB-2546).
    if sup.worktree().exists() {
        let common = match Repo::open(&sup.spec.repo_root).await {
            Ok(repo) => shared_state::common_dir(&repo).await.ok(),
            Err(_) => None,
        };
        let note = crate::git::remove_leftover_index_lock(
            sup.worktree(),
            common.as_deref(),
            sup.profile().is_some(),
        );
        if let Some(n) = note {
            let _ = sup.save(|s| s.job.warnings.push(n));
        }
    }
    let succeeded = if fi.recovered {
        fi.succeeded.unwrap_or(false)
    } else {
        fi.worker_end == Some(End::Succeeded) && fi.error.is_none()
    };
    let body = match &fi.body {
        Some(b) => b.clone(),
        None => {
            let b = sup.handoff_body(
                written.0.as_deref(),
                fi.error.as_deref(),
                written.1.as_deref(),
                fi.exit_code,
            );
            // The live supervisor puts its stop note before the body when it
            // saves it; the note was not saved, so recovery writes its own.
            let mut notes: Vec<String> = Vec::new();
            if let Some(n) = after_worker_limit_note(&sup.ctl) {
                notes.push(format!("The supervisor was {n}."));
            }
            if sup.st().job.stopped_after_result {
                notes.push(
                    "The worker was stopped after its final result event \
                     (`stopped_after_result`); check the handoff for work it meant to resume."
                        .into(),
                );
            }
            let b = if notes.is_empty() {
                b
            } else {
                cap(format!("{}\n\n{b}", notes.join(" ")))
            };
            let is_workers =
                fi.error.is_none() && written.0.as_deref().is_some_and(|s| !s.trim().is_empty());
            sup.save(|s| {
                if let Some(f) = &mut s.finish_input {
                    f.body = Some(b.clone());
                    f.handoff_is_workers = is_workers;
                }
            })?;
            let _ = std::fs::remove_file(sup.worktree().join(HANDOFF_FILE));
            b
        }
    };
    Ok(FinishArgs {
        tail: body.clone(),
        body,
        error: fi.error.clone(),
        succeeded,
        exit_code: fi.exit_code,
    })
}

/// S9 `stopping` with a worker: the stop was requested, so the group is
/// killed (step 2). Release with the stop handoff under S2 unless released,
/// push to the side branch unless pushed, and upload the attempt.
/// Returns [`Ended::Exit`] when the server gave no response before the
/// release or the side-branch handoff: the job stays in `stopping` for the
/// next recovery.
async fn recover_stopping(
    sup: &mut Sup,
    written: &(Option<String>, Option<String>),
    did: &mut Vec<String>,
) -> Result<Ended> {
    let st = sup.st();
    let target = st.push_target.clone();
    let side = target.as_ref().map(|t| side_branch_name(t, &sup.id));
    let blocked = sup.check_git_blocked();
    let name = st.stopped_by.clone().unwrap_or_else(|| "a signal".into());
    let body_tail = sup.handoff_body(written.0.as_deref(), None, written.1.as_deref(), None);
    sup.pause_point("recovery_before_stop_release").await?;
    let mut no_response: Option<lease::NoAnswer> = None;
    if !st.released && sup.tracker.is_some() {
        let h = NewHandoff {
            body: cap(format!(
                "**The job was stopped by {name}** (job {}), and its supervisor died before it \
                 finished stopping. The worker's output is being pushed to `{}/{}`; that branch \
                 has it if the push completed, otherwise worktree {} on {} has it.\n\n{body_tail}",
                sup.id,
                target
                    .as_ref()
                    .map(|t| t.remote.as_str())
                    .unwrap_or("origin"),
                side.as_deref().unwrap_or(""),
                sup.worktree().display(),
                sup.machine(),
            )),
            code: sup.spec.base_code.clone(),
            agent: Some(sup.agent.clone()),
        };
        let (r, what) = sup
            .release_checked_r(
                lost_state(&st.prior_state),
                Some(format!("stopped by {name}")),
                With::Handoff(&h),
            )
            .await;
        if let Some(e) = r.no_answer(&what) {
            no_response = Some(e);
        } else {
            did.push(what);
        }
    }
    // After the release, as in `stop`.
    end_gateway_job(sup).await;
    let mut code = None;
    let already = st.side_branch.as_ref().is_some_and(|b| b.pushed);
    if let (Some(t), Some(side)) = (&target, &side)
        && blocked.is_none()
        && !sup.spec.no_push
    {
        if already {
            if let Some(b) = &st.side_branch {
                code = b.commit.as_ref().map(|c| CodeRef {
                    repo: t.url.clone(),
                    branch: Some(side.clone()),
                    commit: c.clone(),
                });
            }
        } else {
            match push_side_branch(sup, t, side).await {
                Ok(c) => {
                    code = Some(CodeRef {
                        repo: t.url.clone(),
                        branch: Some(side.clone()),
                        commit: c.clone(),
                    });
                    sup.save(|s| {
                        s.side_branch = Some(SideBranch {
                            remote_branch: side.clone(),
                            commit: Some(c.clone()),
                            pushed: true,
                        })
                    })?;
                    did.push(format!(
                        "pushed the worker's output to {}/{side} at {c}",
                        t.remote
                    ));
                }
                Err((c, e)) => {
                    sup.save(|s| {
                        s.side_branch = Some(SideBranch {
                            remote_branch: side.clone(),
                            commit: c,
                            pushed: false,
                        })
                    })?;
                    did.push(format!("the side branch push failed: {e:#}"));
                }
            }
        }
    }
    if !sup.st().released
        && sup.st().lease_lost.is_some()
        && no_response.is_none()
        && let (Some(t), Some(side)) = (&target, &side)
    {
        let commit = code.as_ref().map(|c| c.commit.clone());
        match side_handoff(sup, t, side, commit.as_deref(), &body_tail).await {
            Ok(n) => did.push(n),
            Err(e) => no_response = Some(e.during("the side-branch handoff")),
        }
    }
    if let Some(what) = no_response {
        return exit_no_response(sup, "recovery from stopping finished", what);
    }
    if sup.tracker.is_some() {
        let r = if sup.pending_attempt().is_file() {
            resume_pending(sup).await
        } else {
            sup.save(|s| s.job.code = code.clone())?;
            let mut st = sup.st();
            st.job.error = Some(format!(
                "stopped by {name}; the supervisor died while stopping"
            ));
            let fi = FinishInput {
                error: st.job.error.clone(),
                ..FinishInput::default()
            };
            let diff = if blocked.is_some() {
                None
            } else {
                dispatch::worktree_diff(
                    sup.worktree(),
                    &sup.spec.repo_root,
                    &sup.hooks_dir(),
                    &st.job.base_commit,
                    sup.profile(),
                )
                .await
            };
            let (attempt, notes) = sup.new_attempt(
                &st.job,
                &fi,
                code.clone(),
                None,
                diff,
                format!("{}-recovered", sup.id),
            );
            sup.save(|s| s.job.warnings.extend(notes))?;
            sup.upload(&attempt, UploadMode::InJob).await.map(Some)
        };
        match r {
            Ok(Some(a)) => {
                sup.save(|s| s.job.attempt = Some(a))?;
                did.push("uploaded the attempt".into());
            }
            Ok(None) => {}
            Err(e) => did.push(format!("the attempt upload failed: {e:#}")),
        }
    }
    Ok(Ended::Done)
}

/// "killed by its after-worker limit (4 h)" when the backstop of the job
/// whose control directory is `ctl` wrote its marker.
fn after_worker_limit_note(ctl: &Path) -> Option<String> {
    let limit = std::fs::read_to_string(ctl.join(AFTER_WORKER_LIMIT_FILE)).ok()?;
    Some(format!(
        "killed by its after-worker limit ({})",
        limit.trim()
    ))
}

/// The HEAD of the job's tree, checked and read under the job's sandbox
/// ([`crate::git::open_job_tree_of`], AB-4850); `None` when the tree fails
/// its check.
async fn worktree_head(sup: &Sup) -> Option<String> {
    crate::git::open_job_tree_of(sup.worktree(), &sup.spec.repo_root, sup.profile())
        .await
        .ok()?
        .head()
        .await
        .ok()
}

/// Resume the pending attempt in the control directory.
async fn resume_pending(sup: &Sup) -> Result<Option<String>> {
    let pending = sup.pending_attempt();
    let Some(b) = std::fs::read(&pending).ok() else {
        return Ok(None);
    };
    let (_, attempt) = dispatch::parse_pending(&b)?;
    sup.upload(&attempt, UploadMode::Resume).await.map(Some)
}

/// Build the attempt a recovery uploads from `finishing` with
/// `finish_returned`, under the key `<id>-recovered`, and write it to the
/// pending file.
fn build_recovered_attempt_sync(sup: &Sup, id: &str, diff: Option<String>) -> Result<()> {
    let st = sup.st();
    let fi = st.finish_input.clone().unwrap_or_default();
    let (attempt, notes) = sup.new_attempt(
        &st.job,
        &fi,
        st.job.code.clone(),
        st.job.handoff.as_ref(),
        diff,
        format!("{id}-recovered"),
    );
    dispatch::write_pending(&sup.pending_attempt(), &sup.spec.server, &attempt)?;
    sup.save(|s| s.job.warnings.extend(notes))?;
    Ok(())
}

fn build_recovered_attempt(sup: &mut Sup, id: &str) -> Result<()> {
    let st = sup.st();
    let diff = if sup.check_git_blocked().is_some() {
        None
    } else {
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(dispatch::worktree_diff(
                sup.worktree(),
                &sup.spec.repo_root,
                &sup.hooks_dir(),
                &st.job.base_commit,
                sup.profile(),
            ))
        })
    };
    build_recovered_attempt_sync(sup, id, diff)
}

/// The attempt for `finishing` with `finish_returned` and `released`
/// false: the pending file if the dead supervisor wrote it, else a built
/// one, unless the server refused it permanently.
async fn finish_attempt(sup: &mut Sup, id: &str) -> Result<Option<String>> {
    if sup.ctl.join(REJECTED_ATTEMPT_FILE).is_file() {
        return Ok(None);
    }
    if !sup.pending_attempt().is_file() {
        let st = sup.st();
        let diff = if sup.check_git_blocked().is_some() {
            None
        } else {
            dispatch::worktree_diff(
                sup.worktree(),
                &sup.spec.repo_root,
                &sup.hooks_dir(),
                &st.job.base_commit,
                sup.profile(),
            )
            .await
        };
        build_recovered_attempt_sync(sup, id, diff)?;
    }
    resume_pending(sup).await
}

/// The recovery handoff's line for a worktree where git would block.
fn recovery_no_git_note(b: &str) -> String {
    format!(
        "No git command was run in the worktree (no head, push check or diff), because {b} \
         and git would block on it."
    )
}

/// The recovery handoff (subsection 2).
async fn recovery_handoff(
    sup: &Sup,
    from: &Phase,
    written: &(Option<String>, Option<String>),
) -> NewHandoff {
    let st = sup.st();
    let blocked = sup.check_git_blocked();
    let head = if blocked.is_some() {
        None
    } else {
        worktree_head(sup).await
    };
    let moved = head
        .as_deref()
        .is_some_and(|h| !st.job.base_commit.is_empty() && h != st.job.base_commit);
    let mut code = sup.spec.base_code.clone();
    let mut check_note = None;
    if let Some(c) = &st.job.code {
        code = Some(c.clone());
    } else if moved && let (Some(h), Some(task_target)) = (head.as_deref(), st.push_target.as_ref())
    {
        // `finish` pushes to the task branch, or to the side branch when the
        // head did not fast-forward a task branch someone else moved; the
        // side branch is checked only when the task branch does not have it.
        let side = PushTarget {
            remote_branch: side_branch_name(task_target, &sup.id),
            set_upstream: false,
            ..task_target.clone()
        };
        let mut t = task_target;
        let bundle = sup.bundle_push();
        let mut c = check_pushed(sup, bundle.as_ref(), t, h).await;
        if c == PushCheck::NotMade
            && check_pushed(sup, bundle.as_ref(), &side, h).await == PushCheck::Made
        {
            t = &side;
            c = PushCheck::Made;
        }
        match c {
            PushCheck::Made => {
                code = Some(CodeRef {
                    repo: t.url.clone(),
                    branch: Some(t.remote_branch.clone()),
                    commit: h.to_string(),
                });
                check_note = Some(format!(
                    "The dead supervisor had pushed the work to `{}/{}` at {h}.",
                    t.remote, t.remote_branch
                ));
            }
            PushCheck::NotMade => {
                check_note = Some(format!(
                    "The dead supervisor had not pushed the work to `{}/{}`.",
                    t.remote, t.remote_branch
                ))
            }
            PushCheck::Failed => {
                check_note = Some(format!(
                    "The push may have reached `{}/{}` at {h}; checking it failed.",
                    t.remote, t.remote_branch
                ))
            }
        }
    }
    let mut parts = vec![format!(
        "**The supervisor for job {} died in phase {from}.** Recovery pushed nothing.",
        sup.id
    )];
    if let Some(n) = after_worker_limit_note(&sup.ctl) {
        parts.push(format!("The supervisor was {n}."));
    }
    parts.push(if st.kill_reason.is_some() {
        "Recovery killed processes of the worker's group.".into()
    } else {
        "Recovery found no process of the worker's group running; the worker had already exited."
            .into()
    });
    parts.push(format!(
        "The worktree {} on {} is kept.",
        sup.worktree().display(),
        sup.machine()
    ));
    if moved && let Some(h) = &head {
        parts.push(format!(
            "The worker's last commit is {h}; it is not pushed unless this handoff's code is that \
             commit."
        ));
    }
    if let Some(n) = check_note {
        parts.push(n);
    }
    if let Some(b) = &blocked {
        parts.push(recovery_no_git_note(b));
    }
    if st.finish_returned {
        if let Some(e) = &st.job.error {
            parts.push(format!("finish failed: {}", truncated(e, 2048)));
        }
        if let Some(c) = &st.job.code {
            parts.push(format!("The work was pushed at {}.", c.commit));
        }
    }
    if *from == Phase::Stopping
        && let Some(sb) = &st.side_branch
        && sb.pushed
    {
        parts.push(format!(
            "The worker's output was pushed to `{}/{}` at {}.",
            st.push_target
                .as_ref()
                .map(|t| t.remote.as_str())
                .unwrap_or("origin"),
            sb.remote_branch,
            sb.commit.as_deref().unwrap_or("?")
        ));
    }
    // A body saved before the crash already starts with the stop note.
    let saved = st.finish_input.as_ref().and_then(|f| f.body.clone());
    if saved.is_none() && st.job.stopped_after_result {
        parts.push(
            "The worker was stopped after its final result event (`stopped_after_result`); \
             check the handoff for work it meant to resume."
                .into(),
        );
    }
    let tail = match saved {
        Some(b) => b,
        None => sup.handoff_body(
            written.0.as_deref(),
            None,
            written.1.as_deref(),
            st.finish_input.as_ref().and_then(|f| f.exit_code),
        ),
    };
    NewHandoff {
        body: cap(format!("{}\n\n{tail}", parts.join(" "))),
        code,
        agent: Some(sup.agent.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A job's own clone has the files ref format when the user's git asks
    /// for reftable, so gc can read its loose refs and does not keep it for
    /// ever (AB-5491). The clone is made by [`job_clone_probe`], run in a
    /// child of this test binary with `GIT_DEFAULT_REF_FORMAT=reftable`,
    /// which git takes over `init.defaultRefFormat` in a config (the test
    /// hygiene scrub drops `GIT_CONFIG_GLOBAL` in the child).
    #[test]
    fn a_job_clone_has_files_refs_whatever_the_default() {
        let d = tempfile::tempdir().unwrap();
        let format = |dir: &Path| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["rev-parse", "--show-ref-format"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let plain = d.path().join("plain");
        let ok = std::process::Command::new("git")
            .env("GIT_DEFAULT_REF_FORMAT", "reftable")
            .args(["init", "-q"])
            .arg(&plain)
            .status()
            .unwrap();
        assert!(ok.success());
        if format(&plain) != "reftable" {
            eprintln!("skipped: this git has no reftable format (git 2.45)");
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "supervisor::tests::job_clone_probe"])
            .env("GIT_DEFAULT_REF_FORMAT", "reftable")
            .env("AB_JOB_CLONE_PROBE", d.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let wt = d.path().join("wt");
        assert!(wt.join(".git").is_dir(), "the probe made no clone: {out:?}");
        assert_eq!(format(&wt), "files");
        crate::git::job_tree_git_dir(&wt, None, true).unwrap();
        assert!(wt.join(".git/refs/heads/job").is_file());
    }

    /// Make a job clone at `$AB_JOB_CLONE_PROBE/wt` of a new repository
    /// there, for [`a_job_clone_has_files_refs_whatever_the_default`].
    /// Without the variable it does nothing.
    #[tokio::test]
    async fn job_clone_probe() {
        let Some(d) = std::env::var_os("AB_JOB_CLONE_PROBE") else {
            return;
        };
        let d = Path::new(&d);
        let shared = d.join("shared");
        let ok = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(["init", "-q"])
            .arg(&shared)
            .status()
            .unwrap();
        assert!(ok.success());
        let ok = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false", "-C"])
            .arg(&shared)
            .args(["commit", "-q", "--allow-empty", "-m", "one"])
            .status()
            .unwrap();
        assert!(ok.success());
        let repo = Repo::open(&shared).await.unwrap();
        let wt = d.join("wt");
        add_job_clone(&repo, "job", "", "", wt.to_str().unwrap(), "HEAD")
            .await
            .unwrap();
    }

    /// A side branch of a side branch is named from the task branch, so the
    /// names do not nest; a branch whose suffix is not a job id is kept.
    #[test]
    fn side_branch_names_do_not_nest() {
        let t = |b: &str| PushTarget {
            remote: "origin".into(),
            url: String::new(),
            push_urls: Vec::new(),
            transport: Default::default(),
            remote_branch: b.into(),
            set_upstream: false,
        };
        let id = "6b171221-11687-6-d7cf47ac";
        assert_eq!(
            side_branch_name(&t("task/ab-1"), id),
            format!("task/ab-1-{id}")
        );
        let side = side_branch_name(&t("task/ab-1"), "6b170158-11687-0-53a7e32e");
        assert_eq!(side_branch_name(&t(&side), id), format!("task/ab-1-{id}"));
        let nested = "task/ab-1-6b170158-11687-0-53a7e32e-6b170159-11687-1-0123abcd";
        assert_eq!(side_branch_name(&t(nested), id), format!("task/ab-1-{id}"));
        // A group job's side branch is its own branch.
        let own = crate::groups::job_branch("AB-1", "g6b170158-11687-0-53a7e32e", id);
        assert_eq!(own, format!("task/ab-1-g6b170158-11687-0-53a7e32e-{id}"));
        assert_eq!(side_branch_name(&t(&own), id), own);
        assert_eq!(
            side_branch_name(&t("task/ab-1-fix-2-3-x"), id),
            format!("task/ab-1-fix-2-3-x-{id}")
        );
        assert_eq!(
            side_branch_name(&t("6b170158-11687-0-53a7e32e"), id),
            format!("6b170158-11687-0-53a7e32e-{id}")
        );
    }

    #[test]
    fn time_suspended_is_wall_time_past_timer_time() {
        // Awake: the clocks agree, within a millisecond of rounding.
        assert_eq!(suspended_ms(1_000, 4_000, Duration::from_millis(3_000)), 0);
        assert_eq!(suspended_ms(1_000, 4_000, Duration::from_millis(3_001)), 0);
        // 90 s asleep in a 3 s timer interval.
        assert_eq!(
            suspended_ms(1_000, 94_000, Duration::from_millis(3_000)),
            90_000
        );
        // A wall clock stepped back is not time asleep.
        assert_eq!(suspended_ms(10_000, 5_000, Duration::from_secs(1)), 0);
    }

    #[test]
    fn a_newer_handoff_by_someone_else_is_not_taken_for_the_kept_one() {
        let code = |c: &str| {
            Some(CodeRef {
                repo: "r".into(),
                branch: Some("task/web-1".into()),
                commit: c.into(),
            })
        };
        let kept = NewHandoff {
            body: "## Done\nwork".into(),
            code: code("abc"),
            agent: None,
        };
        let newest = |body: &str, commit: &str| Handoff {
            id: "h2".into(),
            task: "WEB-1".into(),
            author: "someone".into(),
            body: body.into(),
            code: code(commit),
            agent: None,
            group: None,
            role: None,
            drops_role: false,
            created_at: "2026-12-07T00:00:00Z".into(),
            review: None,
        };
        assert_eq!(
            kept_handoff_id(newest("## Done\nwork", "abc"), &kept).as_deref(),
            Some("h2")
        );
        assert_eq!(
            kept_handoff_id(newest("## Done\nother", "abc"), &kept),
            None
        );
        assert_eq!(kept_handoff_id(newest("## Done\nwork", "def"), &kept), None);
    }

    #[test]
    fn lease_left_reads_the_servers_rfc3339_expiry() {
        // 2026-12-03T15:19:00Z is 1_796_311_140_000 ms.
        let t = json!({ "lease_expires_at": "2026-12-03T15:19:00Z" });
        let now = 1_796_311_140_000 - 25 * 60 * 1000;
        assert_eq!(lease_left(&t, now), Some(Duration::from_secs(25 * 60)));
        assert_eq!(lease_left(&t, now + 60 * 60 * 1000), Some(Duration::ZERO));
        assert_eq!(lease_left(&json!({ "lease_expires_at": null }), now), None);
        assert_eq!(lease_left(&json!({ "lease_expires_at": 1 }), now), None);
    }

    /// `add_job_worktree` writes the branch's record before `git worktree
    /// add -b` creates the branch, so another job never sees the branch
    /// without its record (AB-92). A failed `worktree add` shows the order:
    /// the record is there, and `failed_start_cleanup` removes it.
    #[tokio::test]
    async fn the_record_is_written_before_the_branch_and_removed_after_a_failed_add() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let git = |args: &[&str]| {
            let st = crate::hygiene::git_command(&root, args).status().unwrap();
            assert!(st.success(), "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["commit", "-q", "--allow-empty", "-m", "i"]);
        git(&["remote", "add", "origin", "https://example.invalid/x"]);
        let repo = Repo::open(&root).await.unwrap();
        let wt = t.path().join("wt");
        let wts = wt.to_str().unwrap();
        let branch = "task/ab-1";
        let missing = "0123456789012345678901234567890123456789";
        assert!(
            add_job_worktree(&repo, branch, "origin", branch, wts, missing)
                .await
                .is_err()
        );
        assert!(shared_state::has_job_branch_record(&repo, branch).await);
        // The add failed before the stamp, so the record claims nothing.
        assert!(
            shared_state::job_branch_stamp(&repo, branch)
                .await
                .is_none()
        );
        failed_start_cleanup(&root, &wt, branch).await.unwrap();
        assert!(!shared_state::has_job_branch_record(&repo, branch).await);
        // The successful order: the branch, its record and its upstream.
        add_job_worktree(&repo, branch, "origin", branch, wts, "HEAD")
            .await
            .unwrap();
        assert!(shared_state::has_job_branch_record(&repo, branch).await);
        // The record carries the stamp that keeps another job's report from
        // naming the branch, and it was written again after the config
        // (AB-193).
        assert!(
            shared_state::job_branch_stamp(&repo, branch)
                .await
                .is_some()
        );
        let common = root.join(".git");
        let name: String = branch.bytes().map(|b| format!("{b:02x}")).collect();
        let mtime = |p: PathBuf| std::fs::metadata(p).unwrap().modified().unwrap();
        assert!(
            mtime(common.join("autobahn-job-branches").join(name)) >= mtime(common.join("config"))
        );
        assert_eq!(repo.push_target(branch).await.unwrap().remote, "origin");
        failed_start_cleanup(&root, &wt, branch).await.unwrap();
        assert!(!shared_state::has_job_branch_record(&repo, branch).await);
        assert!(!wt.exists());
        // The record is stamped before the config is written: a
        // `post-checkout` hook leaves `config.lock`, so the first `git config`
        // fails.
        let hook = root.join(".git/hooks/post-checkout");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        let lock = root.join(".git/config.lock");
        crate::write_exe::write_exe(&hook, &format!("#!/bin/sh\n: > '{}'\n", lock.display()));
        let err = add_job_worktree(&repo, "task/ab-2", "origin", "task/ab-2", wts, "HEAD")
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("config"), "{err:#}");
        assert!(
            shared_state::job_branch_stamp(&repo, "task/ab-2")
                .await
                .is_some()
        );
    }

    /// A job that picked a branch name another job already created (two
    /// tasks whose handoffs name the same branch) fails to start and leaves
    /// the first job's branch and record alone; a branch that is not a
    /// job's gets no record.
    #[tokio::test]
    async fn a_failed_start_on_another_jobs_branch_keeps_its_record() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let git = |args: &[&str]| {
            let st = crate::hygiene::git_command(&root, args).status().unwrap();
            assert!(st.success(), "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["commit", "-q", "--allow-empty", "-m", "i"]);
        git(&["remote", "add", "origin", "https://example.invalid/x"]);
        let repo = Repo::open(&root).await.unwrap();
        let branch = "feature-x";
        let wt1 = t.path().join("wt1");
        let wt2 = t.path().join("wt2");
        add_job_worktree(
            &repo,
            branch,
            "origin",
            branch,
            wt1.to_str().unwrap(),
            "HEAD",
        )
        .await
        .unwrap();
        assert!(
            add_job_worktree(
                &repo,
                branch,
                "origin",
                branch,
                wt2.to_str().unwrap(),
                "HEAD"
            )
            .await
            .is_err()
        );
        failed_start_cleanup(&root, &wt2, branch).await.unwrap();
        assert!(shared_state::has_job_branch_record(&repo, branch).await);
        assert_eq!(repo.push_target(branch).await.unwrap().remote, "origin");
        assert!(wt1.exists());
        // A branch someone made after dispatch chose the name gets no record.
        git(&["branch", "mine"]);
        let wt3 = t.path().join("wt3");
        assert!(
            add_job_worktree(
                &repo,
                "mine",
                "origin",
                "mine",
                wt3.to_str().unwrap(),
                "HEAD"
            )
            .await
            .is_err()
        );
        assert!(!shared_state::has_job_branch_record(&repo, "mine").await);
    }

    /// A `show-ref` error (exit status other than 1) in `failed_start_cleanup`
    /// must not be treated as "branch gone": it returns an error and keeps both
    /// the branch and its record (AB-1108).
    #[tokio::test]
    async fn failed_start_cleanup_keeps_branch_and_record_when_show_ref_fails() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let git = |args: &[&str]| {
            let st = crate::hygiene::git_command(&root, args).status().unwrap();
            assert!(st.success(), "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["commit", "-q", "--allow-empty", "-m", "i"]);
        git(&["remote", "add", "origin", "https://example.invalid/x"]);
        let repo = Repo::open(&root).await.unwrap();

        // Case 1: transient `show-ref` error on a healthy existing branch.
        let branch = "task/ab-1108-sup";
        git(&["branch", branch]);
        shared_state::register_job_branch(&repo, branch, "origin", &format!("refs/heads/{branch}"))
            .await
            .unwrap();
        let missing_wt = t.path().join("no-such-wt");
        crate::git::fail_next_show_ref(&root);
        assert!(
            failed_start_cleanup(&root, &missing_wt, branch)
                .await
                .is_err(),
            "failed_start_cleanup must error when show-ref fails"
        );
        assert!(
            shared_state::has_job_branch_record(&repo, branch).await,
            "the branch's record must not be dropped when show-ref errors"
        );
        assert!(
            repo.ref_exists(&format!("refs/heads/{branch}"))
                .await
                .unwrap(),
            "the branch must still exist"
        );

        // Case 2: real git exit 128 — ref pointing at a missing object.
        let bad_branch = "task/ab-1108-badref";
        git(&["branch", bad_branch]);
        shared_state::register_job_branch(
            &repo,
            bad_branch,
            "origin",
            &format!("refs/heads/{bad_branch}"),
        )
        .await
        .unwrap();
        let bad_ref = root.join(".git/refs/heads").join(bad_branch);
        std::fs::write(&bad_ref, "0123456789012345678901234567890123456789\n").unwrap();
        assert!(
            failed_start_cleanup(&root, &missing_wt, bad_branch)
                .await
                .is_err(),
            "failed_start_cleanup must error when show-ref exits 128 on a bad ref"
        );
        assert!(
            shared_state::has_job_branch_record(&repo, bad_branch).await,
            "the bad ref's record must not be dropped"
        );
        assert!(bad_ref.is_file(), "the ref file itself must stay");
        shared_state::forget_job_branch(&repo, branch).await;
        shared_state::forget_job_branch(&repo, bad_branch).await;
    }

    #[test]
    fn the_recovery_no_git_note_has_no_run_of_spaces() {
        let n = recovery_no_git_note("/x/info/exclude is a FIFO");
        assert!(!n.contains("  "), "{n}");
        assert!(n.contains("is a FIFO and git would block"), "{n}");
    }

    fn ev(id: i64, kind: &str, actor: Option<&str>, data: Value) -> Value {
        json!({ "id": id, "kind": kind, "actor": actor, "data": data })
    }

    fn claim(id: i64, job: &str) -> Value {
        ev(
            id,
            "task_claimed",
            Some("a/w"),
            json!({ "agent": { "session_id": job } }),
        )
    }

    #[test]
    fn lease_check_reports_the_first_failing_event_by_id() {
        let v = json!({
            "task": { "lease_holder": "b/x" },
            "history": [claim(1, "j"), ev(2, "task_released", Some("b/x"), json!({})), ev(3, "task_claimed", Some("b/x"), json!({}))],
        });
        match lease_check_on(&v, "j", "a/w") {
            LeaseCheck::Fail(r) => assert!(r.contains("event 2"), "{r}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn own_release_is_the_jobs_release_into_the_kept_state_first_after_its_claim() {
        let released = |actor, state| {
            ev(
                3,
                "task_released",
                Some(actor),
                json!({ "state": state, "handoff_id": "h1" }),
            )
        };
        let history = |evs: Vec<Value>| {
            let mut h = vec![claim(1, "j"), ev(2, "progress", Some("a/w"), json!({}))];
            h.extend(evs);
            json!({ "task": { "lease_holder": null }, "history": h })
        };
        let v = history(vec![released("a/w", "review")]);
        assert_eq!(
            own_release(&v, "j", "a/w", "review"),
            Some(Some("h1".into()))
        );
        // Another claimant after the release does not change it.
        let v = history(vec![
            released("a/w", "review"),
            ev(4, "task_claimed", Some("b/x"), json!({})),
        ]);
        assert_eq!(
            own_release(&v, "j", "a/w", "review"),
            Some(Some("h1".into()))
        );
        // Another state, another actor, another job's claim, or a failing
        // event before the release: not the kept release.
        let v = history(vec![released("a/w", "ready")]);
        assert_eq!(own_release(&v, "j", "a/w", "review"), None);
        let v = history(vec![released("b/x", "review")]);
        assert_eq!(own_release(&v, "j", "a/w", "review"), None);
        assert_eq!(own_release(&v, "k", "a/w", "review"), None);
        let v = json!({ "history": [
            claim(1, "j"),
            ev(2, "lease_expired", None, json!({})),
            released("a/w", "review"),
        ] });
        assert_eq!(own_release(&v, "j", "a/w", "review"), None);
    }

    #[test]
    fn lease_check_passes_and_sees_a_sweep() {
        let v = json!({ "task": { "lease_holder": "a/w" }, "history": [claim(1, "j"), ev(2, "progress", Some("a/w"), json!({}))] });
        assert!(matches!(lease_check_on(&v, "j", "a/w"), LeaseCheck::Pass));
        let v = json!({ "task": { "lease_holder": null }, "history": [claim(1, "j"), ev(2, "lease_expired", None, json!({}))] });
        assert!(matches!(
            lease_check_on(&v, "j", "a/w"),
            LeaseCheck::OnlyExpired
        ));
        let v = json!({ "task": { "lease_holder": "a/w" }, "history": [claim(1, "k")] });
        assert!(matches!(
            lease_check_on(&v, "j", "a/w"),
            LeaseCheck::Fail(_)
        ));
    }

    #[test]
    fn repeated_identical_write_failures_log_once_and_recovery_once() {
        let mut log = WriteLog::default();
        let fail = |e: &str| Err::<(), String>(e.to_string());
        let mut notes = Vec::new();
        for _ in 0..50 {
            notes.extend(log.note(fail("disk full")));
        }
        assert_eq!(notes.len(), 1);
        assert!(matches!(&notes[0], WriteNote::Failed(e) if e == "disk full"));
        // A different error is logged again.
        assert!(matches!(
            log.note(fail("denied")),
            Some(WriteNote::Failed(_))
        ));
        assert!(log.note(fail("denied")).is_none());
        // Recovery is logged once; a later success is silent.
        assert!(matches!(log.note(Ok(())), Some(WriteNote::Recovered)));
        assert!(log.note(Ok(())).is_none());
        // A failure after recovery is a new first failure.
        assert!(matches!(
            log.note(fail("denied")),
            Some(WriteNote::Failed(_))
        ));
    }
}
