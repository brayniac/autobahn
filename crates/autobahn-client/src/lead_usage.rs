//! A lead session's token usage, read from its session transcript and
//! recorded with the server's `record_lead_usage` (AB-151).
//!
//! Claude Code writes a session's transcript to
//! `<profile>/projects/<project dir>/<session id>.jsonl`, where `<profile>`
//! is `CLAUDE_CONFIG_DIR`, else `~/.claude`. Pi, whose leads this client
//! also serves, writes to
//! `<agent dir>/sessions/<cwd slug>/<time>_<session id>.jsonl`, where
//! `<agent dir>` is `PI_CODING_AGENT_DIR`, else `~/.pi/agent` (AB-2226),
//! or directly in `PI_CODING_AGENT_SESSION_DIR` when that is set (AB-2241);
//! [`PiSessions`] names the directory.
//! Resolution tries the Claude layout first and the pi layout second, and
//! the reader the layout selects counts the right line shape. The client
//! asks the server for
//! the session's mark (the time of the last message it has recorded), reads
//! the messages after it with [`autobahn_types::lead::LeadWindows`], and
//! sends one window per UTC day and model. Only counts leave this machine.
//! A repeated call sends only what is new, and the server skips windows it
//! already has, so a retried or concurrent call does not count a message
//! twice.
//!
//! The session's subagents (reviewers, watchers, searches) write their own
//! transcripts, `<session id>/subagents/agent-<agent id>.jsonl` beside the
//! session's file (AB-181). Each is recorded the same way with its own mark,
//! which also covers the messages already counted on one of the agent's
//! reviews (`review_attempt` in [`crate::review_usage`]); a review recorded
//! later removes the agent's lead windows inside the review's window.
//!
//! The session a call records by default is the one this process started
//! with (`CLAUDE_CODE_SESSION_ID`), which stops being the one Claude Code
//! writes after `/clear` (AB-179). Claude Code sends each tool call's
//! tool-use id in the request's `_meta["claudecode/toolUseId"]` and has
//! written that `tool_use` to the caller's transcript before the call
//! arrives (captured in `tests/fixtures/claude-code-mcp-tool-call.json`).
//! [`Client::record_lead_usage_default`] finds the one transcript holding
//! that id and records it, after the default's own tail; with no id, or no
//! single transcript holding it, it records the default. A session id a
//! caller passed, and the background recorder, are recorded as named.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::json;

use autobahn_types::lead::{
    DAY_MS, LeadMark, LeadWindow, LeadWindows, NewLeadUsage, RecordedLeadUsage,
};

use crate::Client;

/// Largest session transcript read, in bytes. The largest lead transcript
/// on the dispatching machine on 2026-12-10 was 38 MB.
pub const MAX_LEAD_TRANSCRIPT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Most windows sent in one call; the server's limit
/// (`MAX_LEAD_WINDOWS`). Later days wait for the next call.
pub const MAX_WINDOWS_PER_CALL: usize = 732;
/// How often the client records a session again, after a lead's first
/// `record_lead_usage` call in this process. Each recording renews the
/// session's lead lease, also with no new message, so this is well inside
/// the server's 30-minute lease: a lead whose turn waits for a background
/// agent makes no call itself (AB-4294).
pub const LEAD_USAGE_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// How long the background recorder goes on renewing the lead lease of a
/// session with no new message: until the latest message in its transcript
/// or in any of its subagents' is this old. A lead waiting on a working
/// reviewer keeps its lease, as the reviewer writes messages of its own; a
/// terminal left open, or a lead that hangs, loses it within this and the
/// lease's 30 minutes, so other leads of the project can claim it. The
/// messages' own timestamps count, not the files' modification times: an
/// idle Claude Code session refreshes its transcript's mtime without
/// writing to it (AB-4294).
pub const LEAD_QUIET_LIMIT: Duration = Duration::from_secs(2 * 60 * 60);

/// Whether a recording with no new message renews the lead lease.
#[derive(Debug, Clone, Copy)]
enum Renew {
    /// Never: the session is not the one in use.
    No,
    /// Always: a call made by the lead.
    Yes,
    /// The background recorder: only when the latest message of the
    /// session or of one of its subagents is in `from..=to` (Unix ms), `to`
    /// being now. A message stamped after now does not count, so a wrong
    /// timestamp cannot hold the lease until its date.
    IfMessageIn { from: i64, to: i64 },
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct LeadUsageResult {
    pub project: String,
    /// The session recorded. For a call without a session id, the session
    /// whose transcript holds this call when that is not the default: see
    /// [`LeadUsageResult::switched_from`].
    pub session_id: String,
    pub transcript: String,
    /// The session's mark before this call (Unix ms); absent for a session
    /// not recorded before.
    pub since: Option<i64>,
    /// The windows sent, one per UTC day and model.
    pub windows: Vec<LeadWindow>,
    /// Windows the server stored, and those it already had.
    pub recorded: usize,
    pub skipped: usize,
    /// The session's mark after this call.
    pub mark: Option<i64>,
    /// Set when more windows were read than one call sends; the next call
    /// sends the rest.
    pub more: bool,
    /// The time (Unix ms) of the transcript's latest assistant message,
    /// recorded before or not; absent if it has none.
    pub last_message_at: Option<i64>,
    /// The session's subagent transcripts that had windows to send, each
    /// recorded after its own mark.
    pub subagents: Vec<SubagentLeadUsage>,
    /// Subagent transcripts that could not be recorded, one line each; the
    /// next call tries them again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub subagent_errors: Vec<String>,
    /// The default session (`CLAUDE_CODE_SESSION_ID`, the session this
    /// process started with), when the transcript holding this call is
    /// another session's (AB-179): after `/clear` Claude Code writes a new
    /// transcript. The default's own new messages were recorded first; see
    /// [`LeadUsageResult::default_session`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switched_from: Option<String>,
    /// What this call recorded of the default session before switching,
    /// set with [`LeadUsageResult::switched_from`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_session: Option<DefaultSessionUsage>,
    /// Whether this call renewed a lead lease the session holds in the
    /// project. The session's own recording renews it, with or without new
    /// messages. False when the session holds none there: it never claimed
    /// one (as at lead-resume's first call, before `claim_lead`), or its
    /// lease expired, was released or was forced over by another session.
    /// A lead that sees false after its claim has lost its lease. Also
    /// false for a background recording held back by [`LEAD_QUIET_LIMIT`].
    pub lease_renewed: bool,
    /// What was recorded, in a sentence. With no new message it says so and
    /// names the latest message's time. For a call without a session id it
    /// also says why the session recorded was chosen when that was not the
    /// transcript holding the call.
    pub note: String,
}

/// The default session's recording in a call that switched from it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct DefaultSessionUsage {
    pub session_id: String,
    pub recorded: usize,
    pub skipped: usize,
    /// More days of the default session wait; only a call that names it
    /// records them, as the background recorder follows the new session.
    pub more: bool,
    /// Why the default could not be recorded (its transcript is gone, or
    /// the server refused it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One subagent transcript's part of a [`LeadUsageResult`].
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SubagentLeadUsage {
    pub agent_id: String,
    /// The agent's mark before this call (Unix ms).
    pub since: Option<i64>,
    pub recorded: usize,
    pub skipped: usize,
    /// Summed input, output, cache-read and cache-write tokens of the
    /// windows sent.
    pub tokens: i64,
    pub more: bool,
}

/// One transcript's recording.
struct Recorded {
    since: Option<i64>,
    windows: Vec<LeadWindow>,
    recorded: usize,
    skipped: usize,
    mark: Option<i64>,
    more: bool,
    last: Option<i64>,
    /// The latest message at or before the time given, if one was.
    recent: Option<i64>,
    lease_renewed: bool,
    /// Nothing was sent: no window, and no renewal asked for.
    held: bool,
}

/// Input, output, cache-read and cache-write tokens of `u`, summed.
fn window_tokens(u: &autobahn_types::usage::Usage) -> i64 {
    [
        u.input_tokens,
        u.output_tokens,
        u.cache_read_tokens,
        u.cache_write_tokens,
    ]
    .into_iter()
    .flatten()
    .fold(0i64, i64::saturating_add)
}

/// The server's refusal of a window that straddles its stream's mark, the
/// session's own or a subagent's.
const STRADDLE: &str = autobahn_types::lead::MARK_STRADDLE;

/// A subagent's recording the server did not answer. The session's later
/// subagents would wait out the same retry budget, so they are not tried;
/// the session's own stream still is, once.
#[derive(Debug)]
struct NoAnswer {
    /// The subagent's latest message at or before the call's bound, if its
    /// transcript was read before the call that was not answered.
    recent: Option<i64>,
}

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "the server did not answer, so no later subagent transcript of the session \
             was tried; the next call records what was left",
        )
    }
}

impl std::error::Error for NoAnswer {}

/// `e` with [`NoAnswer`] (carrying `recent`) as its context if the server
/// did not answer the call: it ran out of its retry budget, or failed
/// without an answer. A refusal, a result with no structured content and a
/// result of the wrong shape are answers.
fn tag_no_answer(e: anyhow::Error, recent: Option<i64>) -> anyhow::Error {
    let shape = e
        .chain()
        .any(|c| c.is::<serde_json::Error>() || c.is::<crate::tracker::Unstructured>());
    if crate::tracker::is_unreachable(&e) || !(shape || crate::tracker::is_answered(&e)) {
        e.context(NoAnswer { recent })
    } else {
        e
    }
}

/// The sessions this process records every [`LEAD_USAGE_INTERVAL`], each
/// with the project it records for and the generation of its timer. One
/// timer per session: a later `record_lead_usage` call for another project
/// changes the project the timer records for, so a session's usage between
/// two recordings goes to the project named in the later one. Sessions are
/// independent: a timer runs until this process exits or a call switches
/// away from its session ([`LeadCadence::follow`]).
#[derive(Default)]
pub struct LeadCadence(std::sync::Mutex<Cadence>);

#[derive(Default)]
pub struct Cadence {
    sessions: std::collections::HashMap<String, (String, u64)>,
    next: u64,
}

impl LeadCadence {
    /// Record `session` for `project` from now on. Returns the generation
    /// of a timer the caller must start, or None when the session already
    /// has one.
    pub fn set(&self, session: &str, project: &str) -> Option<u64> {
        let mut c = self.0.lock().unwrap();
        let project = project.to_ascii_uppercase();
        if let Some(e) = c.sessions.get_mut(session) {
            e.0 = project;
            return None;
        }
        c.next += 1;
        let generation = c.next;
        c.sessions
            .insert(session.to_string(), (project, generation));
        Some(generation)
    }

    /// The project the timer of generation `generation` for `session`
    /// records for; None when that timer was stopped, so it exits. A timer
    /// started again for the session has a new generation, so the old one
    /// still exits.
    pub fn project(&self, session: &str, generation: u64) -> Option<String> {
        let c = self.0.lock().unwrap();
        c.sessions
            .get(session)
            .filter(|(_, g)| *g == generation)
            .map(|(p, _)| p.clone())
    }

    /// Stop the timer for `session`, which exits at its next interval.
    pub fn remove(&self, session: &str) -> Option<String> {
        self.0
            .lock()
            .unwrap()
            .sessions
            .remove(session)
            .map(|(p, _)| p)
    }

    /// After a call asked for session `asked` and recorded `recorded` for
    /// `project`: stop `asked`'s timer when the call switched away from it,
    /// and record `recorded` from now on (AB-179). Returns the generation
    /// of a timer the caller must start, as [`LeadCadence::set`].
    pub fn follow(&self, asked: &str, recorded: &str, project: &str) -> Option<u64> {
        if asked != recorded {
            self.remove(asked);
        }
        self.set(recorded, project)
    }
}

/// The background recorder of `session`: every `interval`, record it for
/// the project its timer of `generation` records for, until that timer is
/// stopped ([`LeadCadence::project`] returns None). Each recording renews
/// the session's lead lease, also when it has no new message as long as
/// the latest message of the session or of one of its subagents is at
/// most [`LEAD_QUIET_LIMIT`] before `now` (Unix ms, read at each tick).
/// The server refuses a renewal once the lease was released, expired or
/// taken over by another session, so this never revives a lease. The
/// task runs in the client process and ends with it, so with the session
/// that started it. `client` is read at each tick, as client.toml's server
/// can change; `report` gets each recording's project and result, and a
/// failed one does not end the loop.
#[allow(clippy::too_many_arguments)]
pub async fn record_on_cadence(
    cadence: &LeadCadence,
    session: &str,
    generation: u64,
    interval: Duration,
    now: impl Fn() -> i64,
    profile: &Path,
    client: impl Fn() -> std::sync::Arc<Client>,
    mut report: impl FnMut(&str, Result<LeadUsageResult>),
) {
    let pi = PiSessions::from_env();
    let quiet = LEAD_QUIET_LIMIT.as_millis() as i64;
    loop {
        tokio::time::sleep(interval).await;
        let Some(project) = cadence.project(session, generation) else {
            return;
        };
        let to = now();
        let renew = Renew::IfMessageIn {
            from: to - quiet,
            to,
        };
        let r = client()
            .record_one(profile, &project, session, pi.as_ref(), renew)
            .await
            .map(|r| r.1);
        report(&project, r);
    }
}

/// The time now, in Unix ms: the `now` of [`record_on_cadence`].
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// A session id: 1-64 of `[A-Za-z0-9_-]`, so it cannot leave the directory
/// it is joined to.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Where pi session files live (AB-2226). Pi writes a session to
/// `<agent dir>/sessions/<cwd slug>/<time>_<session id>.jsonl`, or, with a
/// custom session directory, to `<time>_<session id>.jsonl` directly in it
/// (`dist/core/session-manager.js`, pi 1.5.0; AB-2241).
///
/// A custom directory given with pi's `--session-dir` or its `sessionDir`
/// setting is not visible to this process, so a session there is not found.
/// `PI_SESSION_ID` and `PI_SESSION_FILE` are not read: pi sets them for the
/// commands its shell tool runs, not for the MCP servers it starts, so a
/// value here was inherited from another pi session.
#[derive(Debug, Clone, PartialEq)]
pub struct PiSessions {
    /// Where to look for `*_<session id>.jsonl`:
    /// `PI_CODING_AGENT_SESSION_DIR`, else `PI_CODING_AGENT_DIR` joined
    /// with `sessions`, else `~/.pi/agent/sessions`.
    pub dir: PathBuf,
    /// Whether `dir` is `PI_CODING_AGENT_SESSION_DIR`: files directly in it
    /// count then, as well as those one level down.
    pub custom: bool,
}

impl PiSessions {
    /// From this process's environment. `None` when no variable names a
    /// directory (`HOME` is unset too).
    pub fn from_env() -> Option<PiSessions> {
        Self::from_env_with(&|k| std::env::var(k).ok())
    }

    /// As [`PiSessions::from_env`], reading through `get` (empty means
    /// unset), so a test injects an environment of its own.
    pub fn from_env_with(get: &impl Fn(&str) -> Option<String>) -> Option<PiSessions> {
        let set = |k: &str| get(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        if let Some(dir) = set("PI_CODING_AGENT_SESSION_DIR") {
            return Some(PiSessions { dir, custom: true });
        }
        set("PI_CODING_AGENT_DIR")
            .map(|d| d.join("sessions"))
            .or_else(|| set("HOME").map(|h| h.join(".pi/agent/sessions")))
            .map(|dir| PiSessions { dir, custom: false })
    }
}

/// Whether `name`, the file name of a pi session file, is
/// `<time>_<session_id>.jsonl` for `session_id`. Pi's time carries no `_`,
/// and its session ids are UUIDs, so a suffix match with a non-empty time
/// part is the file's id being the one asked for.
fn pi_name_holds(name: &str, session_id: &str) -> bool {
    let Some(stem) = name.strip_suffix(".jsonl") else {
        return false;
    };
    let suffix = format!("_{session_id}");
    stem.len() > suffix.len() && stem.ends_with(&suffix)
}

/// Whether the first line of the pi session file at `path` contradicts
/// `session_id`: pi writes `{"type":"session","version":3,"id":"..."}` as
/// the file's first line, so a candidate whose header parses and names
/// another id is not this session's file. A file whose header cannot be
/// read or parsed is not rejected: pi has written it at creation.
fn pi_header_contradicts(path: &Path, session_id: &str) -> bool {
    use std::io::BufRead;
    let Ok(f) = std::fs::File::open(path) else {
        return false;
    };
    let mut line = String::new();
    match std::io::BufReader::new(f).read_line(&mut line) {
        Ok(0) | Err(_) => false,
        Ok(_) => serde_json::from_str::<serde_json::Value>(line.trim_end())
            .ok()
            .and_then(|v| v["id"].as_str().map(str::to_string))
            .is_some_and(|id| id != session_id),
    }
}

/// The transcript of pi session `session_id` (AB-2226): the file
/// `*_<id>.jsonl` one level down in `pi.dir`, or directly in it when it is a
/// custom session directory. A candidate whose session header names another
/// id is dropped. An error when none or several are found, as for the
/// Claude layout.
pub fn find_pi_session_transcript(pi: &PiSessions, session_id: &str) -> Result<PathBuf> {
    if !valid_id(session_id) {
        bail!("session_id must be 1-64 letters, digits, '-' or '_': {session_id:?}");
    }
    let entries = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten();
    let mut found = Vec::new();
    let mut consider = |e: std::fs::DirEntry| {
        let name = e.file_name().into_string().unwrap_or_default();
        let path = e.path();
        if pi_name_holds(&name, session_id)
            && path.is_file()
            && !pi_header_contradicts(&path, session_id)
        {
            found.push(path);
        }
    };
    for top in entries(&pi.dir) {
        entries(&top.path()).for_each(&mut consider);
        if pi.custom {
            consider(top);
        }
    }
    match found.as_slice() {
        [] => {
            let dir = pi.dir.display();
            let searched = if pi.custom {
                format!("in {dir} or {dir}/*")
            } else {
                format!("in {dir}/*")
            };
            bail!(
                "no pi session transcript *_{session_id}.jsonl {searched} (a session run with \
                 --no-session has no file; one stored elsewhere, with --session-dir or the \
                 sessionDir setting, is found only if PI_CODING_AGENT_SESSION_DIR names its \
                 directory in the env of autobahn-client's entry in pi's mcp.json)"
            )
        }
        [p] => Ok(p.clone()),
        many => bail!(
            "{} pi session transcripts for session {session_id}: {many:?}",
            many.len()
        ),
    }
}

/// The transcript of session `session_id`: Claude Code's layout under
/// `profile` first, then pi's (`pi`, when the client may be a lead under
/// pi; see [`PiSessions`]). Returns the path and whether it is a pi
/// transcript, which selects the line reader. Several transcripts under
/// the Claude layout is an error on its own and not masked by a pi hit;
/// with `pi` unset the Claude lookup decides alone.
pub fn find_session_transcript_any(
    profile: &Path,
    session_id: &str,
    pi: Option<&PiSessions>,
) -> Result<(PathBuf, bool)> {
    match find_session_transcript(profile, session_id) {
        Ok(p) => Ok((p, false)),
        // Several transcripts under the Claude layout is an error on its
        // own; a pi hit must not mask it.
        Err(e) if format!("{e:#}").contains("transcripts for session") => Err(e),
        Err(ce) => {
            let Some(pi) = pi else {
                return Err(ce);
            };
            // A profile with no projects directory (a pi lead whose
            // ~/.claude does not exist) reads as "not there", not as a
            // failed read.
            let ce = if profile.join("projects").is_dir() {
                format!("{ce:#}")
            } else {
                format!(
                    "no transcript {session_id}.jsonl under {}/projects/*",
                    profile.display()
                )
            };
            match find_pi_session_transcript(pi, session_id) {
                Ok(p) => Ok((p, true)),
                Err(pe) => bail!("{ce}; and {pe:#}"),
            }
        }
    }
}

/// The transcript of session `session_id` under `profile`. An error if none
/// or more than one is found.
pub fn find_session_transcript(profile: &Path, session_id: &str) -> Result<PathBuf> {
    if !valid_id(session_id) {
        bail!("session_id must be 1-64 letters, digits, '-' or '_': {session_id:?}");
    }
    let projects = profile.join("projects");
    let file = format!("{session_id}.jsonl");
    let mut found = Vec::new();
    let dirs =
        std::fs::read_dir(&projects).with_context(|| format!("reading {}", projects.display()))?;
    for project in dirs.flatten() {
        let p = project.path().join(&file);
        if p.is_file() {
            found.push(p);
        }
    }
    match found.as_slice() {
        [] => bail!(
            "no transcript {file} under {}/projects/*",
            profile.display()
        ),
        [p] => Ok(p.clone()),
        many => bail!(
            "{} transcripts for session {session_id}: {many:?}",
            many.len()
        ),
    }
}

/// The subagent transcripts of the session whose transcript is `session`:
/// `<session file without .jsonl>/subagents/agent-<id>.jsonl`, as (agent
/// id, path), ordered by agent id. None if the directory does not exist.
pub fn subagent_transcripts(session: &Path) -> Result<Vec<(String, PathBuf)>> {
    let dir = session.with_extension("").join("subagents");
    let rd = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut out: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_prefix("agent-")?.strip_suffix(".jsonl")?;
            (valid_id(id) && e.path().is_file()).then(|| (id.to_string(), e.path()))
        })
        .collect();
    out.sort();
    Ok(out)
}

/// The windows of the transcript at `path` after `after`, read line by
/// line, and the time of its latest message.
pub fn read_windows(path: &Path, after: Option<i64>) -> Result<(Vec<LeadWindow>, Option<i64>)> {
    read_with(path, LeadWindows::new(after))
}

/// As [`read_windows`], for a pi session transcript, whose assistant
/// lines are `"type":"message"` with `message.role` `assistant`
/// (AB-2226).
pub fn read_pi_windows(path: &Path, after: Option<i64>) -> Result<(Vec<LeadWindow>, Option<i64>)> {
    read_with(path, LeadWindows::pi(after))
}

/// As [`read_windows`], for a subagent's transcript, whose lines are all
/// sidechain lines.
pub fn read_subagent_windows(
    path: &Path,
    after: Option<i64>,
) -> Result<(Vec<LeadWindow>, Option<i64>)> {
    read_with(path, LeadWindows::subagent(after))
}

fn read_with(path: &Path, w: LeadWindows) -> Result<(Vec<LeadWindow>, Option<i64>)> {
    let (windows, last, _) = read_until(path, w)?;
    Ok((windows, last))
}

/// As [`read_with`], with [`LeadWindows::last_message_until`] as well.
fn read_until(
    path: &Path,
    mut w: LeadWindows,
) -> Result<(Vec<LeadWindow>, Option<i64>, Option<i64>)> {
    let len = std::fs::metadata(path)?.len();
    if len > MAX_LEAD_TRANSCRIPT_BYTES {
        bail!(
            "{} is {len} bytes, over the {MAX_LEAD_TRANSCRIPT_BYTES}-byte limit",
            path.display()
        );
    }
    let f = std::fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let mut r = std::io::BufReader::new(f);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if r.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        // A line Claude Code is still writing, or one not valid UTF-8, is
        // skipped; its message is read by the next call.
        if let Ok(line) = std::str::from_utf8(&buf) {
            w.feed(line.trim_end());
        }
    }
    let (last, recent) = (w.last_message(), w.last_message_until());
    Ok((w.finish(), last, recent))
}

/// How much the search for the call being served reads from a transcript at
/// a time, from the end backwards (AB-179, AB-190). Claude Code writes the
/// call's `tool_use` line before it sends the call, so the line is usually in
/// the first chunk read.
const OWNER_CHUNK: u64 = 256 * 1024;
/// The most the search reads from one transcript (AB-190). A tool result
/// written after the call's line (an image read as base64, by a parallel
/// call) can push the line past the first chunk; reading on to this bound
/// still finds it. The search of a transcript also stops at the first chunk
/// whose earliest whole line is older than [`OWNER_MTIME`], so a transcript
/// that does not hold the call costs one chunk plus what it wrote in that
/// window, up to this bound.
const OWNER_SCAN_MAX: u64 = 16 * 1024 * 1024;

/// Only transcripts modified this recently are searched for the call being
/// served: the caller's was written when the call was made. A transcript's
/// lines older than this are not read either.
const OWNER_MTIME: Duration = Duration::from_secs(10 * 60);

/// Most transcripts searched for the call being served, the most recently
/// modified first.
const OWNER_SCAN: usize = 64;

/// Whether one line of a transcript is an assistant message holding a
/// `tool_use` block with id `tool_use_id`.
fn line_holds_tool_use(line: &str, tool_use_id: &str) -> bool {
    if !line.contains(tool_use_id) {
        return false;
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
        return false;
    };
    v["type"] == "assistant"
        && v["message"]["content"].as_array().is_some_and(|c| {
            c.iter()
                .any(|b| b["type"] == "tool_use" && b["id"] == tool_use_id)
        })
}

/// Whether the transcript at `path` holds the `tool_use` with id
/// `tool_use_id`, reading at most [`OWNER_SCAN_MAX`] bytes from its end and
/// no line before the first one timed before `oldest_ms`. Adds the bytes read
/// to `read`.
fn holds_tool_use(path: &Path, tool_use_id: &str, oldest_ms: i64, read: &mut u64) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(len) = f.metadata().map(|m| m.len()) else {
        return false;
    };
    let scan = Scan {
        tool_use_id,
        chunk: OWNER_CHUNK,
        max: OWNER_SCAN_MAX,
        oldest_ms,
    };
    match scan_back(&mut f, len, &scan) {
        Ok((found, n)) => {
            *read += n;
            found
        }
        Err(_) => false,
    }
}

/// What [`scan_back`] looks for and how far.
struct Scan<'a> {
    tool_use_id: &'a str,
    /// Bytes read at a time.
    chunk: u64,
    /// Bytes read at most.
    max: u64,
    /// The search stops after a chunk whose earliest whole line has a
    /// `timestamp` before this, in ms since the epoch: lines are appended in
    /// time order, so every line before it is older still.
    oldest_ms: i64,
}

/// Search the first `len` bytes of `r` for a line holding the `tool_use` id,
/// reading `chunk` bytes at a time from offset `len` backwards, `max` bytes
/// at most, and stopping after a chunk whose earliest whole line is older
/// than `oldest_ms`. Returns whether a line holds it and how many bytes were
/// read.
///
/// Offsets are taken from the start against the `len` given, so bytes
/// appended while the search runs (the caller's own transcript grows) are
/// not read and do not shift the chunks. Each byte is searched once: a line
/// cut at a chunk's start is kept in pieces and searched, joined, when the
/// chunk before it supplies the newline that starts it. The bytes after the
/// last newline count as a line, since a finished file ends there.
fn scan_back<R: std::io::Read + std::io::Seek>(
    r: &mut R,
    len: u64,
    scan: &Scan,
) -> std::io::Result<(bool, u64)> {
    use std::io::SeekFrom;
    let Scan {
        tool_use_id,
        chunk,
        max,
        oldest_ms,
    } = *scan;
    // The line that starts before `pos` and runs to the first newline after
    // it, in pieces, latest bytes first.
    let mut pieces: Vec<Vec<u8>> = Vec::new();
    let joined = |head: &[u8], pieces: &[Vec<u8>]| {
        let mut line = Vec::with_capacity(head.len() + pieces.iter().map(Vec::len).sum::<usize>());
        line.extend_from_slice(head);
        for p in pieces.iter().rev() {
            line.extend_from_slice(p);
        }
        line
    };
    let mut pos = len;
    let mut read = 0u64;
    while pos > 0 && read < max {
        let want = chunk.min(pos).min(max - read);
        let start = pos - want;
        r.seek(SeekFrom::Start(start))?;
        let mut c = vec![0u8; want as usize];
        r.read_exact(&mut c)?;
        read += want;
        pos = start;
        let Some(last_nl) = c.iter().rposition(|b| *b == b'\n') else {
            pieces.push(c);
            continue;
        };
        // The line after this chunk's last newline is now whole.
        let after = joined(&c[last_nl + 1..], &pieces);
        if holds_line(&after, tool_use_id) {
            return Ok((true, read));
        }
        pieces.clear();
        // The whole lines between this chunk's newlines.
        let mut end = last_nl;
        let mut earliest = None;
        while let Some(nl) = c[..end].iter().rposition(|b| *b == b'\n') {
            if holds_line(&c[nl + 1..end], tool_use_id) {
                return Ok((true, read));
            }
            earliest = Some(nl + 1..end);
            end = nl;
        }
        let old = match earliest {
            Some(range) => line_before(&c[range], oldest_ms),
            None => line_before(&after, oldest_ms),
        };
        // At the file's start the bytes before the first newline are the
        // whole first line, searched after the loop.
        if old && pos > 0 {
            return Ok((false, read));
        }
        c.truncate(end);
        pieces.push(c);
    }
    // At the file's start, what is left is the first line, and it is whole.
    let found = pos == 0 && holds_line(&joined(&[], &pieces), tool_use_id);
    Ok((found, read))
}

/// Whether `line` has a top-level `timestamp` before `oldest_ms`. A line
/// without one, or not JSON, is not.
fn line_before(line: &[u8], oldest_ms: i64) -> bool {
    #[derive(serde::Deserialize)]
    struct Stamped {
        timestamp: Option<String>,
    }
    serde_json::from_slice::<Stamped>(line)
        .ok()
        .and_then(|l| l.timestamp)
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(&t).ok())
        .is_some_and(|t| t.timestamp_millis() < oldest_ms)
}

/// Whether `line`, the file's bytes of one line, holds the `tool_use` id.
fn holds_line(line: &[u8], tool_use_id: &str) -> bool {
    let Ok(text) = std::str::from_utf8(line) else {
        return false;
    };
    line_holds_tool_use(text.trim_end(), tool_use_id)
}

/// The session transcripts under `profile` (`projects/*/*.jsonl`, and their
/// subagents') that hold the `tool_use` with id `tool_use_id`, as (session
/// id, path): the transcript of the session that made the call being served
/// (AB-179).
///
/// Only transcripts modified in the last [`OWNER_MTIME`] are read, of at
/// most [`OWNER_SCAN`] sessions, the most recently modified first, and only
/// their lines from that window (see [`OWNER_SCAN_MAX`]). A call a Claude
/// Code subagent made holds its `tool_use` in
/// `<session id>/subagents/agent-<agent id>.jsonl`, not in the session's own
/// transcript, so those are searched too and are reported with the parent
/// session's id (AB-190).
pub fn transcripts_holding_tool_use(
    profile: &Path,
    tool_use_id: &str,
) -> Result<Vec<(String, PathBuf)>> {
    search_tool_use(profile, tool_use_id, std::time::SystemTime::now()).map(|(found, _)| found)
}

/// [`transcripts_holding_tool_use`] as of `now`, with the bytes it read.
fn search_tool_use(
    profile: &Path,
    tool_use_id: &str,
    now: std::time::SystemTime,
) -> Result<(Vec<(String, PathBuf)>, u64)> {
    let projects = profile.join("projects");
    let oldest = now
        .checked_sub(OWNER_MTIME)
        .unwrap_or(std::time::UNIX_EPOCH);
    let oldest_ms = oldest
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    // A modification time in the future counts as recent.
    let recent = |p: &Path| {
        p.metadata()
            .and_then(|m| m.modified())
            .ok()
            .filter(|t| *t >= oldest)
    };
    let mut cands = Vec::new();
    let dirs =
        std::fs::read_dir(&projects).with_context(|| format!("reading {}", projects.display()))?;
    for dir in dirs.flatten() {
        let Ok(files) = std::fs::read_dir(dir.path()) else {
            continue;
        };
        for e in files.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(".jsonl") else {
                continue;
            };
            if !valid_id(id) {
                continue;
            }
            let path = e.path();
            // A transcript last modified before the window was not written
            // when the call was made, so it cannot hold it and is not read.
            // A subagent can run for longer than the window while the parent
            // session writes nothing, so the session is a candidate when any
            // of its transcripts is recent (AB-190).
            let own = recent(&path);
            let agents: Vec<(std::time::SystemTime, PathBuf)> = subagent_transcripts(&path)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(_, p)| recent(&p).map(|t| (t, p)))
                .collect();
            let Some(mtime) = own.into_iter().chain(agents.iter().map(|(t, _)| *t)).max() else {
                continue;
            };
            let parent = own.map(|_| path.clone());
            let agents: Vec<PathBuf> = agents.into_iter().map(|(_, p)| p).collect();
            cands.push((mtime, id.to_string(), path, parent, agents));
        }
    }
    cands.sort_by_key(|c| std::cmp::Reverse(c.0));
    cands.truncate(OWNER_SCAN);
    let mut holding = Vec::new();
    let mut read = 0u64;
    for (_, id, path, parent, agents) in &cands {
        // A session is reported once: its own transcript when it holds the
        // call, else the subagent transcript that holds it, with the parent
        // session's id, since the session's recording reads the whole
        // directory (AB-190).
        if parent.is_some() && holds_tool_use(path, tool_use_id, oldest_ms, &mut read) {
            holding.push((id.clone(), path.clone()));
            continue;
        }
        if let Some(agent) = agents
            .iter()
            .find(|a| holds_tool_use(a, tool_use_id, oldest_ms, &mut read))
        {
            holding.push((id.clone(), agent.clone()));
        }
    }
    Ok((holding, read))
}

/// `ms` as RFC 3339, UTC.
fn rfc3339(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_else(|| ms.to_string())
}

/// [`LeadUsageResult::note`].
fn note(recorded: usize, skipped: usize, more: bool, last: Option<i64>) -> String {
    match (recorded + skipped, last) {
        (_, None) => "the transcript has no assistant message yet".into(),
        (0, Some(t)) => format!(
            "nothing new since the last recording; latest message at {}",
            rfc3339(t)
        ),
        (_, Some(t)) => format!(
            "recorded {recorded} window(s), {skipped} already recorded; latest message at {}{}",
            rfc3339(t),
            if more {
                "; more days wait for the next call"
            } else {
                ""
            }
        ),
    }
}

/// The first windows of `windows` (ordered by day) that fit one call,
/// whole days only, and whether any were left out.
fn first_call(mut windows: Vec<LeadWindow>) -> (Vec<LeadWindow>, bool) {
    if windows.len() <= MAX_WINDOWS_PER_CALL {
        return (windows, false);
    }
    let day = |w: &LeadWindow| w.started_at.div_euclid(DAY_MS);
    let mut cut = MAX_WINDOWS_PER_CALL;
    while cut > 0 && day(&windows[cut]) == day(&windows[cut - 1]) {
        cut -= 1;
    }
    windows.truncate(cut.max(1));
    (windows, true)
}

impl Client {
    /// Record lead session `session_id`'s usage since its mark for
    /// `project`, reading its transcript under `profile`, or, when it is
    /// not there, under this process's pi session locations
    /// ([`PiSessions::from_env`]).
    pub async fn record_lead_usage(
        &self,
        profile: &Path,
        project: &str,
        session_id: &str,
    ) -> Result<LeadUsageResult> {
        self.record_lead_usage_at(
            profile,
            project,
            session_id,
            PiSessions::from_env().as_ref(),
        )
        .await
    }

    /// As [`Client::record_lead_usage`], with the pi session locations
    /// passed in rather than read from the environment, so a test sets
    /// none in this process's environment.
    pub async fn record_lead_usage_at(
        &self,
        profile: &Path,
        project: &str,
        session_id: &str,
        pi: Option<&PiSessions>,
    ) -> Result<LeadUsageResult> {
        Ok(self
            .record_one(profile, project, session_id, pi, Renew::Yes)
            .await?
            .1)
    }

    /// As [`Client::record_lead_usage`], for a call that named no session:
    /// `default` is `CLAUDE_CODE_SESSION_ID`, the session this process
    /// started with, and `tool_use_id` is the call's
    /// `_meta["claudecode/toolUseId"]` (AB-179).
    ///
    /// When exactly one session transcript holds that `tool_use` and it is
    /// not the default's (after `/clear`), the default's new messages are
    /// recorded, then that session's, which the result names, with the
    /// default in [`LeadUsageResult::switched_from`]. Otherwise the default
    /// is recorded and the note says why no other session was taken.
    pub async fn record_lead_usage_default(
        &self,
        profile: &Path,
        project: &str,
        default: &str,
        tool_use_id: Option<&str>,
    ) -> Result<LeadUsageResult> {
        self.record_lead_usage_default_at(
            profile,
            project,
            default,
            tool_use_id,
            PiSessions::from_env().as_ref(),
        )
        .await
    }

    /// As [`Client::record_lead_usage_default`], with the pi session
    /// locations passed in (see [`Client::record_lead_usage_at`]).
    pub async fn record_lead_usage_default_at(
        &self,
        profile: &Path,
        project: &str,
        default: &str,
        tool_use_id: Option<&str>,
        pi: Option<&PiSessions>,
    ) -> Result<LeadUsageResult> {
        let Some(tid) = tool_use_id else {
            let mut r = self
                .record_one(profile, project, default, pi, Renew::Yes)
                .await?
                .1;
            if r.windows.is_empty() {
                r.note.push_str(
                    "; this call carried no Claude Code tool-use id, so the session recorded is \
                     the one this server started with; if that is not the session in use (after \
                     /clear), pass session_id",
                );
            }
            return Ok(r);
        };
        let prof = profile.to_path_buf();
        let t = tid.to_string();
        let owners =
            tokio::task::spawn_blocking(move || transcripts_holding_tool_use(&prof, &t)).await??;
        let (id, path) = match owners.as_slice() {
            [(id, p)] if id != default => (id.clone(), p.clone()),
            [_] => {
                return Ok(self
                    .record_one(profile, project, default, pi, Renew::Yes)
                    .await?
                    .1);
            }
            others => {
                let mut r = self
                    .record_one(profile, project, default, pi, Renew::Yes)
                    .await?
                    .1;
                r.note.push_str(&if others.is_empty() {
                    format!(
                        "; no session transcript under {}/projects holds this call (tool use \
                         {tid}), so the session recorded is the one this server started with; \
                         if that is not the session in use, pass session_id",
                        profile.display()
                    )
                } else {
                    format!(
                        "; {} session transcripts hold this call (tool use {tid}), so none was \
                         taken over the one this server started with; pass session_id",
                        others.len()
                    )
                });
                return Ok(r);
            }
        };
        let before = match self
            .record_one(profile, project, default, pi, Renew::No)
            .await
        {
            Ok((_, r)) => DefaultSessionUsage {
                session_id: default.to_string(),
                recorded: r.recorded,
                skipped: r.skipped,
                more: r.more,
                error: None,
            },
            Err(e) => DefaultSessionUsage {
                session_id: default.to_string(),
                recorded: 0,
                skipped: 0,
                more: false,
                error: Some(format!("{e:#}")),
            },
        };
        let mut r = self
            .record_one(profile, project, &id, pi, Renew::Yes)
            .await?
            .1;
        let tail = match &before.error {
            Some(e) => format!("its own messages could not be recorded ({e})"),
            None if before.more => format!(
                "its new messages were recorded first ({} window(s)), and more days wait for a \
                 call that names it",
                before.recorded
            ),
            None => format!(
                "its new messages were recorded first ({} window(s))",
                before.recorded
            ),
        };
        r.note = format!(
            "{default}, the session this server started with, is not the one that made this call; \
             recorded {id}, whose transcript {} holds it, and {tail}. {id}: {}",
            path.display(),
            r.note
        );
        r.switched_from = Some(default.to_string());
        r.default_session = Some(before);
        Ok(r)
    }

    /// Record `session_id`'s own transcript and its subagents'. Per
    /// `renew`, a session with no new message is still sent, with no
    /// window, so the server renews its lead lease. The subagents are
    /// recorded first, so that their latest message counts for
    /// [`Renew::IfMessageIn`]. A subagent call the server did not answer
    /// stops the later subagents, named in `subagent_errors`, but not the
    /// session's own stream; the call fails only if that is not answered
    /// either. A call that switches away from the default records the
    /// default with [`Renew::No`], as that session is no longer the one in
    /// use: that only stops the call with no window, so a default with a
    /// message not yet recorded is sent, and that renews its lease once.
    async fn record_one(
        &self,
        profile: &Path,
        project: &str,
        session_id: &str,
        pi: Option<&PiSessions>,
        renew: Renew,
    ) -> Result<(PathBuf, LeadUsageResult)> {
        let (path, is_pi) = find_session_transcript_any(profile, session_id, pi)?;
        let p = path.clone();
        let agents = tokio::task::spawn_blocking(move || subagent_transcripts(&p)).await??;
        let mut subagents = Vec::new();
        let mut subagent_errors = Vec::new();
        let mut seen = None;
        let until = match renew {
            Renew::IfMessageIn { to, .. } => Some(to),
            _ => None,
        };
        let mut agents = agents.into_iter();
        while let Some((agent, apath)) = agents.next() {
            // Subagent transcripts are Claude Code's layout: pi writes
            // none, and `subagent_transcripts` finds none under a pi
            // session file.
            match self
                .record_stream(
                    &apath,
                    project,
                    session_id,
                    Some(&agent),
                    false,
                    Renew::No,
                    None,
                    until,
                )
                .await
            {
                Ok(r) => {
                    seen = seen.max(r.recent);
                    if !r.windows.is_empty() {
                        subagents.push(SubagentLeadUsage {
                            tokens: r.windows.iter().map(|w| window_tokens(&w.usage)).sum(),
                            agent_id: agent,
                            since: r.since,
                            recorded: r.recorded,
                            skipped: r.skipped,
                            more: r.more,
                        });
                    }
                }
                Err(e) => {
                    let no_answer = e.downcast_ref::<NoAnswer>().map(|n| n.recent);
                    subagent_errors.push(format!("agent {agent}: {e:#}"));
                    // Its messages were read from its file, so they count as
                    // work even though the server did not answer.
                    if let Some(recent) = no_answer {
                        seen = seen.max(recent);
                        subagent_errors.extend(agents.by_ref().map(|(a, _)| {
                            format!(
                                "agent {a}: not tried, as the server did not answer agent \
                                 {agent}; the next call records it"
                            )
                        }));
                    }
                }
            }
        }
        let main = self
            .record_stream(&path, project, session_id, None, is_pi, renew, seen, until)
            .await?;
        let transcript = path.display().to_string();
        let mut note = note(main.recorded, main.skipped, main.more, main.last);
        if matches!(renew, Renew::IfMessageIn { .. }) && main.held {
            note.push_str(&format!(
                "; the session and its subagents have no message in the last {} minutes, so \
                 its lead lease was not renewed",
                LEAD_QUIET_LIMIT.as_secs() / 60
            ));
        }
        Ok((
            path,
            LeadUsageResult {
                project: project.to_string(),
                session_id: session_id.to_string(),
                transcript,
                switched_from: None,
                default_session: None,
                since: main.since,
                note,
                windows: main.windows,
                recorded: main.recorded,
                skipped: main.skipped,
                mark: main.mark,
                more: main.more,
                last_message_at: main.last,
                lease_renewed: main.lease_renewed,
                subagents,
                subagent_errors,
            },
        ))
    }

    /// Record one transcript, the session's own or subagent `agent`'s,
    /// after its mark, reading it as a pi transcript when `pi`. Per
    /// `renew`, a transcript with nothing new is sent with no window; for
    /// [`Renew::IfMessageIn`], `seen` is the latest message of the
    /// session's other transcripts, and a message after `until`, if given,
    /// is left out of it and of this transcript's.
    #[allow(clippy::too_many_arguments)]
    async fn record_stream(
        &self,
        path: &Path,
        project: &str,
        session_id: &str,
        agent: Option<&str>,
        pi: bool,
        renew: Renew,
        seen: Option<i64>,
        until: Option<i64>,
    ) -> Result<Recorded> {
        // A recording that commits between this call's mark and its send (the
        // background timer, another call, or for a subagent a review) moves
        // the mark, and the server refuses windows that straddle it. Read
        // again from the new mark, once.
        let mut retried = false;
        loop {
            let r = self
                .record_from_mark(path, project, session_id, agent, pi, renew, seen, until)
                .await;
            match r {
                Err(e) if !retried && format!("{e:#}").contains(STRADDLE) => retried = true,
                r => return r,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn record_from_mark(
        &self,
        path: &Path,
        project: &str,
        session_id: &str,
        agent: Option<&str>,
        pi: bool,
        renew: Renew,
        seen: Option<i64>,
        until: Option<i64>,
    ) -> Result<Recorded> {
        let mut args = json!({"project": project, "session_id": session_id});
        if let Some(a) = agent {
            args["agent_id"] = json!(a);
        }
        // For a subagent, a call the server did not answer stops the later
        // subagents (see [`NoAnswer`]); its other errors are only collected.
        let tag = |e: anyhow::Error, recent| {
            if agent.is_some() {
                tag_no_answer(e, recent)
            } else {
                e
            }
        };
        let mark: LeadMark = self
            .tracker
            .call("lead_usage_mark", args)
            .await
            .map_err(|e| tag(e, None))?;
        if let Some(a) = agent {
            // An older server would store the agent's windows as the
            // session's own.
            crate::review_usage::refuse_old_server(&mark, a)?;
        }
        let since = mark.mark;
        let p = path.to_path_buf();
        let sub = agent.is_some();
        let (windows, last, recent) = tokio::task::spawn_blocking(move || {
            let w = if sub {
                LeadWindows::subagent(since)
            } else if pi {
                LeadWindows::pi(since)
            } else {
                LeadWindows::new(since)
            };
            read_until(
                &p,
                match until {
                    Some(t) => w.until(t),
                    None => w,
                },
            )
        })
        .await??;
        let (windows, more) = first_call(windows);
        let renew = match renew {
            Renew::No => false,
            Renew::Yes => true,
            // `recent` is at or before `to`: a message stamped ahead of the
            // clock does not hide the recent ones.
            Renew::IfMessageIn { from, .. } => recent.max(seen).is_some_and(|t| from <= t),
        };
        let held = windows.is_empty() && !renew;
        let (recorded, skipped, mark, lease_renewed) = if held {
            (0, 0, since, false)
        } else {
            let usage = NewLeadUsage {
                session_id: session_id.to_string(),
                agent_id: agent.map(str::to_string),
                windows: windows.clone(),
            };
            let mut args = serde_json::to_value(&usage)?;
            args["project"] = json!(project);
            // With no window the server stores nothing and returns the
            // mark as it was; it still renews the session's lead lease.
            let r: RecordedLeadUsage = self
                .tracker
                .call("record_lead_usage", args)
                .await
                .map_err(|e| tag(e, recent))?;
            (r.recorded, r.skipped, r.mark, r.lease_renewed)
        };
        Ok(Recorded {
            since,
            windows,
            recorded,
            skipped,
            mark,
            more,
            last,
            recent,
            lease_renewed,
            held,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 502 is no answer; a tool error, a result with no structured
    /// content and a result of the wrong shape are answers.
    #[test]
    fn only_a_call_with_no_answer_is_tagged() {
        use crate::tracker::{PostRejected, ToolError, Unstructured};
        let failed = |e: anyhow::Error| e.context("autobahn lead_usage_mark call failed");
        let tagged = |e: anyhow::Error| {
            tag_no_answer(e, Some(7))
                .downcast_ref::<NoAnswer>()
                .map(|n| n.recent)
        };
        let shape = serde_json::from_str::<LeadMark>("1").unwrap_err();
        let shape = anyhow::Error::new(shape).context("unexpected lead_usage_mark result shape");
        let unstructured = anyhow::Error::new(Unstructured {
            tool: "lead_usage_mark".into(),
        });
        for (name, e, want) in [
            (
                "502",
                failed(PostRejected::for_test(502).into()),
                Some(Some(7)),
            ),
            (
                "504",
                failed(PostRejected::for_test(504).into()),
                Some(Some(7)),
            ),
            ("tool error", ToolError("refused".into()).into(), None),
            ("404", failed(PostRejected::for_test(404).into()), None),
            ("wrong shape", shape, None),
            ("no structured content", unstructured, None),
        ] {
            assert_eq!(tagged(e), want, "{name}");
        }
    }

    fn msg(id: &str, ts: &str) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{ts}","message":{{"id":"{id}","model":"claude-opus-5-5","content":[],"usage":{{"input_tokens":1,"output_tokens":1}}}}}}"#
        )
    }

    #[test]
    fn finds_and_reads_a_session_transcript() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("projects/-Users-x-repo");
        std::fs::create_dir_all(&dir).unwrap();
        let body = [
            msg("a", "2026-12-09T01:00:00Z"),
            msg("b", "2026-12-10T01:00:00Z"),
        ]
        .join("\n");
        // No trailing newline: the last line is still read.
        std::fs::write(dir.join("s1.jsonl"), body).unwrap();
        let p = find_session_transcript(t.path(), "s1").unwrap();
        let (w, last) = read_windows(&p, None).unwrap();
        assert_eq!(w.len(), 2);
        assert_eq!(last, Some(w[1].ended_at));
        let (after, last_after) = read_windows(&p, Some(w[0].ended_at)).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(last_after, last);
        assert!(find_session_transcript(t.path(), "s2").is_err());
        for bad in ["../s1", "a/b", ""] {
            assert!(find_session_transcript(t.path(), bad).is_err(), "{bad}");
        }
    }

    /// Write a pi session file `<time>_<id>.jsonl` under
    /// `sessions/<slug>/` with pi's session header, and return its path.
    fn pi_file(sessions: &Path, slug: &str, time: &str, id: &str, header_id: &str) -> PathBuf {
        let dir = sessions.join(slug);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!("{time}_{id}.jsonl"));
        std::fs::write(
            &p,
            format!(r#"{{"type":"session","version":3,"id":"{header_id}","cwd":"/w"}}"#) + "\n",
        )
        .unwrap();
        p
    }

    /// A pi-layout session file is found by session id; zero matches and
    /// several matches both error, as for the Claude layout; a candidate
    /// whose header names another session is dropped.
    #[test]
    fn finds_a_pi_session_transcript_by_session_id() {
        let t = tempfile::tempdir().unwrap();
        let sessions = t.path().join("agent/sessions");
        let pi = PiSessions {
            dir: sessions.clone(),
            custom: false,
        };
        assert!(
            find_pi_session_transcript(&pi, "s-1").is_err(),
            "zero matches"
        );
        let want = pi_file(
            &sessions,
            "--work--",
            "2026-12-20T06-14-18-219Z",
            "s-1",
            "s-1",
        );
        assert_eq!(find_pi_session_transcript(&pi, "s-1").unwrap(), want);
        // The same session resumed in another directory: two files, and
        // the call cannot pick one.
        pi_file(
            &sessions,
            "--other--",
            "2026-12-20T07-00-00-000Z",
            "s-1",
            "s-1",
        );
        assert!(
            find_pi_session_transcript(&pi, "s-1").is_err(),
            "several matches"
        );
        // A file named for the session whose session header names another
        // id is not the session's file.
        pi_file(
            &sessions,
            "--x--",
            "2026-12-20T08-00-00-000Z",
            "s-2",
            "other",
        );
        assert!(find_pi_session_transcript(&pi, "s-2").is_err());
        for bad in ["../s1", "a/b", ""] {
            assert!(find_pi_session_transcript(&pi, bad).is_err(), "{bad}");
        }
    }

    /// In a custom session directory pi writes the file directly, with no
    /// subdirectory; a file one level down is found too, the header check
    /// holds at both levels, and one match at each level is an error
    /// (AB-2241). In the default directory a file at the top is not a
    /// session's.
    #[test]
    fn a_custom_session_dir_holds_transcripts_directly_or_one_level_down() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("custom");
        let pi = PiSessions {
            dir: dir.clone(),
            custom: true,
        };
        let time = "2026-12-20T01-00-00-000Z";
        let direct = pi_file(&dir, "", time, "s-1", "s-1");
        assert_eq!(find_pi_session_transcript(&pi, "s-1").unwrap(), direct);
        let below = pi_file(&dir, "--w--", time, "s-2", "s-2");
        assert_eq!(find_pi_session_transcript(&pi, "s-2").unwrap(), below);

        pi_file(&dir, "", time, "s-3", "other");
        pi_file(&dir, "--w--", time, "s-3", "other");
        assert!(find_pi_session_transcript(&pi, "s-3").is_err());

        pi_file(&dir, "--w--", time, "s-1", "s-1");
        let e = find_pi_session_transcript(&pi, "s-1").unwrap_err();
        let e = format!("{e:#}");
        assert!(e.contains("2 pi session transcripts"), "{e}");

        let default = PiSessions {
            dir: dir.clone(),
            custom: false,
        };
        assert_eq!(
            find_pi_session_transcript(&default, "s-2").unwrap(),
            below,
            "one level down only"
        );
        pi_file(&dir, "", time, "s-4", "s-4");
        assert!(find_pi_session_transcript(&default, "s-4").is_err());
    }

    /// A miss names each directory searched and says which sessions are not
    /// found (AB-2241).
    #[test]
    fn a_pi_miss_names_the_directories_searched() {
        let miss = |custom| {
            let pi = PiSessions {
                dir: "/no/such".into(),
                custom,
            };
            format!("{:#}", find_pi_session_transcript(&pi, "s-1").unwrap_err())
        };
        assert!(miss(true).contains("in /no/such or /no/such/* "));
        assert!(miss(false).contains("in /no/such/* "));
        for e in [miss(true), miss(false)] {
            for want in [
                "--no-session",
                "--session-dir",
                "sessionDir setting",
                "PI_CODING_AGENT_SESSION_DIR",
            ] {
                assert!(e.contains(want), "{want}: {e}");
            }
        }
    }

    #[test]
    fn pi_session_locations_come_from_the_environment() {
        let env = |pairs: &[(&str, &str)]| {
            PiSessions::from_env_with(&|k| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            })
        };
        let at = |dir: &str, custom| {
            Some(PiSessions {
                dir: dir.into(),
                custom,
            })
        };
        assert_eq!(env(&[]), None);
        assert_eq!(
            env(&[
                ("PI_CODING_AGENT_SESSION_DIR", "/s"),
                ("PI_CODING_AGENT_DIR", "/a"),
                ("HOME", "/h"),
            ]),
            at("/s", true),
            "the session-dir override wins"
        );
        assert_eq!(
            env(&[("PI_CODING_AGENT_DIR", "/a"), ("HOME", "/h")]),
            at("/a/sessions", false)
        );
        assert_eq!(
            env(&[("PI_CODING_AGENT_SESSION_DIR", ""), ("HOME", "/h")]),
            at("/h/.pi/agent/sessions", false),
            "an empty value is unset; pi's default agent dir"
        );
    }

    /// The pi fixture's five assistant lines, one model and one day: one
    /// window with pi's usage names summed, and the mark cutting the same
    /// read where it cuts a Claude read.
    #[test]
    fn read_pi_windows_counts_the_fixture_and_honours_the_mark() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("2026-12-15T05-54-34-461Z_s.jsonl");
        std::fs::write(
            &p,
            include_str!("../tests/fixtures/pi-mcp-tool-calls.jsonl"),
        )
        .unwrap();
        let (w, last) = read_pi_windows(&p, None).unwrap();
        assert_eq!(w.len(), 1, "{w:?}");
        assert_eq!(w[0].model.as_deref(), Some("stub"));
        assert_eq!(w[0].usage.turns, Some(5));
        assert_eq!(w[0].usage.input_tokens, Some(5));
        assert_eq!(w[0].usage.output_tokens, Some(5));
        assert_eq!(w[0].usage.cache_read_tokens, Some(0));
        assert_eq!(w[0].usage.cost_usd, Some(0.0), "pi reports its cost");
        assert_eq!(last, Some(w[0].ended_at));
        let (after, last_after) = read_pi_windows(&p, Some(w[0].started_at)).unwrap();
        assert_eq!(
            after.iter().map(|w| w.usage.turns).sum::<Option<i64>>(),
            Some(4),
            "the first message is at or before the mark"
        );
        assert_eq!(last_after, last);
        // A Claude reader over the same file sees no assistant line: the
        // layouts do not mix.
        let (cw, _) = read_windows(&p, None).unwrap();
        assert!(cw.is_empty());
    }

    /// Resolution tries the Claude layout first and the pi layout second,
    /// and says which it found; a miss in both names both, and several
    /// Claude transcripts are not masked by a pi hit.
    #[test]
    fn resolution_finds_claude_first_and_pi_second() {
        let t = tempfile::tempdir().unwrap();
        let profile = t.path().join("profile");
        let sessions = t.path().join("agent/sessions");
        let pi = PiSessions {
            dir: sessions.clone(),
            custom: false,
        };
        // No profile at all (a pi lead whose ~/.claude does not exist):
        // the pi file resolves, marked as pi.
        let p = pi_file(&sessions, "--w--", "2026-12-20T06-00-00-000Z", "s-1", "s-1");
        assert_eq!(
            find_session_transcript_any(&profile, "s-1", Some(&pi)).unwrap(),
            (p, true)
        );
        // A miss in both names both places.
        let e = find_session_transcript_any(&profile, "s-2", Some(&pi)).unwrap_err();
        let e = format!("{e:#}");
        assert!(e.contains("no transcript s-2.jsonl"), "{e}");
        assert!(e.contains("no pi session transcript *_s-2.jsonl"), "{e}");
        // Claude wins, and is marked as not pi.
        let dir = profile.join("projects/-w");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("s-3.jsonl"), msg("a", "2026-12-20T01:00:00Z")).unwrap();
        assert!(
            !find_session_transcript_any(&profile, "s-3", Some(&pi))
                .unwrap()
                .1,
            "the Claude layout is marked as Claude"
        );
        // Several Claude transcripts stay an error even with a pi hit.
        let dir2 = profile.join("projects/-w2");
        std::fs::create_dir_all(&dir2).unwrap();
        std::fs::write(dir.join("s-1.jsonl"), "").unwrap();
        std::fs::write(dir2.join("s-1.jsonl"), "").unwrap();
        let e = format!(
            "{}",
            find_session_transcript_any(&profile, "s-1", Some(&pi)).unwrap_err()
        );
        assert!(e.contains("transcripts for session s-1"), "{e}");
    }

    #[test]
    fn one_timer_per_session_records_for_the_latest_project() {
        let c = LeadCadence::default();
        let g1 = c.set("s1", "web").expect("the first call starts a timer");
        assert_eq!(c.set("s1", "API"), None, "another project reuses it");
        assert_eq!(c.project("s1", g1).as_deref(), Some("API"));
        assert!(c.set("s2", "WEB").is_some(), "another session has its own");
        assert_eq!(c.project("s1", g1).as_deref(), Some("API"));
        assert_eq!(c.project("s3", g1), None);
    }

    #[test]
    fn a_call_sends_whole_days() {
        let w = |day: i64| LeadWindow {
            started_at: day * DAY_MS + 1,
            ended_at: day * DAY_MS + 2,
            model: None,
            usage: Default::default(),
        };
        // Two windows a day: the cut falls between days.
        let many: Vec<LeadWindow> = (0..MAX_WINDOWS_PER_CALL as i64)
            .flat_map(|d| [w(d), w(d)])
            .collect();
        let (sent, more) = first_call(many);
        assert!(more);
        assert_eq!(sent.len(), MAX_WINDOWS_PER_CALL);
        let (sent, more) = first_call(vec![w(0)]);
        assert!(!more);
        assert_eq!(sent.len(), 1);
    }

    /// The background recorder follows the session recorded: a call that
    /// switched away from the default stops the default's timer and starts
    /// one for the session recorded (AB-179). A call that recorded the
    /// session it asked for changes nothing else.
    #[test]
    fn the_background_recorder_follows_the_session_recorded() {
        let c = LeadCadence::default();
        let g = c
            .follow("default", "default", "web")
            .expect("a timer starts");
        assert_eq!(c.follow("default", "default", "web"), None, "one timer");
        // Another session's timer is left alone.
        let other = c.follow("other", "other", "api").unwrap();

        let live = c.follow("default", "live", "web").expect("live gets one");
        assert_eq!(c.project("default", g), None, "the default's timer exits");
        assert_eq!(c.project("live", live).as_deref(), Some("WEB"));
        assert_eq!(c.project("other", other).as_deref(), Some("API"));
        assert_eq!(c.follow("default", "live", "web"), None, "still one timer");

        // A session recorded again after its timer was stopped gets a new
        // timer, and the old one still exits.
        let again = c.follow("default", "default", "web").unwrap();
        assert_ne!(again, g);
        assert_eq!(c.project("default", g), None);
        assert_eq!(c.project("default", again).as_deref(), Some("WEB"));
    }

    /// A search for `toolu_X` that reads lines of any age.
    fn any_age(chunk: u64, max: u64) -> Scan<'static> {
        Scan {
            tool_use_id: "toolu_X",
            chunk,
            max,
            oldest_ms: i64::MIN,
        }
    }

    fn call_line(id: &str) -> String {
        format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"{id}"}}]}}}}"#
        )
    }

    /// A transcript of `n` lines with the call at `at`, other lines of
    /// varying length, newline-terminated or not.
    fn lines(n: usize, at: usize, trailing_nl: bool) -> Vec<u8> {
        let mut out = String::new();
        for i in 0..n {
            if i == at {
                out.push_str(&call_line("toolu_X"));
            } else {
                out.push_str(&format!(
                    r#"{{"type":"user","pad":"{}"}}"#,
                    "p".repeat(i * 7 % 23)
                ));
            }
            if i + 1 < n || trailing_nl {
                out.push('\n');
            }
        }
        out.into_bytes()
    }

    /// Every chunk size, every position of the call, with and without a
    /// final newline: a line cut at a chunk boundary is still found, and a
    /// file without the call is read whole and not matched.
    #[test]
    fn scan_back_finds_a_line_cut_at_any_chunk_boundary() {
        for trailing in [false, true] {
            for at in 0..5 {
                let data = lines(5, at, trailing);
                for chunk in 1..=data.len() as u64 + 1 {
                    let mut r = std::io::Cursor::new(&data);
                    let (found, _) =
                        scan_back(&mut r, data.len() as u64, &any_age(chunk, u64::MAX)).unwrap();
                    assert!(found, "at {at} chunk {chunk} trailing {trailing}");
                }
            }
            let none = lines(5, 99, trailing);
            for chunk in 1..=none.len() as u64 {
                let mut r = std::io::Cursor::new(&none);
                let (found, read) =
                    scan_back(&mut r, none.len() as u64, &any_age(chunk, u64::MAX)).unwrap();
                assert!(!found);
                assert_eq!(read, none.len() as u64, "chunk {chunk}");
            }
        }
    }

    /// The search reads at most `max` bytes: a call further back than that
    /// is not found, and one inside it is (AB-190).
    #[test]
    fn scan_back_reads_at_most_max_bytes() {
        let call = call_line("toolu_X") + "\n";
        let filler = format!("{}\n", "f".repeat(99));
        let mut data = call.clone().into_bytes();
        for _ in 0..1000 {
            data.extend_from_slice(filler.as_bytes());
        }
        let len = data.len() as u64;
        // The call's line ends 100_000 bytes from the end.
        let behind = 1000 * filler.len() as u64 + call.len() as u64;
        let mut r = std::io::Cursor::new(&data);
        let (found, read) = scan_back(&mut r, len, &any_age(4096, behind - 1)).unwrap();
        assert!(!found);
        assert_eq!(read, behind - 1);
        let mut r = std::io::Cursor::new(&data);
        let (found, read) = scan_back(&mut r, len, &any_age(4096, behind)).unwrap();
        assert!(found);
        assert!(read <= behind);
    }

    /// A file that grows on every read, as the caller's own transcript does
    /// while it is searched.
    struct Growing {
        data: Vec<u8>,
        pos: u64,
    }

    impl std::io::Read for Growing {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let start = (self.pos as usize).min(self.data.len());
            let n = out.len().min(self.data.len() - start);
            out[..n].copy_from_slice(&self.data[start..start + n]);
            self.pos += n as u64;
            // Claude Code appends a line after every read.
            self.data
                .extend_from_slice(format!("{{\"appended\":\"{}\"}}\n", "z".repeat(37)).as_bytes());
            Ok(n)
        }
    }

    impl std::io::Seek for Growing {
        fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
            self.pos = match to {
                std::io::SeekFrom::Start(n) => n,
                std::io::SeekFrom::End(d) => (self.data.len() as i64 + d) as u64,
                std::io::SeekFrom::Current(d) => (self.pos as i64 + d) as u64,
            };
            Ok(self.pos)
        }
    }

    /// Bytes appended while the search runs do not shift the chunks: the
    /// call's line, several chunks back, is still found (AB-190 review: a
    /// seek from the file's end missed it).
    #[test]
    fn scan_back_ignores_bytes_appended_during_the_search() {
        for at in 0..40 {
            let data = lines(40, at, true);
            let len = data.len() as u64;
            let mut r = Growing { data, pos: 0 };
            let (found, read) = scan_back(&mut r, len, &any_age(64, u64::MAX)).unwrap();
            assert!(found, "at {at}");
            assert!(read <= len);
        }
    }

    /// A line of `pad` bytes written at `ms`.
    fn stamped(ms: i64, pad: usize) -> String {
        format!(
            r#"{{"type":"user","timestamp":"{}","pad":"{}"}}"#,
            rfc3339(ms),
            "p".repeat(pad)
        ) + "\n"
    }

    /// The search stops after the first chunk whose earliest line is older
    /// than the window: a transcript that does not hold the call costs about
    /// what it wrote in the window plus one chunk, and a call line older than
    /// the window is not read (AB-190 review round 2).
    #[test]
    fn scan_back_stops_at_lines_older_than_the_window() {
        let oldest_ms = 1_000_000;
        let mut data = call_line("toolu_X") + "\n";
        for _ in 0..1000 {
            data.push_str(&stamped(oldest_ms - 1, 100));
        }
        let mut recent = String::new();
        for _ in 0..100 {
            recent.push_str(&stamped(oldest_ms, 100));
        }
        data.push_str(&recent);
        let len = data.len() as u64;
        let scan = Scan {
            oldest_ms,
            ..any_age(4096, u64::MAX)
        };
        let mut r = std::io::Cursor::new(data.as_bytes());
        let (found, read) = scan_back(&mut r, len, &scan).unwrap();
        assert!(!found);
        assert!(
            read <= recent.len() as u64 + 4096,
            "read {read} of {len}, {} recent",
            recent.len()
        );
        // The same file read with no window finds the call at its start.
        let mut r = std::io::Cursor::new(data.as_bytes());
        assert_eq!(
            scan_back(&mut r, len, &any_age(4096, u64::MAX)).unwrap(),
            (true, len)
        );
    }

    /// A chunk whose lines are all older than the window is searched whole
    /// before the search stops: a call line older than the window, followed
    /// in the same chunk by older lines only, is still found, both in the
    /// middle of the file and as its first line.
    #[test]
    fn scan_back_searches_the_whole_chunk_before_it_stops() {
        let oldest_ms = 1_000_000;
        let chunk = 1024;
        let call = format!(
            r#"{{"type":"assistant","timestamp":"{}","message":{{"content":[{{"type":"tool_use","id":"toolu_X"}}]}}}}"#,
            rfc3339(oldest_ms - 10)
        ) + "\n";
        let old = stamped(oldest_ms - 1, 100).repeat(3);
        let earlier = stamped(oldest_ms - 20, 100).repeat(20);
        assert!(
            earlier.len() as u64 > chunk,
            "the call is not in the first chunk"
        );
        assert!(
            ((call.clone() + &old).len() as u64) < chunk,
            "the call is in the last chunk"
        );
        for data in [earlier + &call + &old, call.clone() + &old] {
            let len = data.len() as u64;
            let scan = Scan {
                oldest_ms,
                ..any_age(chunk, u64::MAX)
            };
            let mut r = std::io::Cursor::new(data.as_bytes());
            let (found, _) = scan_back(&mut r, len, &scan).unwrap();
            assert!(found, "{data}");
        }
    }

    /// Write `body` to `path` and set its modification time `age` ago.
    fn write_aged(path: &Path, body: &str, age: Duration) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - age)
            .unwrap();
    }

    /// A transcript last modified before the window was not written when the
    /// call was made, so it is not read, even when it holds the id: a stale
    /// subagent beside a recent one, and a stale parent beside a recent
    /// subagent (AB-190 review round 2: every subagent file was read).
    #[test]
    fn transcripts_modified_before_the_window_are_not_read() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("projects/-Users-x-repo");
        let now_ms = chrono::Utc::now().timestamp_millis();
        let call = call_line("toolu_X") + "\n";
        let other = stamped(now_ms, 10);
        let fresh = Duration::ZERO;
        let stale = OWNER_MTIME + Duration::from_secs(60);

        // Session a: its parent is recent and does not hold the call; a
        // stale subagent holds it; a recent subagent does not.
        write_aged(&dir.join("a.jsonl"), &other, fresh);
        write_aged(&dir.join("a/subagents/agent-old.jsonl"), &call, stale);
        write_aged(&dir.join("a/subagents/agent-new.jsonl"), &other, fresh);
        let (found, read) =
            search_tool_use(t.path(), "toolu_X", std::time::SystemTime::now()).unwrap();
        assert!(found.is_empty(), "{found:?}");
        assert_eq!(read, 2 * other.len() as u64, "the two recent files only");

        // Session b: its stale parent holds the call; its recent subagent
        // does not. Neither the parent nor session a's stale subagent is
        // read.
        write_aged(&dir.join("b.jsonl"), &call, stale);
        write_aged(&dir.join("b/subagents/agent-c.jsonl"), &other, fresh);
        let (found, read) =
            search_tool_use(t.path(), "toolu_X", std::time::SystemTime::now()).unwrap();
        assert!(found.is_empty(), "{found:?}");
        assert_eq!(read, 3 * other.len() as u64);

        // A recent subagent holding the call is found, under its parent.
        write_aged(&dir.join("b/subagents/agent-d.jsonl"), &call, fresh);
        let (found, _) =
            search_tool_use(t.path(), "toolu_X", std::time::SystemTime::now()).unwrap();
        assert_eq!(
            found,
            vec![("b".to_string(), dir.join("b/subagents/agent-d.jsonl"))]
        );
    }

    /// Bytes one search reads on a profile the shape the AB-190 review
    /// measured at a busy moment: 17 recent sessions with 78.8 MB of
    /// transcript between them and 145 subagent files of 126.5 MB, of which
    /// 15 are recent. Each recent file wrote 100 KiB in the window. Prints
    /// the bytes read and the time for a call no transcript holds. Run with
    /// `cargo test --release -p autobahn-client measure_search -- --ignored
    /// --nocapture`.
    #[test]
    #[ignore = "a measurement; writes 205 MB"]
    fn measure_search_on_a_busy_profile() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("projects/-Users-x-repo");
        let now_ms = chrono::Utc::now().timestamp_millis();
        let old_ms = now_ms - 2 * OWNER_MTIME.as_millis() as i64;
        // `total` bytes, the last 100 KiB of them written in the window.
        let body = |total: usize| {
            let line = stamped(old_ms, 1000);
            let recent_line = stamped(now_ms, 1000);
            let mut s = String::with_capacity(total + line.len());
            while s.len() + 100 * 1024 < total {
                s.push_str(&line);
            }
            while s.len() < total {
                s.push_str(&recent_line);
            }
            s
        };
        let parent = body(78_800_000 / 17);
        let agent = body(126_500_000 / 145);
        let stale = OWNER_MTIME + Duration::from_secs(60);
        let mut files = 0u64;
        for i in 0..17 {
            write_aged(&dir.join(format!("s{i}.jsonl")), &parent, Duration::ZERO);
            files += parent.len() as u64;
            // 145 subagent files over 17 sessions, 15 of them recent.
            for j in 0..(145 / 17 + usize::from(i < 145 % 17)) {
                let age = if j == 0 && i < 15 {
                    Duration::ZERO
                } else {
                    stale
                };
                write_aged(
                    &dir.join(format!("s{i}/subagents/agent-{j}.jsonl")),
                    &agent,
                    age,
                );
                files += agent.len() as u64;
            }
        }
        let start = std::time::Instant::now();
        let (found, read) =
            search_tool_use(t.path(), "toolu_none", std::time::SystemTime::now()).unwrap();
        let took = start.elapsed();
        assert!(found.is_empty());
        println!("profile {files} bytes; one search read {read} bytes in {took:?}");
    }

    #[test]
    fn a_tool_use_line_is_matched_by_its_block_id() {
        let fx: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/claude-code-mcp-tool-call.json"
        ))
        .unwrap();
        let line = fx["transcript_line_found_at_scan"].to_string();
        let id = fx["tools_call"]["params"]["_meta"]["claudecode/toolUseId"]
            .as_str()
            .unwrap();
        assert!(line_holds_tool_use(&line, id));
        assert!(!line_holds_tool_use(&line, "toolu_other"));
        // The id in a tool result or a user message is not the call.
        let result = format!(
            r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"{id}"}}]}}}}"#
        );
        assert!(!line_holds_tool_use(&result, id));
    }
}
