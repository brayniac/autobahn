//! `autobahn-client notices`: the dispatched jobs on this machine a lead has
//! not been told about. A job is reported when it ended other than
//! `succeeded`, when it is still running two minutes past its deadline,
//! when its supervisor is gone without having written a final state, or when
//! the release kept for a running client or the next client start could
//! not be sent (`release_rejected`).
//!
//! The command reads the job records in `<state_dir>/supervisors/` and
//! needs no server or token, so a Claude Code hook or a pi extension can
//! run it. It always exits 0.
//!
//! Each notice has a key (`<job id>:<kind>`). A caller passes a session id;
//! the keys reported to that session are kept in
//! `<state_dir>/notices/<sha256 of the session id>.seen`, so each notice
//! reaches a session once. `--all` ignores and does not update that file.
//!
//! A job's end that the reading profile already received through `wait_job`,
//! `job_status` or `cancel_job` is not a notice, with or without `--all`.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Parser;
use serde_json::{Value, json};

use crate::dispatch::WORKER_ENV;
use crate::jobfiles::{self, End, LOCK_FILE, Layout, Phase, State};
use crate::procs;

/// A job that ended is reported for this long after it ended.
pub const WINDOW: Duration = Duration::from_secs(24 * 3600);
/// A running job is overdue this long after its deadline. At the deadline
/// the supervisor sends the worker's group SIGTERM, then SIGKILL after up
/// to 60 s, and moves to `finishing`. It records a move of the deadline of
/// more than 5 s (progress, time the machine spent suspended) within 10 s,
/// and an `extend_job` within about 1 s. Time suspended during the 60 s
/// moves the recorded deadline later within about 1 s of waking.
/// So a job still `running` after this has a supervisor that is not acting
/// on its deadline.
pub const OVERDUE_GRACE: Duration = Duration::from_secs(120);
/// Seen-marker files not written for this long are removed.
const MARKER_TTL: Duration = Duration::from_secs(14 * 24 * 3600);
/// At most this many notices are printed per call; the rest stay unseen and
/// are printed by the next call. Claude Code replaces hook output over
/// 10,000 characters with a file path and a preview, and a notice line can
/// be about 450 characters.
pub const MAX_PER_CALL: usize = 15;
/// Sessions in the dispatching profile other than the dispatching session
/// are told of a notice only this long after the notice first existed (the
/// job's end, when it became overdue or lost its supervisor, or when a client
/// start renamed its kept release to `release.rejected.json`), and only if
/// the dispatching session has not taken it by then. It lets a notice reach
/// someone when the dispatching session ended or was resumed under another
/// id.
pub const FALLBACK_DELAY: Duration = Duration::from_secs(30 * 60);
/// The session id used when the caller passes none.
pub const DEFAULT_SESSION: &str = "default";

/// Print the dispatched jobs on this machine that ended other than
/// succeeded (`failed`, `timed_out`, `canceled`, `start_failed`,
/// `terminated`, `supervisor_lost`), are overdue, have no live supervisor
/// and no final state (`supervisor_gone`), or have a kept release that
/// could not be sent, and that this session has not been told about.
/// Prints nothing when there is nothing new. Always exits 0.
#[derive(Parser, Debug)]
#[command(name = "autobahn-client notices")]
pub struct Args {
    /// The caller's session id. Each notice is printed once per session id.
    #[arg(long, env = "AUTOBAHN_SESSION")]
    pub session: Option<String>,
    /// Print every current notice, ignoring and not updating the session's
    /// seen-marker. A failure this profile already received through
    /// `wait_job`, `job_status` or `cancel_job` is not a notice.
    #[arg(long)]
    pub all: bool,
    /// Read a hook's JSON input on stdin (session/conversation id, event)
    /// and print the hook's JSON output for `claude` (Claude Code) or
    /// `antigravity` (Antigravity).
    #[arg(long, value_parser = ["claude", "antigravity"])]
    pub hook: Option<String>,
    /// Where job records live. Default: ~/.local/state/autobahn. A profile
    /// whose client uses another state directory sets AUTOBAHN_STATE_DIR in
    /// its Claude Code settings `env`, so the hook reads the same one.
    #[arg(long, env = "AUTOBAHN_STATE_DIR")]
    pub state_dir: Option<PathBuf>,
    /// Report only jobs dispatched from this Claude Code profile (a
    /// `CLAUDE_CONFIG_DIR`). Default: the `CLAUDE_CONFIG_DIR` of this
    /// process, else ~/.claude.
    #[arg(long, conflicts_with = "any_profile")]
    pub profile: Option<PathBuf>,
    /// Report jobs of every profile, including records with no profile. A
    /// failure this profile already received through `wait_job`, `job_status`
    /// or `cancel_job` is not a notice.
    #[arg(long)]
    pub any_profile: bool,
}

/// Which jobs a caller is told about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// Every job. Holds the reading client's own profile, if it can be told:
    /// a failure that profile already received is left out (AB-99).
    Any(Option<String>),
    /// Jobs whose recorded dispatcher profile is this one. A record with no
    /// dispatcher (written by a client before AB-123) is not in any profile.
    Profile(String),
}

impl Scope {
    fn admits(&self, st: &State) -> bool {
        match self {
            Scope::Any(_) => true,
            Scope::Profile(p) => st.dispatcher.as_ref().is_some_and(|d| &d.profile == p),
        }
    }

    /// Whether the reading profile already received the job's done state
    /// through `wait_job` or `job_status` (AB-99). A read by any other
    /// profile does not count.
    fn received(&self, st: &State) -> bool {
        let reader = match self {
            Scope::Any(reader) => reader.as_deref(),
            Scope::Profile(p) => Some(p.as_str()),
        };
        reader.is_some_and(|p| st.reported_profiles.contains(p))
    }
}

/// One thing a lead should hear about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// `<job id>:<kind>`; the seen-marker holds these.
    pub key: String,
    pub job: String,
    pub task: String,
    pub worker: String,
    /// The job's `end` (`failed`, `timed_out`, ...), or `overdue`, or
    /// `supervisor_gone`, or `release_rejected`.
    pub state: String,
    pub error: Option<String>,
    pub attempt: Option<String>,
    /// The job's `dispatcher.session`, if recorded.
    pub dispatcher_session: Option<String>,
    /// The job's `dispatcher.socket`, if recorded.
    pub dispatcher_socket: Option<String>,
    /// When the notice first existed, in ms since the epoch; the
    /// [`FALLBACK_DELAY`] counts from here.
    pub since_ms: u64,
}

/// Every current notice in `layout`, by job id.
pub fn collect(layout: &Layout, scope: &Scope, now_ms: u64) -> Vec<Notice> {
    let mut out = Vec::new();
    for id in layout.job_ids() {
        let ctl = layout.ctl(&id);
        let Ok(st) = jobfiles::read_state(&ctl) else {
            continue;
        };
        if !scope.admits(&st) {
            continue;
        }
        if let Some(n) = notice_for(&id, &ctl, &st, scope, now_ms) {
            out.push(n);
        }
        if let Some(n) = rejected_release(&id, &ctl, &st, now_ms) {
            out.push(n);
        }
    }
    out.extend(lead_notices(&layout.state_dir, now_ms));
    out
}

/// The `worker` of a notice the leads loop raised.
pub const LEAD_WORKER: &str = "(lead)";

/// The notices of the service's leads loop (`crate::leads`): tmux missing,
/// the socket path too long, unsandboxed workers, a failed launch, a lead
/// that keeps dying, and the automatic-work budget (AB-2514, AB-3628,
/// written by the loop and by `dispatch`): ahead of pace, spent, burn
/// window open, burn window's allowance spent, or unreadable. Each is reported
/// while it holds, and a budget notice expires at the window reset it is
/// about (`crate::leads::current_notices`), so it does not outlive its
/// window when nothing re-evaluates that subscription. A new one (another
/// message or start) has a new key, except a budget notice, whose message
/// moves with the live percentage: it keeps its key while its state holds,
/// and each state is a different kind (`crate::leads::set_budget_notice`).
fn lead_notices(state_dir: &Path, now_ms: u64) -> Vec<Notice> {
    crate::leads::current_notices(state_dir, now_ms as i64)
        .into_iter()
        .map(|n| Notice {
            key: format!("lead:{}:{}:{}", n.project, n.kind, n.since_ms),
            job: if n.project.is_empty() {
                "leads".into()
            } else {
                crate::leads::state::session_name(&n.project)
            },
            task: n.project.clone(),
            worker: LEAD_WORKER.into(),
            state: n.kind,
            error: Some(n.message),
            attempt: None,
            dispatcher_session: None,
            dispatcher_socket: None,
            since_ms: n.since_ms.max(0) as u64,
        })
        .collect()
}

/// A done job whose kept release a client start could not send.
///
/// A release that got no response is kept in `release.pending.json`, and
/// the job ends other than `succeeded` (`failed`, or the worker's own end
/// such as `timed_out`) with an error that names the file, so the notice
/// for that end covers it. A running client or the next client start sends
/// it, and renames it `release.rejected.json` when the server refused them,
/// the task was claimed, released, completed or moved since, or the kept
/// file could not be read. The job's record does not change then, so this is
/// a separate notice: the worker's handoff did not reach the server.
fn rejected_release(id: &str, ctl: &Path, st: &State, now_ms: u64) -> Option<Notice> {
    if st.phase != Phase::Done {
        return None;
    }
    use std::os::unix::fs::MetadataExt;
    let file = ctl.join(crate::supervisor::REJECTED_RELEASE_FILE);
    let meta = std::fs::metadata(&file).ok()?;
    // The rename keeps the mtime of the pending file, written when the
    // release was kept; the rename itself updates the inode's ctime.
    let at_ms = (meta.ctime().max(0) as u64).saturating_mul(1000);
    if now_ms.saturating_sub(at_ms) > WINDOW.as_millis() as u64 {
        return None;
    }
    Some(Notice {
        key: format!("{id}:release_rejected"),
        job: id.to_string(),
        task: st.job.task.clone(),
        worker: st.job.worker.clone(),
        state: "release_rejected".into(),
        error: Some(format!(
            "the release and handoff kept for a running client or the next \
             client start were not sent: the server refused them, the task \
             was claimed, released, completed or moved since, or the kept \
             file could not be read; they are in {}",
            file.display()
        )),
        attempt: st.job.attempt.clone(),
        dispatcher_session: dispatcher_session(st),
        dispatcher_socket: dispatcher_socket(st),
        since_ms: at_ms,
    })
}

fn dispatcher_session(st: &State) -> Option<String> {
    st.dispatcher.as_ref().and_then(|d| d.session.clone())
}

fn dispatcher_socket(st: &State) -> Option<String> {
    st.dispatcher.as_ref().and_then(|d| d.socket.clone())
}

fn notice_for(id: &str, ctl: &Path, st: &State, scope: &Scope, now_ms: u64) -> Option<Notice> {
    let make = |state: &str, error: Option<String>, since_ms: u64| Notice {
        key: format!("{id}:{state}"),
        job: id.to_string(),
        task: st.job.task.clone(),
        worker: st.job.worker.clone(),
        state: state.to_string(),
        error,
        attempt: st.job.attempt.clone(),
        dispatcher_session: dispatcher_session(st),
        dispatcher_socket: dispatcher_socket(st),
        since_ms,
    };
    if st.phase == Phase::Done {
        let end = st.end.as_ref()?;
        if !reported(end) {
            return None;
        }
        // AB-99: the lead of this profile already has the failure.
        if scope.received(st) {
            return None;
        }
        // The end time, not the last state write: later writes (a kept
        // release sent on a client start, gc's warnings) move `updated_at_ms`.
        let ended = st.ended_at_ms.unwrap_or(st.updated_at_ms);
        if now_ms.saturating_sub(ended) > WINDOW.as_millis() as u64 {
            return None;
        }
        return Some(make(end.as_str(), st.job.error.clone(), ended));
    }
    // Not done: the supervisor (or dispatch, or a recovery) holds the lock
    // for as long as it owns the job. A lock anyone can take means the
    // owner is gone. The lock is released when `_free` drops.
    if let Ok(Some(_free)) = procs::try_lock_existing(&ctl.join(LOCK_FILE)) {
        // Read the state again under the lock: the owner may have written
        // `done` and exited after the read above.
        match jobfiles::read_state(ctl) {
            Ok(now) if now.phase == Phase::Done => return notice_for(id, ctl, &now, scope, now_ms),
            Ok(_) => {}
            // Gone or unreadable now: skip it, as `collect` does.
            Err(_) => return None,
        }
        return Some(make(
            "supervisor_gone",
            Some(format!(
                "no process owns this job; its record stopped in phase {}{}{}",
                st.phase,
                st.job
                    .error
                    .as_ref()
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default(),
                st.token_refused
                    .as_ref()
                    .map(|w| format!("; {w}"))
                    .unwrap_or_default()
            )),
            st.updated_at_ms,
        ));
    }
    if st.phase == Phase::Running
        && let Some(deadline) = deadline_ms(ctl, st)
        && now_ms > deadline.saturating_add(OVERDUE_GRACE.as_millis() as u64)
    {
        return Some(make(
            "overdue",
            Some(format!(
                "still running {} s past its deadline",
                (now_ms - deadline) / 1000
            )),
            deadline.saturating_add(OVERDUE_GRACE.as_millis() as u64),
        ));
    }
    None
}

/// Whether a job that ended this way is reported. An end written by a
/// newer client is reported, so it is seen rather than dropped.
fn reported(end: &End) -> bool {
    match end {
        End::Failed
        | End::TimedOut
        | End::Canceled
        | End::StartFailed
        | End::Terminated
        | End::SupervisorLost
        | End::WorkerUnknown
        | End::Unknown(_) => true,
        End::Succeeded => false,
    }
}

/// The job's deadline: `deadline_ms`, or for a record written before that
/// field existed, the last state write (the worker's start) plus the spec's
/// timeout.
fn deadline_ms(ctl: &Path, st: &State) -> Option<u64> {
    if let Some(d) = st.deadline_ms {
        return Some(d);
    }
    let spec = jobfiles::read_spec(ctl).ok()?;
    (spec.timeout_ms > 0).then(|| st.updated_at_ms.saturating_add(spec.timeout_ms))
}

/// The notices as text for a lead, or an empty string when there are none.
pub fn render(notices: &[Notice]) -> String {
    if notices.is_empty() {
        return String::new();
    }
    let mut s = format!(
        "autobahn: {} dispatched job(s) on this machine need attention:\n",
        notices.len()
    );
    for n in notices.iter().filter(|n| n.worker == LEAD_WORKER) {
        s.push_str(&format!(
            "- automatic lead {}: {}\n",
            if n.task.is_empty() {
                "(all projects)"
            } else {
                &n.task
            },
            one_line(n.error.as_deref().unwrap_or(&n.state))
        ));
    }
    let jobs: Vec<&Notice> = notices.iter().filter(|n| n.worker != LEAD_WORKER).collect();
    if jobs.is_empty() {
        s.push_str("`autobahn-client leads` shows the leads' state; `leads check` says why one does not launch.\n");
        return s;
    }
    for n in jobs {
        s.push_str(&format!(
            "- {} job {}: worker {} {}",
            n.task, n.job, n.worker, n.state
        ));
        if let Some(e) = &n.error {
            s.push_str(&format!(": {}", one_line(e)));
        }
        match &n.attempt {
            Some(a) => s.push_str(&format!(" (attempt {a})")),
            None => s.push_str(" (no attempt recorded)"),
        }
        s.push('\n');
    }
    s.push_str(
        "Handle each as the au:delegate skill describes: check the job with job_status, review \
         its attempt and record the review with autobahn-client's review_attempt (with \
         reviewer_agent_id, the reviewer subagent's agent id), then re-dispatch the task, take \
         it over, or release it.\n",
    );
    s
}

/// The characters a notice's reason keeps. A `supervisor_gone` notice for a
/// refused token carries the advice of where it is corrected, which runs
/// past 300 characters with the service's sentence (AB-4852).
const LINE_CAP: usize = 600;

fn one_line(s: &str) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > LINE_CAP {
        let mut t: String = flat.chars().take(LINE_CAP).collect();
        t.push('…');
        t
    } else {
        flat
    }
}

/// The seen-marker for one session.
pub struct Marker {
    path: PathBuf,
}

impl Marker {
    /// The file name is a sha256 of the session id, so any id gives a
    /// name of fixed length; a hex encoding of a long id would pass the
    /// file system's 255-byte name limit and fail every write.
    pub fn new(state_dir: &Path, session: &str) -> Self {
        use sha2::{Digest, Sha256};
        let digest: String = Sha256::digest(session.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Self {
            path: state_dir.join("notices").join(format!("{digest}.seen")),
        }
    }

    /// The keys this session has been shown.
    pub fn read(&self) -> BTreeSet<String> {
        std::fs::read_to_string(&self.path)
            .map(|s| s.lines().map(String::from).collect())
            .unwrap_or_default()
    }

    /// Replace the keys, through a temporary file and a rename.
    pub fn write(&self, keys: &BTreeSet<String>) -> std::io::Result<()> {
        let dir = self.path.parent().expect("marker has a parent");
        std::fs::create_dir_all(dir)?;
        let tmp = self
            .path
            .with_extension(format!("seen.{}.tmp", std::process::id()));
        let mut body = String::new();
        for k in keys {
            body.push_str(k);
            body.push('\n');
        }
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, &self.path)
    }

    fn lock_path(&self) -> PathBuf {
        self.path.with_extension("lock")
    }
}

/// The caller of `take`: its session id and, when known, the
/// `CLAUDE_CODE_MESSAGING_SOCKET` of its Claude Code process.
#[derive(Debug, Clone, Copy)]
pub struct Caller<'a> {
    pub session: &'a str,
    pub socket: Option<&'a str>,
}

/// [`take_as`] for a caller with no known socket.
pub fn take(layout: &Layout, scope: &Scope, session: &str, all: bool, now_ms: u64) -> Vec<Notice> {
    take_as(
        layout,
        scope,
        Caller {
            session,
            socket: None,
        },
        all,
        now_ms,
    )
}

/// The new notices for `caller`, recording them as seen; every current
/// notice, unrecorded, with `all`.
pub fn take_as(
    layout: &Layout,
    scope: &Scope,
    caller: Caller<'_>,
    all: bool,
    now_ms: u64,
) -> Vec<Notice> {
    let session = caller.session;
    let current = collect(layout, scope, now_ms);
    if all {
        return current;
    }
    let marker = Marker::new(&layout.state_dir, session);
    let _ = std::fs::create_dir_all(layout.state_dir.join("notices"));
    // Serialise callers of one session; continue unlocked if locking fails.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(marker.lock_path())
        .ok();
    if let Some(f) = &lock {
        let _ = procs::lock_blocking(f);
        // Opening does not change the lock file's mtime; refresh it so
        // `prune_markers` does not remove the lock of a session in use.
        let _ = f.set_modified(std::time::SystemTime::now());
    }
    let seen = marker.read();
    // Only a profile scope narrows by session; `--any-profile` reports every
    // job to every session.
    let by_session = matches!(scope, Scope::Profile(_));
    let fresh: Vec<Notice> = current
        .iter()
        .filter(|n| !seen.contains(&n.key))
        .filter(|n| !by_session || for_session(&layout.state_dir, n, caller, now_ms))
        // `job_status` on a `supervisor_gone` job starts its recovery. When
        // the phase it stopped in gives no outcome, the recovery ends it
        // `supervisor_lost`, which is the same failure. When the outcome is
        // known (after `finish` returned, or while uploading), the recovery
        // ends it with the worker's result, which is reported: it carries
        // the attempt id.
        .filter(|n| {
            !(n.state == End::SupervisorLost.as_str()
                && seen.contains(&format!("{}:supervisor_gone", n.job)))
        })
        .take(MAX_PER_CALL)
        .cloned()
        .collect();
    if fresh.is_empty() {
        // Keep the marker of a session in use from being pruned.
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&marker.path) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
    } else {
        // Keep only keys whose job record still exists, so the file stays
        // bounded by the records on disk.
        // A lead notice's key stays while the notice holds.
        let mut live: BTreeSet<String> = layout.job_ids().into_iter().collect();
        live.extend(
            current
                .iter()
                .filter(|n| n.worker == LEAD_WORKER)
                .map(|n| n.key.clone()),
        );
        let kept = |k: &String| {
            live.contains(k) || k.split(':').next().is_some_and(|id| live.contains(id))
        };
        let mut keys: BTreeSet<String> = seen.into_iter().filter(|k| kept(k)).collect();
        keys.extend(fresh.iter().map(|n| n.key.clone()));
        if let Err(e) = marker.write(&keys) {
            eprintln!("autobahn-client notices: writing the seen-marker: {e}");
        }
        // A session that is the dispatcher only by its socket (its id
        // changed after `/clear`) is not the one `for_session` checks for
        // `dispatcher.session`; record what it took in the socket's marker.
        if let Some(sock) = caller.socket {
            let taken: Vec<&Notice> = fresh
                .iter()
                .filter(|n| n.dispatcher_socket.as_deref() == Some(sock))
                .collect();
            if !taken.is_empty() {
                let sm = Marker::new(&layout.state_dir, sock);
                let mut sk: BTreeSet<String> = sm.read().into_iter().filter(|k| kept(k)).collect();
                sk.extend(taken.iter().map(|n| n.key.clone()));
                if let Err(e) = sm.write(&sk) {
                    eprintln!("autobahn-client notices: writing the socket marker: {e}");
                }
            }
        }
    }
    prune_markers(&layout.state_dir.join("notices"));
    fresh
}

/// Whether `caller` is told of `n`: the dispatching session at once, any
/// other session only after [`FALLBACK_DELAY`] and only if the dispatching
/// session has not taken the notice. A notice with no recorded dispatching
/// session goes to every session.
///
/// The dispatching session is the one whose id equals `dispatcher.session`,
/// or whose Claude Code process has the recorded `dispatcher.socket`. The
/// dispatcher has taken the notice when the key is in the marker of
/// `dispatcher.session` or in the marker of the socket (written by a caller
/// that matched by socket, see `take_as`).
fn for_session(state_dir: &Path, n: &Notice, caller: Caller<'_>, now_ms: u64) -> bool {
    let Some(d) = n.dispatcher_session.as_deref() else {
        return true;
    };
    if d == caller.session
        || matches!((n.dispatcher_socket.as_deref(), caller.socket),
            (Some(a), Some(b)) if a == b)
    {
        return true;
    }
    if now_ms < n.since_ms.saturating_add(FALLBACK_DELAY.as_millis() as u64) {
        return false;
    }
    let mut taken = Marker::new(state_dir, d).read();
    if let Some(sock) = n.dispatcher_socket.as_deref() {
        taken.extend(Marker::new(state_dir, sock).read());
    }
    // The dispatcher told of `supervisor_gone` has the same failure as the
    // `supervisor_lost` that recovery ends it with (see `take_as`).
    !(taken.contains(&n.key)
        || n.state == End::SupervisorLost.as_str()
            && taken.contains(&format!("{}:supervisor_gone", n.job)))
}

/// Remove seen-marker and lock files not modified in [`MARKER_TTL`].
fn prune_markers(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > MARKER_TTL);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// What a Claude Code hook prints for `text` on `event`, or `None` to print
/// nothing.
pub fn claude_hook_output(event: &str, text: &str) -> Option<Value> {
    if text.is_empty() {
        return None;
    }
    match event {
        "Stop" | "SubagentStop" => Some(json!({ "decision": "block", "reason": text })),
        "SessionStart" | "UserPromptSubmit" | "PostToolUse" => Some(json!({
            "hookSpecificOutput": { "hookEventName": event, "additionalContext": text }
        })),
        _ => None,
    }
}

/// What an Antigravity hook prints for `text` on `event`, or `None` for an
/// unsupported event. On a supported event with no notices, returns `{}` so
/// Antigravity's protojson parser always receives a JSON object.
pub fn antigravity_hook_output(event: &str, text: &str) -> Option<Value> {
    match event {
        "Stop" => {
            if text.is_empty() {
                Some(json!({}))
            } else {
                Some(json!({ "decision": "continue", "reason": text }))
            }
        }
        "SessionStart" | "PreInvocation" => {
            if text.is_empty() {
                Some(json!({}))
            } else {
                Some(json!({
                    "injectSteps": [
                        { "systemMessage": { "systemMessage": text } }
                    ]
                }))
            }
        }
        _ => None,
    }
}

/// Handles an Antigravity hook payload `v` against `layout` and `scope`.
fn run_antigravity_hook(
    v: &Value,
    layout: &Layout,
    scope: &Scope,
    fallback_session: Option<&str>,
    all: bool,
    now: u64,
) -> Option<Value> {
    let event = v["hookEventName"].as_str().unwrap_or("");
    antigravity_hook_output(event, "x")?;
    // PreInvocation fires before every model call in a turn; only check at the
    // start of the turn (invocationNum 0, or absent).
    if event == "PreInvocation"
        && v.get("invocationNum")
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 0)
    {
        return Some(json!({}));
    }
    if event == "Stop" {
        // A Stop after a Stop hook already kept the turn going: let it end, and
        // leave anything new for the next prompt.
        if v["continuationActive"].as_bool() == Some(true) {
            return Some(json!({}));
        }
        // Only force continuation on normal turn completion, not cancellation,
        // errors, or budget/invocation limits.
        if v["terminationReason"]
            .as_str()
            .is_some_and(|r| !r.is_empty() && r != "NO_TOOL_CALL")
        {
            return Some(json!({}));
        }
    }
    let session = v["conversationId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| fallback_session.map(String::from))
        .unwrap_or_else(|| DEFAULT_SESSION.to_string());
    let caller = Caller {
        session: &session,
        socket: None,
    };
    let text = render(&take_as(layout, scope, caller, all, now));
    antigravity_hook_output(event, &text)
}

/// The `notices` subcommand. Always returns 0.
pub fn main(args: &[String]) -> i32 {
    let argv = std::iter::once("notices".to_string()).chain(args.iter().cloned());
    let a = match Args::try_parse_from(argv) {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return 0;
        }
    };
    let is_antigravity = a.hook.as_deref() == Some("antigravity");
    let noop = || {
        if is_antigravity {
            let _ = writeln!(std::io::stdout(), "{{}}");
        }
        0
    };
    // A dispatched worker is not a lead; its jobs are not its to handle.
    if std::env::var(WORKER_ENV).is_ok_and(|v| !v.is_empty()) {
        return noop();
    }
    let Some(state_dir) = a.state_dir.clone().or_else(|| {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state/autobahn"))
    }) else {
        return noop();
    };
    let layout = Layout::new(&state_dir);
    let now = jobfiles::now_ms();
    // The profile this process reads as: `--profile`, else its
    // `CLAUDE_CONFIG_DIR`, else ~/.claude.
    let given = a.profile.as_ref().map(|p| p.display().to_string());
    let env = std::env::var("CLAUDE_CONFIG_DIR").ok();
    let home = std::env::var("HOME").ok();
    let reader = jobfiles::profile_dir(given.as_deref().or(env.as_deref()), home.as_deref());
    let scope = if a.any_profile {
        Scope::Any(reader)
    } else {
        match reader {
            Some(p) => Scope::Profile(p),
            // No profile can be told: report nothing rather than everything.
            None => return noop(),
        }
    };
    match a.hook.as_deref() {
        Some("claude") => {
            let mut input = String::new();
            let _ = std::io::stdin().read_to_string(&mut input);
            let v: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
            let event = v["hook_event_name"].as_str().unwrap_or("");
            // A stop that a stop hook already blocked: let it end, and
            // leave anything new for the next prompt.
            if v["stop_hook_active"].as_bool() == Some(true) {
                return 0;
            }
            // The hook's own session id comes first, so an exported
            // AUTOBAHN_SESSION does not merge every session's marker.
            let session = v["session_id"]
                .as_str()
                .map(String::from)
                .or_else(|| a.session.clone())
                .unwrap_or_else(|| DEFAULT_SESSION.to_string());
            if claude_hook_output(event, "x").is_none() {
                return 0;
            }
            let socket = std::env::var("CLAUDE_CODE_MESSAGING_SOCKET")
                .ok()
                .filter(|v| !v.is_empty());
            let caller = Caller {
                session: &session,
                socket: socket.as_deref(),
            };
            let text = render(&take_as(&layout, &scope, caller, a.all, now));
            if let Some(out) = claude_hook_output(event, &text) {
                let _ = writeln!(std::io::stdout(), "{out}");
            }
        }
        Some("antigravity") => {
            let mut input = String::new();
            let _ = std::io::stdin().read_to_string(&mut input);
            let v: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
            let out = run_antigravity_hook(&v, &layout, &scope, a.session.as_deref(), a.all, now)
                .unwrap_or_else(|| json!({}));
            let _ = writeln!(std::io::stdout(), "{out}");
        }
        Some(_) => {}
        None => {
            let session = a.session.as_deref().unwrap_or(DEFAULT_SESSION);
            let text = render(&take(&layout, &scope, session, a.all, now));
            let _ = write!(std::io::stdout(), "{text}");
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Billing;
    use crate::dispatch::{Job, JobState};

    /// The stop-hook path (`collect` via `lead_notices`) drops an expired
    /// budget notice and removes its file: it reads
    /// `leads::current_notices`, never the raw files.
    #[test]
    fn an_expired_budget_notice_is_not_collected() {
        let tmp = tempfile::tempdir().unwrap();
        let sd = tmp.path();
        crate::leads::set_budget_notice(
            sd,
            "a",
            Some((
                crate::leads::BudgetState::Burn,
                "the burn window is open",
                Some(100),
            )),
            50,
        );
        assert_eq!(lead_notices(sd, 99).len(), 1);
        assert!(lead_notices(sd, 100).is_empty());
        // The expired file is removed, so the raw read is empty too.
        assert!(crate::leads::read_notices(sd).is_empty());
    }

    fn job(id: &str, task: &str) -> Job {
        Job {
            id: id.into(),
            task: task.into(),
            worker: "claude-opus".into(),
            agent: "claude-code".into(),
            model: None,
            billing: Billing::Subscription,
            state: JobState::Running,
            branch: "b".into(),
            base: "HEAD".into(),
            warnings: vec![],
            worktree: "/w".into(),
            cleaned_up: false,
            repo: "/r".into(),
            log: "/l".into(),
            exit_code: None,
            error: None,
            code: None,
            handoff: None,
            base_commit: "abc".into(),
            attempt: None,
            phase: None,
            end: None,
            queue: None,
            deadline_ms: None,
            max_deadline_ms: None,
            last_progress_ms: None,
            last_progress: None,
            stopped_after_result: false,
            group: None,
            group_slot: None,
            role: None,
        }
    }

    struct Fixture {
        dir: tempfile::TempDir,
        layout: Layout,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let layout = Layout::new(dir.path());
            Self { dir, layout }
        }

        /// Write a job record; `f` adjusts it. Creates the lock file
        /// unlocked.
        fn put(&self, id: &str, task: &str, f: impl FnOnce(&mut State)) {
            let ctl = self.layout.ctl(id);
            std::fs::create_dir_all(&ctl).unwrap();
            std::fs::write(ctl.join(LOCK_FILE), b"").unwrap();
            let mut st = State::new(job(id, task), "ready".into(), "w".into());
            f(&mut st);
            let keep = st.updated_at_ms;
            jobfiles::write_state(&ctl, &mut st, false).unwrap();
            if keep != 0 {
                // write_state stamps now; restore a chosen time.
                st.updated_at_ms = keep;
                let b = serde_json::to_vec(&st).unwrap();
                std::fs::write(ctl.join(jobfiles::STATE_FILE), b).unwrap();
            }
        }

        /// Hold job `id`'s lock, as its supervisor would.
        fn hold(&self, id: &str) -> std::fs::File {
            procs::try_lock(&self.layout.ctl(id).join(LOCK_FILE))
                .unwrap()
                .expect("lock free")
        }

        fn take(&self, session: &str) -> Vec<Notice> {
            take(
                &self.layout,
                &Scope::Any(None),
                session,
                false,
                jobfiles::now_ms(),
            )
        }
    }

    fn done(end: End, error: &str, attempt: &str) -> impl FnOnce(&mut State) {
        let error = error.to_string();
        let attempt = attempt.to_string();
        move |s| {
            s.phase = Phase::Done;
            s.end = Some(end);
            s.job.state = JobState::Failed;
            s.job.error = Some(error);
            s.job.attempt = Some(attempt);
        }
    }

    fn from_profile(p: &'static str) -> impl FnOnce(&mut State) {
        move |s| {
            done(End::Failed, "boom", "att")(s);
            s.dispatcher = Some(jobfiles::DispatcherId {
                profile: p.into(),
                client_config: None,
                session: None,
                socket: None,
            });
        }
    }

    fn collect_for(fx: &Fixture, scope: &Scope) -> Vec<String> {
        let mut v: Vec<String> = collect(&fx.layout, scope, jobfiles::now_ms())
            .into_iter()
            .map(|n| n.job)
            .collect();
        v.sort();
        v
    }

    #[test]
    fn a_job_is_reported_to_its_dispatchers_profile_only() {
        let fx = Fixture::new();
        fx.put("ja", "AB-1", from_profile("/p/a"));
        fx.put("jb", "AB-2", from_profile("/p/b"));
        assert_eq!(collect_for(&fx, &Scope::Profile("/p/a".into())), ["ja"]);
        assert_eq!(collect_for(&fx, &Scope::Profile("/p/b".into())), ["jb"]);
        assert!(collect_for(&fx, &Scope::Profile("/p/c".into())).is_empty());
        let n = take(
            &fx.layout,
            &Scope::Profile("/p/b".into()),
            "s",
            false,
            jobfiles::now_ms(),
        );
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].task, "AB-2");
    }

    /// A failed job dispatched from profile `/p/a` by session `disp`
    /// (or by no recorded session), ended at `ended_ms`.
    fn dispatched_by(session: Option<&'static str>, ended_ms: u64) -> impl FnOnce(&mut State) {
        move |s| {
            from_profile("/p/a")(s);
            s.dispatcher.as_mut().unwrap().session = session.map(String::from);
            s.updated_at_ms = ended_ms;
        }
    }

    fn take_at(fx: &Fixture, scope: &Scope, session: &str, now_ms: u64) -> Vec<Notice> {
        take(&fx.layout, scope, session, false, now_ms)
    }

    const END: u64 = 1_000_000_000_000;
    const DELAY: u64 = FALLBACK_DELAY.as_millis() as u64;

    #[test]
    fn the_dispatching_session_gets_the_notice_at_once() {
        let fx = Fixture::new();
        fx.put("j", "AB-1", dispatched_by(Some("disp"), END));
        let scope = Scope::Profile("/p/a".into());
        assert_eq!(take_at(&fx, &scope, "disp", END + 1).len(), 1);
    }

    #[test]
    fn another_session_in_the_profile_waits_for_the_fallback_delay() {
        let fx = Fixture::new();
        fx.put("j", "AB-1", dispatched_by(Some("disp"), END));
        let scope = Scope::Profile("/p/a".into());
        assert!(take_at(&fx, &scope, "other", END + 1).is_empty());
        assert!(take_at(&fx, &scope, "other", END + DELAY - 1).is_empty());
        // Not recorded as seen while it waits: it arrives once the delay is up.
        assert_eq!(take_at(&fx, &scope, "other", END + DELAY).len(), 1);
    }

    #[test]
    fn after_the_delay_another_session_gets_it_only_if_the_dispatcher_has_not_taken_it() {
        let fx = Fixture::new();
        fx.put("j1", "AB-1", dispatched_by(Some("disp"), END));
        fx.put("j2", "AB-2", dispatched_by(Some("disp"), END));
        let scope = Scope::Profile("/p/a".into());
        // The dispatcher takes j1 and j2, then j3 is added that it has not seen.
        assert_eq!(take_at(&fx, &scope, "disp", END + 1).len(), 2);
        fx.put("j3", "AB-3", dispatched_by(Some("disp"), END));
        let n = take_at(&fx, &scope, "other", END + DELAY);
        assert_eq!(n.iter().map(|n| n.job.as_str()).collect::<Vec<_>>(), ["j3"]);
    }

    /// [`dispatched_by`] with the dispatcher's socket recorded.
    fn dispatched_by_socket(
        session: &'static str,
        socket: Option<&'static str>,
        ended_ms: u64,
    ) -> impl FnOnce(&mut State) {
        move |s| {
            dispatched_by(Some(session), ended_ms)(s);
            s.dispatcher.as_mut().unwrap().socket = socket.map(String::from);
        }
    }

    fn take_sock(fx: &Fixture, session: &str, socket: Option<&str>, now_ms: u64) -> Vec<Notice> {
        take_as(
            &fx.layout,
            &Scope::Profile("/p/a".into()),
            Caller { session, socket },
            false,
            now_ms,
        )
    }

    #[test]
    fn the_dispatcher_matched_by_socket_under_another_session_id_gets_the_notice_at_once() {
        let fx = Fixture::new();
        fx.put(
            "j",
            "AB-1",
            dispatched_by_socket("disp", Some("/s/1.sock"), END),
        );
        // After `/clear` the hook's session id differs; the socket does not.
        assert_eq!(
            take_sock(&fx, "cleared", Some("/s/1.sock"), END + 1).len(),
            1
        );
        // A session of another Claude Code process still waits.
        assert!(take_sock(&fx, "other", Some("/s/2.sock"), END + 1).is_empty());
        assert!(take_sock(&fx, "bare", None, END + 1).is_empty());
    }

    #[test]
    fn after_the_socket_matched_dispatcher_takes_a_notice_others_get_nothing_after_the_delay() {
        let fx = Fixture::new();
        fx.put(
            "j1",
            "AB-1",
            dispatched_by_socket("disp", Some("/s/1.sock"), END),
        );
        assert_eq!(
            take_sock(&fx, "cleared", Some("/s/1.sock"), END + 1).len(),
            1
        );
        fx.put(
            "j2",
            "AB-2",
            dispatched_by_socket("disp", Some("/s/1.sock"), END),
        );
        let n = take_sock(&fx, "other", Some("/s/2.sock"), END + DELAY);
        // Only the notice the dispatcher has not taken falls back.
        assert_eq!(n.iter().map(|n| n.job.as_str()).collect::<Vec<_>>(), ["j2"]);
    }

    #[test]
    fn the_socket_marker_drops_keys_whose_record_is_gone() {
        let fx = Fixture::new();
        fx.put(
            "j1",
            "AB-1",
            dispatched_by_socket("disp", Some("/s/1.sock"), END),
        );
        assert_eq!(take_sock(&fx, "c1", Some("/s/1.sock"), END + 1).len(), 1);
        fx.layout.remove_ctl("j1");
        fx.put(
            "j2",
            "AB-2",
            dispatched_by_socket("disp", Some("/s/1.sock"), END),
        );
        assert_eq!(take_sock(&fx, "c2", Some("/s/1.sock"), END + 1).len(), 1);
        let keys = Marker::new(fx.dir.path(), "/s/1.sock").read();
        assert!(!keys.iter().any(|k| k.starts_with("j1:")), "{keys:?}");
        assert!(keys.iter().any(|k| k.starts_with("j2:")), "{keys:?}");
    }

    #[test]
    fn with_no_socket_recorded_only_the_session_id_matches() {
        let fx = Fixture::new();
        fx.put("j", "AB-1", dispatched_by_socket("disp", None, END));
        assert!(take_sock(&fx, "cleared", Some("/s/1.sock"), END + 1).is_empty());
        assert_eq!(take_sock(&fx, "disp", Some("/s/1.sock"), END + 1).len(), 1);
    }

    #[test]
    fn the_delay_counts_from_the_end_not_from_a_later_state_write() {
        let fx = Fixture::new();
        fx.put("j", "AB-1", |s| {
            dispatched_by(Some("disp"), END + 10 * DELAY)(s);
            s.ended_at_ms = Some(END);
        });
        let scope = Scope::Profile("/p/a".into());
        // `updated_at_ms` is 10 delays after the end; the delay runs from the end.
        assert_eq!(take_at(&fx, &scope, "other", END + DELAY).len(), 1);
    }

    #[test]
    fn a_supervisor_gone_notice_the_dispatcher_took_is_not_repeated_as_supervisor_lost() {
        let fx = Fixture::new();
        fx.put("j", "AB-1", |s| {
            dispatched_by(Some("disp"), END)(s);
            s.phase = Phase::Running;
            s.end = None;
        });
        let scope = Scope::Profile("/p/a".into());
        let n = take_at(&fx, &scope, "disp", END + 1);
        assert_eq!(n[0].state, "supervisor_gone");
        // Recovery ends the record `supervisor_lost`.
        fx.put("j", "AB-1", |s| {
            dispatched_by(Some("disp"), END)(s);
            s.end = Some(End::SupervisorLost);
        });
        assert!(take_at(&fx, &scope, "other", END + DELAY).is_empty());
        // Control: a dispatcher that never took `supervisor_gone` lets it fall back.
        fx.put("k", "AB-2", |s| {
            dispatched_by(Some("other_disp"), END)(s);
            s.end = Some(End::SupervisorLost);
        });
        assert_eq!(take_at(&fx, &scope, "other", END + DELAY).len(), 1);
    }

    #[test]
    fn the_delay_for_a_rejected_release_counts_from_the_rename() {
        use std::os::unix::fs::MetadataExt;
        let fx = Fixture::new();
        let now = jobfiles::now_ms();
        fx.put("j", "AB-1", |s| {
            dispatched_by(Some("disp"), now)(s);
            s.end = Some(End::Succeeded);
        });
        let file = fx
            .layout
            .ctl("j")
            .join(crate::supervisor::REJECTED_RELEASE_FILE);
        std::fs::write(&file, b"{}").unwrap();
        let ctime = std::fs::metadata(&file).unwrap().ctime() as u64 * 1000;
        let scope = Scope::Profile("/p/a".into());
        assert!(take_at(&fx, &scope, "other", ctime + DELAY - 1).is_empty());
        let n = take_at(&fx, &scope, "other", ctime + DELAY);
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].state, "release_rejected");
    }

    #[test]
    fn a_record_without_a_dispatching_session_goes_to_every_session_in_the_profile() {
        let fx = Fixture::new();
        fx.put("j", "AB-1", dispatched_by(None, END));
        let scope = Scope::Profile("/p/a".into());
        assert_eq!(take_at(&fx, &scope, "s1", END + 1).len(), 1);
        assert_eq!(take_at(&fx, &scope, "s2", END + 1).len(), 1);
    }

    #[test]
    fn any_profile_and_all_ignore_the_dispatching_session() {
        let fx = Fixture::new();
        fx.put("j", "AB-1", dispatched_by(Some("disp"), END));
        assert_eq!(take_at(&fx, &Scope::Any(None), "other", END + 1).len(), 1);
        let scope = Scope::Profile("/p/a".into());
        assert_eq!(take(&fx.layout, &scope, "other", true, END + 1).len(), 1);
    }

    #[test]
    fn the_delay_counts_from_when_a_job_became_overdue() {
        let fx = Fixture::new();
        let _held = {
            fx.put("j", "AB-1", |s| {
                s.phase = Phase::Running;
                s.deadline_ms = Some(END);
                s.dispatcher = Some(jobfiles::DispatcherId {
                    profile: "/p/a".into(),
                    client_config: None,
                    session: Some("disp".into()),
                    socket: None,
                });
            });
            fx.hold("j")
        };
        let scope = Scope::Profile("/p/a".into());
        let overdue = END + OVERDUE_GRACE.as_millis() as u64;
        assert!(take_at(&fx, &scope, "other", overdue + DELAY - 1).is_empty());
        assert_eq!(take_at(&fx, &scope, "other", overdue + DELAY).len(), 1);
        // The dispatching session was never told, so it still is, at once.
        assert_eq!(take_at(&fx, &scope, "disp", overdue + 1).len(), 1);
    }

    #[test]
    fn a_job_record_with_no_profile_is_not_reported_to_a_profile() {
        let fx = Fixture::new();
        fx.put("jold", "AB-1", done(End::Failed, "boom", "att"));
        assert!(collect_for(&fx, &Scope::Profile("/p/a".into())).is_empty());
        assert_eq!(collect_for(&fx, &Scope::Any(None)), ["jold"]);
    }

    #[test]
    fn any_profile_reports_every_job() {
        let fx = Fixture::new();
        fx.put("ja", "AB-1", from_profile("/p/a"));
        fx.put("jb", "AB-2", from_profile("/p/b"));
        fx.put("jold", "AB-3", done(End::Failed, "boom", "att"));
        assert_eq!(collect_for(&fx, &Scope::Any(None)), ["ja", "jb", "jold"]);
    }

    #[test]
    fn a_rejected_release_follows_the_jobs_profile() {
        let fx = Fixture::new();
        fx.put("ja", "AB-1", |s| {
            from_profile("/p/a")(s);
            s.job.state = JobState::Succeeded;
            s.end = Some(End::Succeeded);
        });
        let ctl = fx.layout.ctl("ja");
        std::fs::write(ctl.join(crate::supervisor::REJECTED_RELEASE_FILE), b"{}").unwrap();
        assert_eq!(collect_for(&fx, &Scope::Profile("/p/a".into())), ["ja"]);
        assert!(collect_for(&fx, &Scope::Profile("/p/b".into())).is_empty());
    }

    #[test]
    fn a_failed_job_is_reported_with_task_worker_state_error_and_attempt() {
        let fx = Fixture::new();
        fx.put(
            "j1",
            "AB-1",
            done(End::Failed, "worker exited with exit status: 1", "att-1"),
        );
        let n = fx.take("s1");
        assert_eq!(n.len(), 1, "{n:?}");
        let text = render(&n);
        for want in [
            "AB-1",
            "j1",
            "claude-opus",
            "failed",
            "worker exited with exit status: 1",
            "attempt att-1",
        ] {
            assert!(text.contains(want), "{want:?} missing from {text}");
        }
    }

    #[test]
    fn a_timed_out_job_is_reported() {
        let fx = Fixture::new();
        fx.put(
            "j1",
            "AB-2",
            done(End::TimedOut, "worker timed out after 60s", "att-2"),
        );
        let n = fx.take("s1");
        assert_eq!(n.len(), 1, "{n:?}");
        assert_eq!(n[0].state, "timed_out");
        assert_eq!(n[0].key, "j1:timed_out");
    }

    #[test]
    fn a_canceled_job_is_reported_and_a_succeeded_one_is_not() {
        let fx = Fixture::new();
        fx.put("j1", "AB-3", done(End::Canceled, "canceled", "att-3"));
        fx.put("j2", "AB-4", |s| {
            s.phase = Phase::Done;
            s.end = Some(End::Succeeded);
        });
        let n = fx.take("s1");
        assert_eq!(n.iter().map(|n| n.job.as_str()).collect::<Vec<_>>(), ["j1"]);
    }

    #[test]
    fn a_job_whose_supervisor_died_without_a_final_state_is_reported() {
        let fx = Fixture::new();
        // Running, lock free: the supervisor is gone.
        fx.put("dead", "AB-5", |s| s.phase = Phase::Running);
        // Running, lock held, deadline ahead: a live job, not reported.
        fx.put("live", "AB-6", |s| {
            s.phase = Phase::Running;
            s.deadline_ms = Some(jobfiles::now_ms() + 3_600_000);
        });
        let _held = fx.hold("live");
        let n = fx.take("s1");
        assert_eq!(n.len(), 1, "{n:?}");
        assert_eq!(n[0].job, "dead");
        assert_eq!(n[0].state, "supervisor_gone");
        assert!(
            n[0].error.as_deref().unwrap().contains("phase running"),
            "{n:?}"
        );
    }

    #[test]
    fn a_job_running_past_its_deadline_is_reported_as_overdue() {
        let fx = Fixture::new();
        let now = jobfiles::now_ms();
        fx.put("late", "AB-7", |s| {
            s.phase = Phase::Running;
            s.deadline_ms = Some(now - OVERDUE_GRACE.as_millis() as u64 - 1000);
        });
        // Past the deadline but inside the grace: the supervisor is killing it.
        fx.put("killing", "AB-8", |s| {
            s.phase = Phase::Running;
            s.deadline_ms = Some(now - 1000);
        });
        let _a = fx.hold("late");
        let _b = fx.hold("killing");
        let n = fx.take("s1");
        assert_eq!(n.len(), 1, "{n:?}");
        assert_eq!(n[0].job, "late");
        assert_eq!(n[0].state, "overdue");
    }

    #[test]
    fn nothing_new_prints_nothing() {
        let fx = Fixture::new();
        assert_eq!(render(&fx.take("s1")), "");
        // An old failure, outside the window, is not new either.
        fx.put("old", "AB-9", |s| {
            done(End::Failed, "x", "a")(s);
            s.updated_at_ms = jobfiles::now_ms() - WINDOW.as_millis() as u64 - 1000;
        });
        assert_eq!(render(&fx.take("s1")), "");
        assert_eq!(claude_hook_output("Stop", ""), None);
    }

    #[test]
    fn the_seen_marker_reports_a_job_once_per_session_id() {
        let fx = Fixture::new();
        fx.put("j1", "AB-10", done(End::TimedOut, "timed out", "a1"));
        assert_eq!(fx.take("s1").len(), 1);
        assert_eq!(fx.take("s1").len(), 0, "second call in s1 repeats");
        assert_eq!(fx.take("s2").len(), 1, "s2 never saw it");
        assert_eq!(fx.take("s2").len(), 0);
        // --all ignores the marker and does not consume.
        assert_eq!(
            take(
                &fx.layout,
                &Scope::Any(None),
                "s1",
                true,
                jobfiles::now_ms()
            )
            .len(),
            1
        );
        // A new failure still reaches s1.
        fx.put("j2", "AB-11", done(End::Failed, "boom", "a2"));
        let n = fx.take("s1");
        assert_eq!(n.iter().map(|n| n.job.as_str()).collect::<Vec<_>>(), ["j2"]);
        // The marker drops keys whose record is gone.
        fx.layout.remove_ctl("j1");
        fx.put("j3", "AB-12", done(End::Failed, "boom", "a3"));
        fx.take("s1");
        let keys = Marker::new(fx.dir.path(), "s1").read();
        assert!(!keys.iter().any(|k| k.starts_with("j1:")), "{keys:?}");
    }

    #[test]
    fn a_recovered_supervisor_gone_job_is_not_reported_again_as_supervisor_lost() {
        let fx = Fixture::new();
        fx.put("dead", "AB-14", |s| s.phase = Phase::Running);
        let n = fx.take("s1");
        assert_eq!(n.len(), 1, "{n:?}");
        assert_eq!(n[0].state, "supervisor_gone");
        // A recovery ends the job `supervisor_lost`.
        fx.put("dead", "AB-14", done(End::SupervisorLost, "recovered", "a"));
        assert!(fx.take("s1").is_empty(), "same failure reported twice");
        // A session that never saw `supervisor_gone` gets `supervisor_lost`.
        let n = fx.take("s2");
        assert_eq!(n.len(), 1, "{n:?}");
        assert_eq!(n[0].state, "supervisor_lost");
    }

    #[test]
    fn at_most_max_per_call_notices_are_printed_and_the_rest_wait() {
        let fx = Fixture::new();
        let total = MAX_PER_CALL + 3;
        for i in 0..total {
            fx.put(&format!("j{i:02}"), "AB-15", done(End::Failed, "x", "a"));
        }
        assert_eq!(fx.take("s1").len(), MAX_PER_CALL);
        assert_eq!(fx.take("s1").len(), 3);
        assert!(fx.take("s1").is_empty());
    }

    #[test]
    fn a_rejected_kept_release_is_reported_after_the_failure() {
        let fx = Fixture::new();
        fx.put(
            "j1",
            "AB-16",
            done(
                End::Failed,
                "the release is kept in release.pending.json",
                "a1",
            ),
        );
        let n = fx.take("s1");
        assert_eq!(n.len(), 1, "{n:?}");
        assert_eq!(n[0].state, "failed");
        // A running client or the next client start, two days after the release was kept, could
        // not send it and renamed the file.
        let ctl = fx.layout.ctl("j1");
        let pending = ctl.join(crate::supervisor::PENDING_RELEASE_FILE);
        std::fs::write(&pending, b"{}").unwrap();
        let kept_at = std::time::SystemTime::now() - Duration::from_secs(2 * 24 * 3600);
        std::fs::File::options()
            .write(true)
            .open(&pending)
            .unwrap()
            .set_modified(kept_at)
            .unwrap();
        // set_modified sets the ctime too; wait past it so the rename's own
        // ctime update is what the check below sees. Both ctimes come from
        // the kernel's clock, so the comparison does not depend on how far
        // that clock lags the wall clock.
        use std::os::unix::fs::MetadataExt;
        let c0 = std::fs::metadata(&pending).unwrap().ctime();
        std::thread::sleep(Duration::from_millis(1100));
        let rejected = ctl.join(crate::supervisor::REJECTED_RELEASE_FILE);
        std::fs::rename(&pending, &rejected).unwrap();
        let c1 = std::fs::metadata(&rejected).unwrap().ctime();
        assert!(c1 > c0, "rename left ctime at {c1} (was {c0})");
        let n = fx.take("s1");
        assert_eq!(n.len(), 1, "{n:?}");
        assert_eq!(n[0].state, "release_rejected");
        assert!(
            n[0].error
                .as_deref()
                .unwrap()
                .contains("release.rejected.json"),
            "{n:?}"
        );
        assert!(fx.take("s1").is_empty());
        // Not for a job that is not done.
        fx.put("j2", "AB-17", |s| s.phase = Phase::Running);
        let _held = fx.hold("j2");
        let ctl = fx.layout.ctl("j2");
        std::fs::write(ctl.join(crate::supervisor::REJECTED_RELEASE_FILE), b"{}").unwrap();
        assert!(fx.take("s1").is_empty());
    }

    #[test]
    fn a_long_session_id_gets_a_working_seen_marker() {
        let fx = Fixture::new();
        fx.put("j1", "AB-13", done(End::Failed, "boom", "a1"));
        let long = "s".repeat(300);
        assert_eq!(fx.take(&long).len(), 1);
        assert_eq!(fx.take(&long).len(), 0, "a 300-byte session id repeats");
    }

    #[test]
    fn claude_hook_output_blocks_stop_and_adds_context_on_prompt() {
        let stop = claude_hook_output("Stop", "msg").unwrap();
        assert_eq!(stop["decision"], "block");
        assert_eq!(stop["reason"], "msg");
        let p = claude_hook_output("UserPromptSubmit", "msg").unwrap();
        assert_eq!(p["hookSpecificOutput"]["additionalContext"], "msg");
        assert_eq!(p["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit");
        assert_eq!(claude_hook_output("Notification", "msg"), None);
    }

    #[test]
    fn antigravity_hook_output_continues_stop_and_injects_system_message() {
        let stop = antigravity_hook_output("Stop", "msg").unwrap();
        assert_eq!(stop["decision"], "continue");
        assert_eq!(stop["reason"], "msg");
        assert_eq!(antigravity_hook_output("Stop", ""), Some(json!({})));

        for event in ["SessionStart", "PreInvocation"] {
            let out = antigravity_hook_output(event, "msg").unwrap();
            assert_eq!(
                out["injectSteps"][0]["systemMessage"]["systemMessage"],
                "msg"
            );
            assert_eq!(antigravity_hook_output(event, ""), Some(json!({})));
        }
        assert_eq!(antigravity_hook_output("PostToolUse", "msg"), None);
    }

    #[test]
    fn antigravity_hook_handles_events_and_guards() {
        let fx = Fixture::new();
        let now = jobfiles::now_ms();
        let scope = Scope::Any(None);
        fx.put("j1", "AB-20", done(End::Failed, "boom", "a1"));

        // PreInvocation with invocationNum > 0 is skipped without consuming.
        let skipped = run_antigravity_hook(
            &json!({
                "hookEventName": "PreInvocation",
                "conversationId": "conv-1",
                "invocationNum": 1
            }),
            &fx.layout,
            &scope,
            None,
            false,
            now,
        );
        assert_eq!(skipped, Some(json!({})));

        // PreInvocation with invocationNum 0 reports and marks seen.
        let first = run_antigravity_hook(
            &json!({
                "hookEventName": "PreInvocation",
                "conversationId": "conv-1",
                "invocationNum": 0
            }),
            &fx.layout,
            &scope,
            None,
            false,
            now,
        )
        .unwrap();
        assert!(
            first["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .unwrap()
                .contains("AB-20")
        );

        // Second call in the same conversation sees nothing new.
        let second = run_antigravity_hook(
            &json!({
                "hookEventName": "SessionStart",
                "conversationId": "conv-1"
            }),
            &fx.layout,
            &scope,
            None,
            false,
            now,
        );
        assert_eq!(second, Some(json!({})));

        // Stop skips when continuationActive is true or terminationReason is
        // not NO_TOOL_CALL, without consuming the notice for conv-2.
        let active = run_antigravity_hook(
            &json!({
                "hookEventName": "Stop",
                "conversationId": "conv-2",
                "continuationActive": true,
                "terminationReason": "NO_TOOL_CALL"
            }),
            &fx.layout,
            &scope,
            None,
            false,
            now,
        );
        assert_eq!(active, Some(json!({})));

        let canceled = run_antigravity_hook(
            &json!({
                "hookEventName": "Stop",
                "conversationId": "conv-2",
                "continuationActive": false,
                "terminationReason": "USER_CANCELED"
            }),
            &fx.layout,
            &scope,
            None,
            false,
            now,
        );
        assert_eq!(canceled, Some(json!({})));

        // Normal Stop reports the notice with decision: "continue".
        let stop = run_antigravity_hook(
            &json!({
                "hookEventName": "Stop",
                "conversationId": "conv-2",
                "continuationActive": false,
                "terminationReason": "NO_TOOL_CALL"
            }),
            &fx.layout,
            &scope,
            None,
            false,
            now,
        )
        .unwrap();
        assert_eq!(stop["decision"], "continue");
        assert!(stop["reason"].as_str().unwrap().contains("AB-20"));
    }
}
