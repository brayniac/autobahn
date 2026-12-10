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

/// The windows of the transcript at `path` after `after`, read line by line.
pub fn read_windows(path: &Path, after: Option<i64>) -> Result<Vec<LeadWindow>> {
    let len = std::fs::metadata(path)?.len();
    if len > MAX_LEAD_TRANSCRIPT_BYTES {
        bail!(
            "{} is {len} bytes, over the {MAX_LEAD_TRANSCRIPT_BYTES}-byte limit",
            path.display()
        );
    }
    let f = std::fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let mut w = LeadWindows::new(after);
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
    Ok(w.finish())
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
        let path = find_session_transcript(profile, session_id)?;
        let mark: LeadMark = self
            .tracker
            .call(
                "lead_usage_mark",
                json!({"project": project, "session_id": session_id}),
            )
            .await?;
        let since = mark.mark;
        let p = path.clone();
        let windows = tokio::task::spawn_blocking(move || read_windows(&p, since)).await??;
        let (windows, more) = first_call(windows);
        let (recorded, skipped, mark) = if windows.is_empty() {
            (0, 0, since)
        } else {
            let usage = NewLeadUsage {
                session_id: session_id.to_string(),
                windows: windows.clone(),
            };
            let mut args = serde_json::to_value(&usage)?;
            args["project"] = json!(project);
            let r: RecordedLeadUsage = self.tracker.call("record_lead_usage", args).await?;
            (r.recorded, r.skipped, r.mark)
        };
        Ok(LeadUsageResult {
            project: project.to_string(),
            session_id: session_id.to_string(),
            transcript: path.display().to_string(),
            since,
            windows,
            recorded,
            skipped,
            mark,
            more,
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
        let w = read_windows(&p, None).unwrap();
        assert_eq!(w.len(), 2);
        let after = read_windows(&p, Some(w[0].ended_at)).unwrap();
        assert_eq!(after.len(), 1);
        assert!(find_session_transcript(t.path(), "s2").is_err());
        for bad in ["../s1", "a/b", ""] {
            assert!(find_session_transcript(t.path(), bad).is_err(), "{bad}");
        }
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
}
