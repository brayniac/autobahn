//! A lead session's token usage, read from its Claude Code transcript and
//! recorded with the server's `record_lead_usage` (AB-151).
//!
//! Claude Code writes a session's transcript to
//! `<profile>/projects/<project dir>/<session id>.jsonl`, where `<profile>`
//! is `CLAUDE_CONFIG_DIR`, else `~/.claude`. The client asks the server for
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
/// `record_lead_usage` call in this process.
pub const LEAD_USAGE_INTERVAL: Duration = Duration::from_secs(30 * 60);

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

/// A session id: 1-64 of `[A-Za-z0-9_-]`, so it cannot leave the directory
/// it is joined to.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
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

/// As [`read_windows`], for a subagent's transcript, whose lines are all
/// sidechain lines.
pub fn read_subagent_windows(
    path: &Path,
    after: Option<i64>,
) -> Result<(Vec<LeadWindow>, Option<i64>)> {
    read_with(path, LeadWindows::subagent(after))
}

fn read_with(path: &Path, mut w: LeadWindows) -> Result<(Vec<LeadWindow>, Option<i64>)> {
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
    let last = w.last_message();
    Ok((w.finish(), last))
}

/// The most the first read takes from a transcript looking for the call being
/// served (AB-179, AB-190): Claude Code writes the call's `tool_use` line
/// before it sends the call, so the line is among the last ones, unless a big
/// result written after it pushes it back.
const OWNER_TAIL: u64 = 256 * 1024;
/// The most the search reads from one transcript (AB-190). The window doubles
/// from [`OWNER_TAIL`] until the `tool_use` line is found or the window is
/// this big, so a long line holding a base64 image does not hide the call.
const OWNER_SCAN_MAX: u64 = 64 * 1024 * 1024;

/// Only transcripts modified this recently are searched for the call being
/// served: the caller's was written when the call was made.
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
/// `tool_use_id`. The file is read from the end in windows that grow until
/// the line is found or the window reaches the file's start, capped at
/// [`OWNER_SCAN_MAX`]: a tool result written after the call's line (an image
/// read as base64) can be bigger than any fixed tail (AB-190). A line a
/// window cut in half is left to the next window, so it is still searched.
fn holds_tool_use(path: &Path, tool_use_id: &str) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(len) = std::fs::metadata(path).map(|m| m.len()) else {
        return false;
    };
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };

    // What has been read is the file's last `buf.len()` bytes, so the first
    // byte read is at `len - buf.len()`.
    let mut buf: Vec<u8> = Vec::new();
    let mut window = OWNER_TAIL.min(len);
    while buf.len() < len as usize {
        let want = (window.min(len - buf.len() as u64)) as usize;
        // Seek to `want` bytes before what is read already, read `want`.
        if f.seek(SeekFrom::End(-(buf.len() as i64 + want as i64)))
            .is_err()
        {
            return false;
        }
        let mut more = vec![0u8; want];
        if f.read_exact(&mut more).is_err() {
            return false;
        }
        let mut grown = Vec::with_capacity(more.len() + buf.len());
        grown.extend_from_slice(&more);
        grown.extend_from_slice(&buf);
        buf = grown;
        // The first line in the buffer is a whole one only when the buffer
        // holds the whole file; otherwise the window cut it, and the next
        // window searches it.
        if buf_holds_tool_use(&buf, buf.len() < len as usize, tool_use_id) {
            return true;
        }
        window = (window * 4).min(OWNER_SCAN_MAX);
    }
    false
}

/// Whether a complete line of `buf` holds the `tool_use` id. With
/// `first_partial`, the buffer starts inside a line, so the bytes before the
/// first newline are not searched.
fn buf_holds_tool_use(buf: &[u8], first_partial: bool, tool_use_id: &str) -> bool {
    let mut start = 0usize;
    let mut first = first_partial;
    for (i, b) in buf.iter().enumerate() {
        if *b != b'\n' {
            continue;
        }
        if !first && holds_line(&buf[start..i], tool_use_id) {
            return true;
        }
        first = false;
        start = i + 1;
    }
    // The bytes after the last newline are the file's last line, which the end
    // of the file closes even when nothing wrote a newline after it.
    start < buf.len() && !first && holds_line(&buf[start..], tool_use_id)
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
/// (AB-179). Only transcripts modified in the last [`OWNER_MTIME`] are read,
/// at most [`OWNER_SCAN`] sessions of them, newest first. A call a Claude
/// Code subagent made holds its `tool_use` in
/// `<session id>/subagents/agent-<agent id>.jsonl`, not in the session's own
/// transcript, so those are searched too and are reported with the parent
/// session's id (AB-190).
pub fn transcripts_holding_tool_use(
    profile: &Path,
    tool_use_id: &str,
) -> Result<Vec<(String, PathBuf)>> {
    let projects = profile.join("projects");
    let now = std::time::SystemTime::now();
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
            let Ok(mtime) = e.metadata().and_then(|m| m.modified()) else {
                continue;
            };
            // A modification time in the future counts as recent.
            if now.duration_since(mtime).is_ok_and(|d| d > OWNER_MTIME) {
                continue;
            }
            cands.push((mtime, id.to_string(), e.path()));
        }
    }
    cands.sort_by_key(|(mtime, _, _)| std::cmp::Reverse(*mtime));
    cands.truncate(OWNER_SCAN);
    let mut holding = Vec::new();
    for (_, id, path) in &cands {
        // A session is reported once: its own transcript when it holds the
        // call, else the subagent transcript that holds it, with the parent
        // session's id, since the session's recording reads the whole
        // directory (AB-190).
        if holds_tool_use(path, tool_use_id) {
            holding.push((id.clone(), path.clone()));
            continue;
        }
        for (_, agent) in subagent_transcripts(path).unwrap_or_default() {
            if holds_tool_use(&agent, tool_use_id) {
                holding.push((id.clone(), agent));
                break;
            }
        }
    }
    Ok(holding)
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
    /// `project`, reading its transcript under `profile`.
    pub async fn record_lead_usage(
        &self,
        profile: &Path,
        project: &str,
        session_id: &str,
    ) -> Result<LeadUsageResult> {
        Ok(self.record_one(profile, project, session_id).await?.1)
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
        let Some(tid) = tool_use_id else {
            let mut r = self.record_one(profile, project, default).await?.1;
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
            [_] => return Ok(self.record_one(profile, project, default).await?.1),
            others => {
                let mut r = self.record_one(profile, project, default).await?.1;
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
        let before = match self.record_one(profile, project, default).await {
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
        let mut r = self.record_one(profile, project, &id).await?.1;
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

    async fn record_one(
        &self,
        profile: &Path,
        project: &str,
        session_id: &str,
    ) -> Result<(PathBuf, LeadUsageResult)> {
        let path = find_session_transcript(profile, session_id)?;
        let main = self.record_stream(&path, project, session_id, None).await?;
        let mut subagents = Vec::new();
        let mut subagent_errors = Vec::new();
        let p = path.clone();
        let agents = tokio::task::spawn_blocking(move || subagent_transcripts(&p)).await??;
        for (agent, apath) in agents {
            match self
                .record_stream(&apath, project, session_id, Some(&agent))
                .await
            {
                Ok(r) if r.windows.is_empty() => {}
                Ok(r) => subagents.push(SubagentLeadUsage {
                    tokens: r.windows.iter().map(|w| window_tokens(&w.usage)).sum(),
                    agent_id: agent,
                    since: r.since,
                    recorded: r.recorded,
                    skipped: r.skipped,
                    more: r.more,
                }),
                Err(e) => subagent_errors.push(format!("agent {agent}: {e:#}")),
            }
        }
        let transcript = path.display().to_string();
        Ok((
            path,
            LeadUsageResult {
                project: project.to_string(),
                session_id: session_id.to_string(),
                transcript,
                switched_from: None,
                default_session: None,
                since: main.since,
                note: note(main.recorded, main.skipped, main.more, main.last),
                windows: main.windows,
                recorded: main.recorded,
                skipped: main.skipped,
                mark: main.mark,
                more: main.more,
                last_message_at: main.last,
                subagents,
                subagent_errors,
            },
        ))
    }

    /// Record one transcript, the session's own or subagent `agent`'s,
    /// after its mark.
    async fn record_stream(
        &self,
        path: &Path,
        project: &str,
        session_id: &str,
        agent: Option<&str>,
    ) -> Result<Recorded> {
        // A recording that commits between this call's mark and its send (the
        // background timer, another call, or for a subagent a review) moves
        // the mark, and the server refuses windows that straddle it. Read
        // again from the new mark, once.
        let mut retried = false;
        loop {
            let r = self
                .record_from_mark(path, project, session_id, agent)
                .await;
            match r {
                Err(e) if !retried && format!("{e:#}").contains(STRADDLE) => retried = true,
                r => return r,
            }
        }
    }

    async fn record_from_mark(
        &self,
        path: &Path,
        project: &str,
        session_id: &str,
        agent: Option<&str>,
    ) -> Result<Recorded> {
        let mut args = json!({"project": project, "session_id": session_id});
        if let Some(a) = agent {
            args["agent_id"] = json!(a);
        }
        let mark: LeadMark = self.tracker.call("lead_usage_mark", args).await?;
        if let Some(a) = agent {
            // An older server would store the agent's windows as the
            // session's own.
            crate::review_usage::refuse_old_server(&mark, a)?;
        }
        let since = mark.mark;
        let p = path.to_path_buf();
        let sub = agent.is_some();
        let (windows, last) = tokio::task::spawn_blocking(move || {
            if sub {
                read_subagent_windows(&p, since)
            } else {
                read_windows(&p, since)
            }
        })
        .await??;
        let (windows, more) = first_call(windows);
        let (recorded, skipped, mark) = if windows.is_empty() {
            (0, 0, since)
        } else {
            let usage = NewLeadUsage {
                session_id: session_id.to_string(),
                agent_id: agent.map(str::to_string),
                windows: windows.clone(),
            };
            let mut args = serde_json::to_value(&usage)?;
            args["project"] = json!(project);
            let r: RecordedLeadUsage = self.tracker.call("record_lead_usage", args).await?;
            (r.recorded, r.skipped, r.mark)
        };
        Ok(Recorded {
            since,
            windows,
            recorded,
            skipped,
            mark,
            more,
            last,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
