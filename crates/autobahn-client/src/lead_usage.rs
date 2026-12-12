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
//! with, which stops being the live one after `/clear`, a resume or a
//! restart (AB-179). [`Client::record_lead_usage_default`] is for that
//! default: when the session it names has nothing new and another transcript
//! in the same project directory is live, it records that one instead and
//! says so in [`LeadUsageResult::switched_from`]. A session id a caller
//! passed, and the background recorder, are recorded as named.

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
    /// The session recorded. Not the one asked for when this call was made
    /// for a default session and another transcript in the same project
    /// directory was live: see [`LeadUsageResult::switched_from`].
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
    /// The session id asked for, when this call recorded another one in the
    /// same project directory instead (AB-179). A session id from
    /// `CLAUDE_CODE_SESSION_ID` is the session this process started with;
    /// after `/clear`, a resume or a restart Claude Code writes another
    /// transcript, and this call records that one when the default had no
    /// new message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switched_from: Option<String>,
    /// What was recorded, in a sentence. With no new message it says so and
    /// names the latest message's time: if the session has been active
    /// since then, `session_id` names another session.
    pub note: String,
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
/// with the project it records for. One timer per session: a later
/// `record_lead_usage` call for another project changes the project the
/// timer records for, so a session's usage between two recordings goes to
/// the project named in the later one.
#[derive(Default)]
pub struct LeadCadence(std::sync::Mutex<std::collections::HashMap<String, String>>);

impl LeadCadence {
    /// Record `session` for `project` from now on. Returns `true` when the
    /// session had no timer, so the caller starts one.
    pub fn set(&self, session: &str, project: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .insert(session.to_string(), project.to_ascii_uppercase())
            .is_none()
    }

    /// The project the timer for `session` records for.
    pub fn project(&self, session: &str) -> Option<String> {
        self.0.lock().unwrap().get(session).cloned()
    }

    /// Stop the timer for `session`, which exits at its next interval, and
    /// return the project it recorded for. Used when a call recorded another
    /// session in the project directory instead of the default one: the
    /// background recorder follows the session recorded (AB-179).
    pub fn remove(&self, session: &str) -> Option<String> {
        self.0.lock().unwrap().remove(session)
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

/// Bytes read from the end of a transcript when looking for the live
/// session beside a stale default (AB-179). A session's latest message is
/// in its last lines, so finding out which transcript was written last does
/// not need a 38 MB file read.
const TAIL_BYTES: u64 = 256 * 1024;

/// How many of a project directory's transcripts are read to find the live
/// one beside a stale default: the most recently modified.
const LIVE_SCAN: usize = 32;

/// The time (Unix ms) of the transcript's latest main-thread assistant
/// message, read from the end of the file: its last [`TAIL_BYTES`] bytes,
/// the first line of which may be half-written and is dropped. None when the
/// file has no assistant message, or cannot be read.
fn tail_last_message(path: &Path) -> Option<i64> {
    use std::io::Seek;
    let len = std::fs::metadata(path).ok()?.len();
    let mut f = std::fs::File::open(path).ok()?;
    f.seek(std::io::SeekFrom::Start(len.saturating_sub(TAIL_BYTES)))
        .ok()?;
    let mut r = std::io::BufReader::new(f);
    let mut w = LeadWindows::new(None);
    let mut buf = Vec::new();
    // Only a file longer than the tail has a line cut in half by the seek.
    let mut first = len > TAIL_BYTES;
    loop {
        buf.clear();
        if r.read_until(b'\n', &mut buf).ok()? == 0 {
            break;
        }
        if first {
            first = false;
            continue;
        }
        if let Ok(line) = std::str::from_utf8(&buf) {
            w.feed(line.trim_end());
        }
    }
    w.last_message()
}

/// The session of the transcript beside `stale` that was written last, when
/// that is later than `stale_at` (the default session's latest message, or
/// none when it has none): the live session after a `/clear`, a resume or a
/// restart (AB-179). None when the directory holds no such transcript.
fn live_beside(stale: &Path, stale_at: Option<i64>) -> Option<(String, PathBuf)> {
    let dir = stale.parent()?;
    let stale_id = stale.file_stem()?.to_string_lossy().into_owned();
    let mut cands = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let id = name.strip_suffix(".jsonl")?;
            if !valid_id(id) || id == stale_id {
                return None;
            }
            let p = e.path();
            let mtime = std::fs::metadata(&p).and_then(|m| m.modified()).ok()?;
            Some((mtime, id.to_string(), p))
        })
        .collect::<Vec<_>>();
    cands.sort_by_key(|(mtime, _, _)| std::cmp::Reverse(*mtime));
    cands.truncate(LIVE_SCAN);
    let mut best: Option<(i64, String, PathBuf)> = None;
    for (_, id, p) in cands {
        let Some(at) = tail_last_message(&p) else {
            continue;
        };
        if best.as_ref().is_none_or(|(t, _, _)| at > *t) {
            best = Some((at, id, p));
        }
    }
    match best {
        Some((at, id, p)) if stale_at.is_none_or(|t| at > t) => Some((id, p)),
        _ => None,
    }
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
            "no new messages since {}; this session is not the one Claude Code is writing \
             (after /clear, a resume or a restart it writes another), and no other transcript \
             in its project directory is live either: pass session_id",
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

    /// As [`Client::record_lead_usage`], for a session id the caller took
    /// as its default rather than as a choice: `CLAUDE_CODE_SESSION_ID` is
    /// the session this process started with, and after `/clear`, a resume
    /// or a restart Claude Code writes another transcript in the same
    /// project directory (AB-179).
    ///
    /// When the default session has nothing new since its mark and another
    /// transcript in its project directory has a later message, that session
    /// is recorded instead and named in [`LeadUsageResult::switched_from`],
    /// with the reason in the note. The default is kept otherwise: a session
    /// with a new message is the live one, and a call never switches on a
    /// guess about a session the caller named.
    pub async fn record_lead_usage_default(
        &self,
        profile: &Path,
        project: &str,
        session_id: &str,
    ) -> Result<LeadUsageResult> {
        let (path, r) = self.record_one(profile, project, session_id).await?;
        if !r.windows.is_empty() {
            return Ok(r);
        }
        let stale_at = r.last_message_at;
        let p = path.clone();
        let Some((id, _)) = tokio::task::spawn_blocking(move || live_beside(&p, stale_at)).await?
        else {
            return Ok(r);
        };
        let dir = path.parent().map(|d| d.display().to_string());
        let why = match stale_at {
            Some(t) => format!("{session_id} had no message since {}", rfc3339(t)),
            None => format!("{session_id} has no assistant message"),
        };
        let mut switched = self.record_one(profile, project, &id).await?.1;
        switched.switched_from = Some(session_id.to_string());
        switched.note = format!(
            "{why}; recorded {id} instead, the transcript written last in {}:{}",
            dir.unwrap_or_else(|| "the project directory".into()),
            switched.note
        );
        Ok(switched)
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
        assert!(c.set("s1", "web"), "the first call starts a timer");
        assert!(!c.set("s1", "API"), "another project reuses it");
        assert_eq!(c.project("s1").as_deref(), Some("API"));
        assert!(c.set("s2", "WEB"), "another session has its own");
        assert_eq!(c.project("s1").as_deref(), Some("API"));
        assert_eq!(c.project("s3"), None);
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

    /// The background recorder follows one session per project: a call that
    /// recorded another session drops the one the environment named, so its
    /// timer exits and the new session's timer starts (AB-179).
    #[test]
    fn the_background_recorder_follows_the_session_recorded() {
        let cadence = LeadCadence::default();
        assert!(cadence.set("default", "web"), "a timer starts");
        assert!(!cadence.set("default", "web"), "one timer per session");
        assert_eq!(cadence.project("default").as_deref(), Some("WEB"));
        assert_eq!(cadence.remove("default").as_deref(), Some("WEB"));
        assert_eq!(cadence.project("default"), None);
        assert!(cadence.set("live", "web"), "the live session gets one");
        assert_eq!(cadence.project("live").as_deref(), Some("WEB"));
        assert_eq!(cadence.remove("default"), None);
    }
}
