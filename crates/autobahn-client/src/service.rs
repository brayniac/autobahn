//! `autobahn-client service`: the client's start-up work on an interval,
//! with no MCP session (docs/design.md, "The client service"), and
//! `autobahn-client service install`, which writes its env file and a
//! launchd agent or systemd user unit.
//!
//! A pass ([`pass`]) starts a recovery for every job whose supervisor
//! died, completes checkpoint records, sends kept releases and uploads
//! pending attempts. The service runs one at start and one every `--every`
//! seconds, and runs the `[resume.projects]` loop and the job-directory
//! sweep as the MCP client does.

use std::io::Write as _;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::config::{Config, valid_env_name};
use crate::dispatch::{Dispatcher, WORKER_ENV};
use crate::tracker::{RetryPolicy, Tracker};

/// Held by a running service for its whole life, in the state directory.
pub const SERVICE_LOCK: &str = "service.lock";

/// The service's exit status when its binary changed on disk: launchd
/// (`KeepAlive.SuccessfulExit = false`) and systemd (`Restart=on-failure`)
/// start the new binary.
pub const EXIT_BINARY_CHANGED: i32 = 75;

/// Default time between two passes.
pub const DEFAULT_EVERY: Duration = Duration::from_secs(60);

/// The default server, as the MCP client's.
const DEFAULT_SERVER: &str = "http://127.0.0.1:7400";

/// The variables `service install` writes to the env file when they are
/// set, besides [`crate::dispatch::BASE_ENV`] (what every worker gets),
/// every worker's `env` names and `token_env`, every role's `token_env`, and
/// `--env` names.
pub const CAPTURED_ENV: &[&str] = &[
    "AUTOBAHN_TOKEN",
    "AUTOBAHN_URL",
    "AUTOBAHN_CONFIG",
    "AUTOBAHN_STATE_DIR",
    "AUTOBAHN_MACHINE",
    "CLAUDE_CONFIG_DIR",
    "SYSTEMSLAB_URL",
];

/// Who runs a [`pass`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// An MCP client's start: releases and uploads under the supervisor's
    /// retry policy, and every dead job recovered.
    ClientStart,
    /// The service: releases and uploads under `policy`, and a job whose
    /// worker token does not resolve left for an MCP client
    /// ([`Dispatcher::recover_dead_jobs_with_tokens`]).
    Service(RetryPolicy),
}

/// What a [`pass`] did.
#[derive(Debug, Default)]
pub struct PassReport {
    /// One line per thing done; each is also logged at `info`.
    pub done: Vec<String>,
    /// Jobs not recovered because their worker's token does not resolve
    /// (service only).
    pub no_token: Vec<String>,
}

/// One pass of the client's start-up work over `d`'s state directory: a
/// recovery for every job whose supervisor died (which needs no server
/// response to start), then checkpoint records written for `server` and
/// `tracker`'s actor, then kept releases, then pending attempts, then the
/// revocation of the tokens of role jobs that are done with nothing pending.
pub async fn pass(
    d: &Dispatcher,
    state_dir: &Path,
    server: &str,
    tracker: &Tracker,
    mode: Mode,
) -> PassReport {
    let mut r = PassReport::default();
    match mode {
        Mode::ClientStart => d.recover_dead_jobs().await,
        Mode::Service(_) => r.no_token = d.recover_dead_jobs_with_tokens().await,
    }
    // Record the handoffs of checkpoints a client was stopped between their
    // push and the server call.
    for what in crate::checkpoints::resume(state_dir, server, tracker).await {
        tracing::info!("{what}");
        r.done.push(what);
    }
    let releases = match mode {
        Mode::Service(p) => d.resume_pending_releases_with(p).await,
        Mode::ClientStart => d.resume_pending_releases().await,
    };
    for what in releases {
        tracing::info!("completed a pending release: {what}");
        r.done.push(format!("completed a pending release: {what}"));
    }
    let ids = match mode {
        Mode::Service(p) => d.resume_pending_attempts_with(p).await,
        Mode::ClientStart => d.resume_pending_attempts().await,
    };
    if !ids.is_empty() {
        let line = format!("recorded {} pending attempt(s): {ids:?}", ids.len());
        tracing::info!("{line}");
        r.done.push(line);
    }
    // After the calls above, which need a role job's tokens.
    d.revoke_finished_jobs(d.running_resume_policy()).await;
    r
}

/// Bound the job directories' disk use, now and every
/// [`crate::gc::SWEEP_EVERY`] (docs/design.md, "Job directories"), and
/// remove the attempt-group files of closed tasks, which `token` (the
/// client's own) is used to look up. Never returns.
pub async fn sweep_every(d: Arc<Dispatcher>, token: String) {
    loop {
        if let Some(r) = d.sweep_job_dirs().await {
            let removed = r.removed().count();
            if removed > 0 {
                tracing::info!(
                    "gc: removed {removed} path(s), {}",
                    crate::gc::human(r.freed())
                );
            }
        }
        let logs = crate::leads::sweep_logs(
            &d.layout().state_dir,
            d.current_config().gc.job_dir_retention(),
        );
        if logs > 0 {
            tracing::info!("gc: removed {logs} lead scrollback log(s)");
        }
        let groups = crate::groups::sweep(&d, &token).await;
        if !groups.is_empty() {
            tracing::info!("gc: removed the files of group(s) {}", groups.join(", "));
        }
        tokio::time::sleep(crate::gc::SWEEP_EVERY).await;
    }
}

/// `autobahn-client service ...`. Returns the exit status.
pub fn main(args: &[String]) -> i32 {
    if args.first().map(String::as_str) == Some("install") {
        return install_main(&args[1..]);
    }
    run_main(args)
}

/// Parse an env file: one `NAME=VALUE` per line; blank lines and lines
/// starting with `#` are skipped. The value is the rest of the line,
/// unquoted and untrimmed.
pub fn parse_env_file(text: &str) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Errors name the line number only: the line may hold a token.
        let Some((k, v)) = line.split_once('=') else {
            bail!("line {}: no '='", n + 1);
        };
        if !valid_env_name(k) {
            bail!("line {}: the text before '=' is not a variable name", n + 1);
        }
        out.push((k.to_string(), v.to_string()));
    }
    Ok(out)
}

/// Render `vars` as an env file [`parse_env_file`] reads back. A value with
/// a newline or NUL cannot be written and is an error.
pub fn render_env_file(vars: &[(String, String)]) -> Result<String> {
    let mut s = String::from(
        "# Written by `autobahn-client service install`; read by `autobahn-client service \
         --env-file`.\n",
    );
    for (k, v) in vars {
        if v.contains('\n') || v.contains('\r') || v.contains('\0') {
            bail!("{k} has a line break or NUL in its value, which an env file cannot hold");
        }
        s.push_str(&format!("{k}={v}\n"));
    }
    Ok(s)
}

#[derive(clap::Parser)]
#[command(name = "autobahn-client service")]
/// Run the client's start-up work on an interval with no MCP session:
/// recover jobs whose supervisor died, complete checkpoint records, send
/// kept releases, upload pending attempts, dispatch parked experiment tasks
/// of `[resume.projects]` again, and sweep job directories. One service per
/// state directory: a second waits for the first's `service.lock`, trying
/// again every interval (with `--once`, it exits 0). Exits 75 when its
/// binary or env file changes on disk, for launchd or systemd to start it
/// again. A config it cannot use (no token, a client.toml or env file that
/// does not parse) is logged and waited out, not exited on (with `--once`,
/// it exits 1). See `service install --help` to install it as a launchd
/// agent or systemd user unit, and docs/design.md, "The client service".
struct RunArgs {
    /// `NAME=VALUE` lines set in this process's environment before the
    /// other options are read; `service install` writes it. No quoting: the
    /// value is the rest of the line after the first `=`.
    #[arg(long)]
    env_file: Option<PathBuf>,
    /// Client config. Default: $AUTOBAHN_CONFIG, else
    /// ~/.config/autobahn/client.toml.
    #[arg(long)]
    config: Option<PathBuf>,
    /// The state directory. Default: $AUTOBAHN_STATE_DIR, else
    /// ~/.local/state/autobahn.
    #[arg(long, env = "AUTOBAHN_STATE_DIR")]
    state_dir: Option<PathBuf>,
    /// autobahn-server base URL. Default: the config file's `server`, else
    /// http://127.0.0.1:7400.
    #[arg(long, env = "AUTOBAHN_URL")]
    server: Option<String>,
    /// Bearer token: the one the profile's MCP client uses, so checkpoint
    /// records it wrote are completed.
    #[arg(long, env = "AUTOBAHN_TOKEN", hide_env_values = true)]
    token: Option<String>,
    /// Machine label. Default: $AUTOBAHN_MACHINE, else the hostname.
    #[arg(long, env = "AUTOBAHN_MACHINE")]
    machine: Option<String>,
    /// Seconds between two passes.
    #[arg(long, default_value_t = DEFAULT_EVERY.as_secs())]
    every: u64,
    /// Run one pass, one `[resume.projects]` pass (none when `[resume]
    /// interval_minutes = 0`) and one sweep, then exit (for a launchd
    /// `StartInterval` or a systemd timer).
    #[arg(long)]
    once: bool,
}

/// This binary's path as it was started, so a unit names the path the
/// user ran (a symlink a package manager repoints at each upgrade), not
/// its resolved target: on Linux `current_exe` resolves symlinks. See
/// [`resolve_own_path`].
fn own_path() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("finding this binary")?;
    let Some(a0) = std::env::args_os().next() else {
        return Ok(exe);
    };
    let cwd = std::env::current_dir().ok();
    Ok(resolve_own_path(
        Path::new(&a0),
        std::env::var_os("PATH").as_deref(),
        cwd.as_deref(),
        &exe,
    ))
}

/// The path `argv0` names, given `PATH`, the current directory and
/// `current_exe`, checking that it names a file with `exe`'s device and
/// inode (following symlinks):
/// - absolute: `argv0`, when it matches `exe`;
/// - no `/` (a shell passes the name as typed): the first `PATH` entry
///   holding a file of that name that matches `exe`, by the path found, not
///   its target;
/// - relative with a `/`: `argv0` joined to `cwd`, when it matches `exe`;
/// - otherwise `exe`.
fn resolve_own_path(
    argv0: &Path,
    path_var: Option<&std::ffi::OsStr>,
    cwd: Option<&Path>,
    exe: &Path,
) -> PathBuf {
    let same_file = |p: &Path| match (std::fs::metadata(p), std::fs::metadata(exe)) {
        (Ok(a), Ok(b)) => a.is_file() && a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    };
    if argv0.is_absolute() {
        if same_file(argv0) {
            return argv0.to_path_buf();
        }
    } else if !argv0.as_os_str().as_encoded_bytes().contains(&b'/') {
        for dir in std::env::split_paths(path_var.unwrap_or_default()) {
            // An empty entry is the current directory.
            let dir = match (dir.is_absolute(), cwd) {
                (true, _) => dir,
                (false, Some(c)) => c.join(dir),
                (false, None) => continue,
            };
            let hit = dir.join(argv0);
            if same_file(&hit) {
                return hit;
            }
        }
    } else if let Some(c) = cwd {
        let p = c.join(argv0);
        if same_file(&p) {
            return p;
        }
    }
    exe.to_path_buf()
}

/// The files whose change makes the service exit
/// [`EXIT_BINARY_CHANGED`]: its binary, by the path [`own_path`] gives
/// (identified through a symlink, so a repointed symlink is a change), and
/// its env file.
struct Watch {
    files: Vec<(PathBuf, Option<FileId>)>,
}

impl Watch {
    fn new(env_file: Option<&Path>) -> Self {
        let mut files: Vec<PathBuf> = own_path().into_iter().collect();
        files.extend(env_file.map(Path::to_path_buf));
        Self {
            files: files
                .into_iter()
                .map(|p| {
                    let id = FileId::read(&p);
                    (p, id)
                })
                .collect(),
        }
    }

    /// The first watched file that changed since start, if any.
    fn changed(&self) -> Option<&Path> {
        self.files
            .iter()
            .find(|(p, id)| FileId::read(p) != *id)
            .map(|(p, _)| p.as_path())
    }
}

/// Identity of a file on disk; a change means it was replaced or
/// rewritten.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileId {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
}

impl FileId {
    fn read(p: &Path) -> Option<Self> {
        let m = std::fs::metadata(p).ok()?;
        Some(Self {
            dev: m.dev(),
            ino: m.ino(),
            size: m.size(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
        })
    }
}

/// The interval the service waits between passes, and between tries of a
/// config it cannot use.
fn interval(every: u64) -> Duration {
    test_ms("AUTOBAHN_TEST_SERVICE_EVERY_MS").unwrap_or(Duration::from_secs(every.max(1)))
}

fn run_main(args: &[String]) -> i32 {
    use clap::Parser;
    let parse = || {
        let argv = std::iter::once("service".to_string()).chain(args.iter().cloned());
        RunArgs::try_parse_from(argv)
    };
    // Parsed once for `--help`, `--version`, usage errors and the env
    // file's path, and again after the env file is applied, so that the
    // `env = ...` defaults see its variables.
    let a = match parse() {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 2 } else { 0 };
        }
    };
    // Identified before the env file is read, so a file replaced after the
    // read is seen as changed.
    let watch = Watch::new(a.env_file.as_deref());
    // Before any thread starts: `set_var` is sound only while this process
    // has one thread. An env file that cannot be read is waited out here,
    // on this one thread, until it or the binary changes; with `--once` it
    // is an error.
    if let Some(path) = &a.env_file {
        let mut reported = false;
        let vars = loop {
            match std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))
                .and_then(|t| parse_env_file(&t).with_context(|| path.display().to_string()))
            {
                Ok(v) => break v,
                Err(e) if a.once => {
                    eprintln!("service: {e:#}");
                    return 1;
                }
                Err(e) => {
                    if !reported {
                        eprintln!("service: {e:#}; waiting for it to change");
                        reported = true;
                    }
                    std::thread::sleep(interval(a.every));
                    if let Some(p) = watch.changed() {
                        eprintln!("service: {} changed; exiting to start again", p.display());
                        return EXIT_BINARY_CHANGED;
                    }
                }
            }
        };
        for (k, v) in vars {
            // SAFETY: no other thread exists yet (no runtime is built).
            unsafe { std::env::set_var(k, v) };
        }
    }
    let a = match parse() {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 2 } else { 0 };
        }
    };
    if std::env::var(WORKER_ENV).is_ok_and(|v| !v.is_empty()) {
        eprintln!(
            "service: refused in a dispatched worker's environment ({WORKER_ENV} is set); a \
             worker's client leaves other jobs alone"
        );
        return 2;
    }
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("service: building the runtime: {e}");
            return 1;
        }
    };
    match rt.block_on(run(a, watch)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("service: {e:#}");
            1
        }
    }
}

/// A test may shorten an interval to milliseconds (debug builds only).
fn test_ms(var: &str) -> Option<Duration> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var(var)
        .ok()?
        .parse()
        .ok()
        .map(Duration::from_millis)
}

/// Above this size the service empties its stderr file at the next pass,
/// when it is a file opened for appending (launchd's `StandardErrorPath`).
pub const LOG_LIMIT: u64 = 16 << 20;

/// Empty stderr when it is a regular file opened with `O_APPEND` and over
/// [`LOG_LIMIT`]. With `O_APPEND` every write goes to the end, so the next
/// line starts the file again; without it, truncating would leave a hole.
fn bound_log() {
    // SAFETY: fstat and fcntl on descriptor 2 write only to `st`.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(2, &mut st) != 0 || (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return;
        }
        let flags = libc::fcntl(2, libc::F_GETFL);
        if flags < 0 || flags & libc::O_APPEND == 0 || (st.st_size as u64) <= LOG_LIMIT {
            return;
        }
        if libc::ftruncate(2, 0) == 0 {
            tracing::warn!("emptied this log: it was over {} MiB", LOG_LIMIT >> 20);
        }
    }
}

/// Write the time of the last pass to `<state_dir>/service/heartbeat`.
fn heartbeat(state_dir: &Path) {
    let dir = state_dir.join("service");
    let _ = std::fs::create_dir_all(&dir);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    let _ = write_atomic(&dir.join("heartbeat"), format!("{now}\n").as_bytes(), 0o644);
}

/// Wait `every`; `Some(status)` when a watched file changed meanwhile.
async fn tick(every: Duration, watch: &Watch) -> Option<i32> {
    tokio::time::sleep(every).await;
    let p = watch.changed()?;
    tracing::warn!(
        "{} changed on disk; exiting {EXIT_BINARY_CHANGED} for the service manager to start \
         this service again",
        p.display()
    );
    Some(EXIT_BINARY_CHANGED)
}

async fn run(a: RunArgs, watch: Watch) -> Result<i32> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let every = interval(a.every);
    let state_dir = match a.state_dir.clone() {
        Some(d) => d,
        None => default_state_dir()?,
    };
    std::fs::create_dir_all(&state_dir)
        .with_context(|| format!("creating {}", state_dir.display()))?;
    // The lock comes first, so a second service waits here rather than in
    // a wait for its token or config. A held lock is tried again every
    // interval: an exit 0 would not be restarted by launchd or systemd, so
    // the second service would stay down after the first stopped.
    let lock_path = state_dir.join(SERVICE_LOCK);
    let mut held_reported = false;
    let _lock = loop {
        match crate::procs::try_lock(&lock_path)
            .with_context(|| format!("locking {}", lock_path.display()))?
        {
            Some(l) => break l,
            None if a.once => {
                tracing::warn!(
                    "another service holds {}; its passes do this work",
                    lock_path.display()
                );
                return Ok(0);
            }
            None => {
                if !held_reported {
                    tracing::warn!(
                        "another service holds {}; trying again every {every:?}",
                        lock_path.display()
                    );
                    held_reported = true;
                }
                if let Some(code) = tick(every, &watch).await {
                    return Ok(code);
                }
            }
        }
    };
    // A missing token is waited out: only a new env file or binary (a
    // restart) can bring one.
    let Some(token) = a.token.filter(|t| !t.is_empty()) else {
        if a.once {
            bail!("no token: set AUTOBAHN_TOKEN in the env file or pass --token");
        }
        tracing::error!(
            "no token: set AUTOBAHN_TOKEN in the env file or pass --token; waiting for the env \
             file to change"
        );
        loop {
            if let Some(code) = tick(every, &watch).await {
                return Ok(code);
            }
        }
    };
    let config_path = a.config.or_else(Config::default_path);
    // A client.toml that does not parse is tried again every interval.
    let mut reported = None;
    let config = loop {
        match &config_path {
            None => break Config::default(),
            Some(p) => match Config::load(p) {
                Ok(c) => break c,
                Err(e) if a.once => return Err(e),
                Err(e) => {
                    let e = format!("{e:#}");
                    if reported.as_ref() != Some(&e) {
                        tracing::error!("{e}; trying again every {every:?}");
                        reported = Some(e);
                    }
                    if let Some(code) = tick(every, &watch).await {
                        return Ok(code);
                    }
                }
            },
        }
    };
    let server_pinned = a.server.is_some();
    let server = a
        .server
        .or_else(|| config.server.clone())
        .unwrap_or_else(|| DEFAULT_SERVER.to_string());
    let machine = match a.machine {
        Some(m) => Some(m),
        None => hostname().await,
    };
    crate::git::outlive_caller();
    let d = Dispatcher::with_options(
        config,
        server.clone(),
        state_dir.clone(),
        std::env::vars().collect(),
        machine,
        crate::dispatch::Options {
            config_path,
            server_pinned,
            own_token: Some(token.clone()),
            ..Default::default()
        },
    );
    tracing::info!(
        "service on {} for {server}, a pass every {every:?}",
        state_dir.display()
    );
    let policy = d.running_resume_policy();
    // Jobs left for want of a token are logged once each.
    let mut told = std::collections::HashSet::new();
    let mut one_pass = async |d: &Arc<Dispatcher>| {
        bound_log();
        let server = d.server();
        let tracker = Tracker::with_policy(&server, &token, policy);
        let r = pass(d, &state_dir, &server, &tracker, Mode::Service(policy)).await;
        for id in r.no_token {
            if told.insert(id.clone()) {
                tracing::warn!(
                    "job {id}: its worker's token does not resolve from this service's config \
                     and env file, so the service does not recover it; an MCP client with the \
                     token does"
                );
            }
        }
        heartbeat(&state_dir);
    };
    one_pass(&d).await;
    if a.once {
        // `[resume] interval_minutes = 0` turns resume off, as in the loop.
        if d.current_config().resume.interval().is_some() {
            for (project, r) in crate::experiment::resume_configured(&d, &token, &state_dir).await {
                log_resume(&project, r);
            }
            crate::groups::resume_and_log(&d, &token).await;
        }
        let _ = d.sweep_job_dirs().await;
        let _ = crate::groups::sweep(&d, &token).await;
        return Ok(0);
    }
    spawn_loops(&d, &token, &state_dir);
    loop {
        if let Some(code) = tick(every, &watch).await {
            return Ok(code);
        }
        for w in d.refresh() {
            tracing::warn!("{w}");
        }
        one_pass(&d).await;
    }
}

/// Log a `[resume.projects]` pass's result as the loop does: a task still
/// waiting at `info`, everything else at `warn`.
fn log_resume(project: &str, r: Result<Option<Vec<crate::experiment::Outcome>>>) {
    match r {
        Ok(None) => tracing::warn!("resume {project}: another run holds its lock; skipped"),
        Ok(Some(outcomes)) => {
            for o in &outcomes {
                let line = crate::experiment::describe(project, o);
                if matches!(o, crate::experiment::Outcome::Waiting { .. }) {
                    tracing::info!("{line}");
                } else {
                    tracing::warn!("{line}");
                }
            }
        }
        Err(e) => tracing::warn!("resume {project}: {e:#}"),
    }
}

/// Spawn the loops the service runs beside its passes: the
/// `[resume.projects]` passes, the job-directory sweep and the `[leads]`
/// loop. The MCP client's
/// third loop, kept releases, is covered by the passes. A later loop (the
/// review-panel runner, docs/review-panel.md) goes here.
pub fn spawn_loops(d: &Arc<Dispatcher>, token: &str, state_dir: &Path) {
    tokio::spawn(crate::experiment::resume_configured_every(
        d.clone(),
        token.to_string(),
        state_dir.to_path_buf(),
        test_ms("AUTOBAHN_TEST_RESUME_EVERY_MS"),
    ));
    tokio::spawn(sweep_every(d.clone(), token.to_string()));
    // The leads loop (docs/design.md, "Lead sessions in tmux"): the service
    // only, never the MCP client, whose life is one agent session's.
    let minute = test_ms("AUTOBAHN_TEST_LEADS_MINUTE_MS")
        .map(|m| crate::leads::Timing::with_minute(m.as_millis() as i64))
        .unwrap_or_default();
    tokio::spawn(crate::leads::run_every(
        d.clone(),
        token.to_string(),
        state_dir.to_path_buf(),
        test_ms("AUTOBAHN_TEST_LEADS_EVERY_MS").unwrap_or(DEFAULT_EVERY),
        minute,
    ));
}

fn default_state_dir() -> Result<PathBuf> {
    Ok(
        PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
            .join(".local/state/autobahn"),
    )
}

async fn hostname() -> Option<String> {
    let out = tokio::process::Command::new("hostname")
        .output()
        .await
        .ok()?;
    let h = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!h.is_empty()).then_some(h)
}

// ---------------------------------------------------------------------------
// install

/// Which service manager a unit is written for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Kind {
    Launchd,
    Systemd,
}

impl Kind {
    fn native() -> Self {
        if cfg!(target_os = "macos") {
            Kind::Launchd
        } else {
            Kind::Systemd
        }
    }
}

#[derive(clap::Parser)]
#[command(name = "autobahn-client service install")]
/// Write the service's env file (`<state_dir>/service/env`, mode 0600) and
/// a launchd agent (macOS) or systemd user unit (Linux) that runs
/// `autobahn-client service --env-file <it>`. Run it in the environment of
/// the profile the service serves: its AUTOBAHN_TOKEN, AUTOBAHN_CONFIG,
/// AUTOBAHN_STATE_DIR and CLAUDE_CONFIG_DIR, and the PATH its workers need.
/// It loads nothing; it prints the commands that do.
struct InstallArgs {
    /// Name of the unit. Default: the state directory's last path component.
    #[arg(long)]
    name: Option<String>,
    /// Seconds between two passes, written into the unit.
    #[arg(long)]
    every: Option<u64>,
    /// Another variable to write to the env file when it is set.
    #[arg(long = "env", value_name = "NAME")]
    env: Vec<String>,
    /// Print the env file and the unit; write nothing. In the env file,
    /// AUTOBAHN_TOKEN, every worker's and role's `token_env` and every
    /// variable other than the standard ones (PATH, HOME, the locale and XDG
    /// variables, the AUTOBAHN_* settings, CLAUDE_CONFIG_DIR,
    /// SYSTEMSLAB_URL) are redacted, including a worker `env` or `--env`
    /// value; a standard variable a worker lists is shown.
    #[arg(long)]
    print: bool,
    /// Replace a unit of the same name that runs another state directory's
    /// service.
    #[arg(long)]
    force: bool,
    /// Read the token from the first line of stdin instead of
    /// AUTOBAHN_TOKEN, so it is not in the shell's history.
    #[arg(long)]
    token_stdin: bool,
    /// The service manager. Default: launchd on macOS, systemd elsewhere.
    #[arg(long, value_enum)]
    kind: Option<Kind>,
    /// Client config. Default: $AUTOBAHN_CONFIG, else
    /// ~/.config/autobahn/client.toml.
    #[arg(long)]
    config: Option<PathBuf>,
    /// The state directory. Default: $AUTOBAHN_STATE_DIR, else
    /// ~/.local/state/autobahn.
    #[arg(long, env = "AUTOBAHN_STATE_DIR")]
    state_dir: Option<PathBuf>,
}

/// What `install` writes, built from its arguments and the environment.
#[derive(Debug)]
pub struct Plan {
    pub env_file: PathBuf,
    pub env: Vec<(String, String)>,
    /// Names a worker lists in `env` or `token_env`, a role in `token_env`,
    /// or `--env` named, that the environment does not set.
    pub missing: Vec<String>,
    /// Names in `env` whose values `--print` redacts: see [`secret_names`].
    pub secret: Vec<String>,
    pub unit_path: PathBuf,
    pub unit: String,
    /// The env file's path as the unit writes it, with the text around it:
    /// how a unit is recognised as this state directory's.
    pub env_file_arg: String,
    pub load: Vec<String>,
}

fn absolute(p: PathBuf) -> Result<PathBuf> {
    if p.is_absolute() {
        Ok(p)
    } else {
        Ok(std::env::current_dir()?.join(p))
    }
}

fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && !n.starts_with('.')
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Build the plan for `install` from `env` (the environment) and the
/// arguments. Reads client.toml; writes nothing.
fn plan(a: &InstallArgs, env: &[(String, String)], exe: &Path) -> Result<Plan> {
    let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    if get("AUTOBAHN_TOKEN").is_none_or(|t| t.is_empty()) {
        bail!("AUTOBAHN_TOKEN is not set; run install with the profile's token");
    }
    let home = PathBuf::from(get("HOME").context("HOME is not set")?);
    let config_path = match &a.config {
        Some(p) => absolute(p.clone())?,
        None => match get("AUTOBAHN_CONFIG") {
            Some(p) => absolute(PathBuf::from(p))?,
            None => {
                let base = get("XDG_CONFIG_HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.join(".config"));
                base.join("autobahn").join("client.toml")
            }
        },
    };
    let config = Config::load(&config_path)?;
    let state_dir = absolute(
        a.state_dir
            .clone()
            .unwrap_or_else(|| home.join(".local/state/autobahn")),
    )?;
    let name = match &a.name {
        Some(n) => n.clone(),
        None => state_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
    };
    if !valid_name(&name) {
        bail!("{name:?} cannot name a unit; pass --name with letters, digits, '-', '_' or '.'");
    }
    // The variables to capture, in a stable order without repeats.
    let mut names: Vec<String> = crate::dispatch::BASE_ENV
        .iter()
        .chain(CAPTURED_ENV)
        .map(|s| s.to_string())
        .collect();
    let mut wanted: Vec<String> = Vec::new();
    for w in config.workers.values() {
        wanted.extend(w.env.iter().cloned());
        wanted.extend(w.token_env.iter().cloned());
    }
    // A client re-mints a role job's supervisor token with these.
    wanted.extend(config.roles.values().filter_map(|r| r.token_env.clone()));
    wanted.extend(a.env.iter().cloned());
    for n in &wanted {
        if !valid_env_name(n) {
            bail!("{n:?} is not a variable name");
        }
    }
    for n in &wanted {
        if !names.contains(n) {
            names.push(n.clone());
        }
    }
    let mut vars = Vec::new();
    let mut missing = Vec::new();
    for n in &names {
        let v = match n.as_str() {
            "AUTOBAHN_CONFIG" => Some(config_path.display().to_string()),
            "AUTOBAHN_STATE_DIR" => Some(state_dir.display().to_string()),
            _ => get(n),
        };
        match v {
            Some(v) => vars.push((n.clone(), v)),
            None if wanted.contains(n) => missing.push(n.clone()),
            None => {}
        }
    }
    let secret = secret_names(&vars, &config);
    let env_file = state_dir.join("service").join("env");
    let log = state_dir.join("service").join("service.log");
    let kind = a.kind.unwrap_or_else(Kind::native);
    let mut argv = vec![
        exe.display().to_string(),
        "service".to_string(),
        "--env-file".to_string(),
        env_file.display().to_string(),
    ];
    if let Some(e) = a.every {
        argv.push("--every".into());
        argv.push(e.to_string());
    }
    let env_file_arg = match kind {
        Kind::Launchd => format!(
            "<string>{}</string>",
            xml_escape(&env_file.display().to_string())
        ),
        Kind::Systemd => format!(
            "--env-file {}",
            systemd_quote(&env_file.display().to_string())
        ),
    };
    let (unit_path, unit, load) = match kind {
        Kind::Launchd => {
            let label = format!("autobahn.client.{name}");
            let path = home
                .join("Library/LaunchAgents")
                .join(format!("{label}.plist"));
            let load = vec![
                format!("launchctl bootout gui/$(id -u)/{label} 2>/dev/null; true"),
                format!("launchctl bootstrap gui/$(id -u) {}", path.display()),
            ];
            (path, launchd_plist(&label, &argv, &log), load)
        }
        Kind::Systemd => {
            let unit = format!("autobahn-client-{name}.service");
            let base = get("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"));
            let path = base.join("systemd/user").join(&unit);
            let load = vec![
                "systemctl --user daemon-reload".to_string(),
                format!("systemctl --user enable --now {unit}"),
                "loginctl enable-linger \"$USER\"   # start at boot, and keep the service and \
                 the jobs it started running after the last logout"
                    .to_string(),
            ];
            (path, systemd_unit(&argv), load)
        }
    };
    Ok(Plan {
        env_file,
        env: vars,
        missing,
        secret,
        unit_path,
        unit,
        env_file_arg,
        load,
    })
}

/// The variables whose values `--print` shows: [`crate::dispatch::BASE_ENV`]
/// and [`CAPTURED_ENV`] except `AUTOBAHN_TOKEN`, which hold paths, URLs and
/// names.
fn shown(name: &str) -> bool {
    name != "AUTOBAHN_TOKEN"
        && (crate::dispatch::BASE_ENV.contains(&name) || CAPTURED_ENV.contains(&name))
}

/// The names in `vars` whose values `service install --print` redacts:
/// `AUTOBAHN_TOKEN`, every worker's and role's `token_env`, and every name not
/// [`shown`] (a worker's `env` names and `--env` names, which may hold API
/// keys). The env file itself holds every value.
fn secret_names(vars: &[(String, String)], config: &Config) -> Vec<String> {
    vars.iter()
        .map(|(k, _)| k)
        .filter(|k| {
            !shown(k)
                || config
                    .workers
                    .values()
                    .any(|w| w.token_env.as_ref() == Some(*k))
                || config
                    .roles
                    .values()
                    .any(|r| r.token_env.as_ref() == Some(*k))
        })
        .cloned()
        .collect()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// The open-file limit the unit gives the service, and so every
/// supervisor and worker it starts. launchd's default soft limit for an
/// agent is 256, too few for a build.
pub const NOFILE: u64 = 65536;

/// A launchd user agent running `argv`, started at load, restarted after an
/// exit other than 0, leaving the processes it started alone when it stops.
pub fn launchd_plist(label: &str, argv: &[String], log: &Path) -> String {
    let args: String = argv
        .iter()
        .map(|a| format!("    <string>{}</string>\n", xml_escape(a)))
        .collect();
    let log = xml_escape(&log.display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
{args}  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>AbandonProcessGroup</key>
  <true/>
  <key>ProcessType</key>
  <string>Interactive</string>
  <key>SoftResourceLimits</key>
  <dict>
    <key>NumberOfFiles</key>
    <integer>{NOFILE}</integer>
  </dict>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#,
        label = xml_escape(label),
        NOFILE = NOFILE,
    )
}

/// Quote one argument for a systemd `ExecStart=` line.
fn systemd_quote(a: &str) -> String {
    if !a.is_empty()
        && a.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-=:+,@".contains(c))
    {
        return a.to_string();
    }
    let mut s = String::from("\"");
    for c in a.chars() {
        match c {
            '"' | '\\' => {
                s.push('\\');
                s.push(c);
            }
            '%' => s.push_str("%%"),
            '$' => s.push_str("$$"),
            _ => s.push(c),
        }
    }
    s.push('"');
    s
}

/// A systemd user unit running `argv`, restarted after a failure, whose stop
/// kills only the service process and leaves the jobs it started.
pub fn systemd_unit(argv: &[String]) -> String {
    let exec: Vec<String> = argv.iter().map(|a| systemd_quote(a)).collect();
    format!(
        "[Unit]\n\
         Description=autobahn-client service (recovery, pending uploads and resume)\n\
         \n\
         [Service]\n\
         ExecStart={}\n\
         Restart=on-failure\n\
         RestartSec=10\n\
         KillMode=process\n\
         LimitNOFILE={NOFILE}\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exec.join(" "),
    )
}

fn install_main(args: &[String]) -> i32 {
    use clap::Parser;
    let argv = std::iter::once("install".to_string()).chain(args.iter().cloned());
    let a = match InstallArgs::try_parse_from(argv) {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 2 } else { 0 };
        }
    };
    match install(&a) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("service install: {e:#}");
            1
        }
    }
}

fn install(a: &InstallArgs) -> Result<()> {
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    if a.token_stdin {
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .context("reading the token from stdin")?;
        env.retain(|(k, _)| k != "AUTOBAHN_TOKEN");
        env.push(("AUTOBAHN_TOKEN".into(), line.trim().to_string()));
    }
    let exe = own_path()?;
    let p = plan(a, &env, &exe)?;
    let rendered = render_env_file(&p.env)?;
    let mut out = std::io::stdout().lock();
    if a.print {
        let redacted: Vec<(String, String)> = p
            .env
            .iter()
            .map(|(k, v)| {
                let v = if p.secret.contains(k) {
                    "<redacted>".to_string()
                } else {
                    v.clone()
                };
                (k.clone(), v)
            })
            .collect();
        writeln!(out, "# {} (secrets redacted)", p.env_file.display())?;
        out.write_all(render_env_file(&redacted)?.as_bytes())?;
        writeln!(out, "\n# {}", p.unit_path.display())?;
        out.write_all(p.unit.as_bytes())?;
        report_missing(&mut out, &p.missing)?;
        return Ok(());
    }
    if let Ok(existing) = std::fs::read_to_string(&p.unit_path)
        && !names_whole(&existing, &p.env_file_arg)
        && !a.force
    {
        bail!(
            "{} exists and runs another state directory's service; pass --name for a unit of \
             its own, or --force to replace it",
            p.unit_path.display()
        );
    }
    let dir = p.env_file.parent().context("env file has no parent")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    write_atomic(&p.env_file, rendered.as_bytes(), 0o600)?;
    let unit_dir = p.unit_path.parent().context("unit has no parent")?;
    std::fs::create_dir_all(unit_dir)
        .with_context(|| format!("creating {}", unit_dir.display()))?;
    write_atomic(&p.unit_path, p.unit.as_bytes(), 0o644)?;
    let names: Vec<&str> = p.env.iter().map(|(k, _)| k.as_str()).collect();
    writeln!(
        out,
        "wrote {} (mode 0600): {}",
        p.env_file.display(),
        names.join(", ")
    )?;
    writeln!(out, "wrote {}", p.unit_path.display())?;
    report_missing(&mut out, &p.missing)?;
    writeln!(
        out,
        "jobs the service starts or recovers push with git in the env file's environment, which \
         has no SSH_AUTH_SOCK; check that a push works there"
    )?;
    writeln!(out, "load it with:")?;
    for l in &p.load {
        writeln!(out, "  {l}")?;
    }
    Ok(())
}

/// Whether `text` holds `arg` as a whole: followed by the end, a space, a
/// newline or `<`, so `/x/env` does not match a unit naming `/x/env2`.
fn names_whole(text: &str, arg: &str) -> bool {
    text.match_indices(arg).any(|(i, _)| {
        text[i + arg.len()..]
            .chars()
            .next()
            .is_none_or(|c| matches!(c, ' ' | '\n' | '<'))
    })
}

fn report_missing(out: &mut impl std::io::Write, missing: &[String]) -> Result<()> {
    if !missing.is_empty() {
        writeln!(
            out,
            "not set here, so not written (a worker or --env names them): {}",
            missing.join(", ")
        )?;
    }
    Ok(())
}

/// Write `bytes` to a temporary file with `mode` next to `path`, then rename
/// it into place.
fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    let tmp = path.with_file_name(name);
    let r = (|| -> Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r.with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_env_file_error_does_not_echo_the_line() {
        for text in [
            "AUTOBAHN_TOKEN supersecret-value\n",
            "AUTOBAHN_TOKEN: supersecret-value=x\n",
        ] {
            let e = format!("{:#}", parse_env_file(text).unwrap_err());
            assert!(e.starts_with("line 1:"), "{e}");
            assert!(!e.contains("supersecret"), "{e}");
        }
    }

    /// A temp dir with `real/autobahn-client-1.0` and the symlink
    /// `bin/autobahn-client` to it, as a package manager installs one, and
    /// `other/autobahn-client`, a different file of the same name.
    fn install_tree() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        for d in ["real", "bin", "other"] {
            std::fs::create_dir(root.join(d)).unwrap();
        }
        let real = root.join("real/autobahn-client-1.0");
        std::fs::write(&real, "binary").unwrap();
        let link = root.join("bin/autobahn-client");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        std::fs::write(root.join("other/autobahn-client"), "another").unwrap();
        (t, root, real, link)
    }

    #[test]
    fn own_path_of_a_bare_name_is_the_path_hit_that_is_this_binary() {
        let (_t, root, real, link) = install_tree();
        let path = std::env::join_paths([root.join("other"), root.join("bin")]).unwrap();
        let got = resolve_own_path(Path::new("autobahn-client"), Some(&path), None, &real);
        assert_eq!(got, link);
        // A relative PATH entry is joined to the current directory.
        let got = resolve_own_path(
            Path::new("autobahn-client"),
            Some(std::ffi::OsStr::new("other:bin")),
            Some(&root),
            &real,
        );
        assert_eq!(got, link);
        // No entry is this binary: `current_exe`.
        let path = std::env::join_paths([root.join("other")]).unwrap();
        let got = resolve_own_path(Path::new("autobahn-client"), Some(&path), None, &real);
        assert_eq!(got, real);
        assert_eq!(
            resolve_own_path(Path::new("autobahn-client"), None, None, &real),
            real
        );
    }

    #[test]
    fn own_path_of_a_relative_path_is_joined_to_the_current_directory() {
        let (_t, root, real, link) = install_tree();
        let got = resolve_own_path(Path::new("bin/autobahn-client"), None, Some(&root), &real);
        assert_eq!(got, link);
        // A different existing file, not a file there, or no current directory: `current_exe`.
        let got = resolve_own_path(Path::new("other/autobahn-client"), None, Some(&root), &real);
        assert_eq!(got, real);
        let got = resolve_own_path(Path::new("nope/autobahn-client"), None, Some(&root), &real);
        assert_eq!(got, real);
        let got = resolve_own_path(Path::new("bin/autobahn-client"), None, None, &real);
        assert_eq!(got, real);
    }

    #[test]
    fn own_path_of_an_absolute_path_must_be_this_binary() {
        let (_t, root, real, link) = install_tree();
        assert_eq!(resolve_own_path(&link, None, None, &real), link);
        let other = root.join("other/autobahn-client");
        assert_eq!(resolve_own_path(&other, None, None, &real), real);
        let gone = root.join("bin/gone");
        assert_eq!(resolve_own_path(&gone, None, None, &real), real);
    }

    #[test]
    fn env_file_round_trips() {
        let vars = vec![
            ("A".to_string(), "x=y z".to_string()),
            ("B_2".to_string(), String::new()),
            ("PATH".to_string(), "/a:/b".to_string()),
        ];
        let text = render_env_file(&vars).unwrap();
        assert_eq!(parse_env_file(&text).unwrap(), vars);
        assert!(render_env_file(&[("A".into(), "x\ny".into())]).is_err());
        assert!(parse_env_file("1A=x\n").is_err());
        assert!(parse_env_file("novalue\n").is_err());
        assert!(parse_env_file("\n  # c\n").unwrap().is_empty());
    }

    #[test]
    fn a_unit_names_an_env_file_only_as_a_whole_argument() {
        let unit = "ExecStart=/bin/a service --env-file /x/env --every 5\n";
        assert!(names_whole(unit, "--env-file /x/env"));
        assert!(!names_whole(unit, "--env-file /x/en"));
        assert!(names_whole("a --env-file /x/env\n", "--env-file /x/env"));
        assert!(names_whole(
            "<string>/x/env</string>",
            "<string>/x/env</string>"
        ));
    }

    #[test]
    fn systemd_arguments_are_quoted() {
        assert_eq!(systemd_quote("/usr/bin/x"), "/usr/bin/x");
        assert_eq!(systemd_quote("/a b/$x%"), "\"/a b/$$x%%\"");
    }
}
