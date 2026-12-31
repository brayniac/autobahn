//! A lead session's token usage, read from its session transcript, as
//! windows of one UTC day and one model (AB-151).
//!
//! A Claude Code lead transcript (`<profile>/projects/<project dir>/<session
//! id>.jsonl`) has one `assistant` line per content block, and the lines of
//! one response share `message.id` and carry the same `usage`. A message's
//! time is the `timestamp` of its first line. [`LeadWindows`] keeps the
//! messages whose time is after a mark (the end of the session's last
//! recorded window), sums their usage, and groups them by UTC day and model,
//! so a session that ran for days is split by message time and a usage read
//! per day needs no further splitting.
//!
//! A pi session transcript (`<agent dir>/sessions/<cwd slug>/<time>_<session
//! id>.jsonl`, AB-2226) has one `message` line per message, an assistant
//! message's usage under `message.usage` with pi's field names, and its
//! model under `message.model`. [`LeadWindows::pi`] reads that layout;
//! per-line usage comes from [`crate::usage::extract`] with the `PI_SESSION`
//! format, so the field mapping lives in one place. Marking and dedup work
//! the same for both layouts: a message is one line in a pi transcript, so
//! its line id is its message id. A forked pi session's file starts with
//! copies of its parent's lines, with their ids and times; those are not
//! counted, because they are the parent session's usage.
//!
//! In the session file only the main thread is counted: lines with
//! `isSidechain: true` (older Claude Code wrote subagent turns into the
//! session file) are skipped. Claude Code 2.1.x writes each subagent's turns
//! to `<session id>/subagents/agent-<agent id>.jsonl` instead, every line
//! with `isSidechain: true`; [`LeadWindows::subagent`] reads those. A
//! subagent's transcript is its own stream with its own mark (AB-181): a
//! review recorded with the agent's usage takes the messages after the
//! agent's previous review, and lead usage takes the rest. Only counts are
//! kept; no message text.

use std::collections::{BTreeMap, HashMap, HashSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::turns::{count, list_cost_usd};
use crate::usage::{MAX_COST_USD, MAX_COUNT, Usage};

/// Milliseconds in a day.
pub const DAY_MS: i64 = 86_400_000;

/// The end of the server's refusal of a lead window that starts at or before
/// its stream's mark and ends after it, for the session's own transcript and
/// for a subagent's. autobahn-client matches on it to read the transcript
/// again from the new mark.
pub const MARK_STRADDLE: &str = "read only messages after the mark";

/// One window of a lead session: the messages of one UTC day and one model
/// after the mark.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LeadWindow {
    /// Unix milliseconds of the window's first message.
    pub started_at: i64,
    /// Unix milliseconds of the window's last message.
    pub ended_at: i64,
    /// The model of every message in the window; absent when the
    /// transcript names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Summed counts; `turns` is the number of messages. `cost_usd` is
    /// notional (list prices) and absent for a model whose price is not
    /// known; for a pi transcript it is instead the sum of the costs the
    /// transcript reports. `api_ms` is absent: a transcript does not
    /// record it.
    pub usage: Usage,
}

#[derive(Default)]
struct Message {
    at: i64,
    model: Option<String>,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    cache_write_1h: i64,
    /// Pi: the cost the transcript reports for this message; Claude Code
    /// lines report none, and its windows price at list instead.
    cost: Option<f64>,
}

/// The transcript layout [`LeadWindows`] is fed.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// A Claude Code session transcript: main-thread `assistant` lines.
    Claude,
    /// A Claude Code subagent transcript: every line is sidechain.
    Sidechain,
    /// A pi session transcript: one `message` line per message.
    Pi,
}

/// Feed a transcript's lines in order, then [`LeadWindows::finish`].
pub struct LeadWindows {
    after: Option<i64>,
    kept: HashMap<String, Message>,
    /// Messages whose first line is at or before the mark; later lines of
    /// the same message are skipped too.
    skipped: HashSet<String>,
    /// The time of the latest main-thread assistant message with a model
    /// call behind it, whether or not it is after the mark.
    last: Option<i64>,
    /// With [`LeadWindows::until`], the latest such message at or before
    /// that time.
    until: Option<i64>,
    last_until: Option<i64>,
    kind: Kind,
}

impl LeadWindows {
    /// Keep messages whose first line is later than `after` (Unix ms); all
    /// messages if `None`.
    pub fn new(after: Option<i64>) -> Self {
        Self {
            after,
            kept: HashMap::new(),
            skipped: HashSet::new(),
            last: None,
            until: None,
            last_until: None,
            kind: Kind::Claude,
        }
    }

    /// As [`LeadWindows::new`], for a subagent's transcript
    /// (`subagents/agent-<id>.jsonl`), whose lines are all sidechain lines.
    pub fn subagent(after: Option<i64>) -> Self {
        Self {
            kind: Kind::Sidechain,
            ..Self::new(after)
        }
    }

    /// As [`LeadWindows::new`], for a pi session transcript
    /// (`<agent dir>/sessions/<cwd slug>/<time>_<session id>.jsonl`),
    /// whose assistant lines are `{"type":"message",
    /// "message":{"role":"assistant",...}}` (AB-2226). One line is one
    /// message, identified by its line id. When the session header names a
    /// `parentSession`, only messages after the header's time are kept: pi
    /// copies the parent's lines into a fork's file and gives the header the
    /// time of the fork.
    pub fn pi(after: Option<i64>) -> Self {
        Self {
            kind: Kind::Pi,
            ..Self::new(after)
        }
    }

    pub fn feed(&mut self, line: &str) {
        if self.kind == Kind::Pi && line.contains("\"parentSession\"") {
            self.feed_pi_header(line);
        }
        // Cheap pre-check before parsing.
        if !line.contains("\"assistant\"") {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return;
        };
        // The message id and the object carrying its model, read per
        // layout; the timestamp is top level in both.
        let id = match self.kind {
            Kind::Claude | Kind::Sidechain => {
                if v["type"] != "assistant"
                    || (v["isSidechain"] == true && self.kind != Kind::Sidechain)
                {
                    return;
                }
                v["message"]["id"].as_str()
            }
            Kind::Pi => {
                if v["type"] != "message" || v["message"]["role"] != "assistant" {
                    return;
                }
                v["id"].as_str()
            }
        };
        let Some(id) = id else { return };
        if self.skipped.contains(id) {
            return;
        }
        let msg = match self.kept.get_mut(id) {
            Some(msg) => msg,
            None => {
                let Some(at) = v["timestamp"].as_str().and_then(parse_ms) else {
                    return;
                };
                let model = v["message"]["model"].as_str().map(str::to_string);
                // "<synthetic>" marks a message Claude Code wrote itself,
                // with no model call behind it.
                let synthetic = model.as_deref().is_some_and(|m| m.starts_with('<'));
                if !synthetic {
                    self.last = self.last.max(Some(at));
                    if self.until.is_none_or(|u| at <= u) {
                        self.last_until = self.last_until.max(Some(at));
                    }
                }
                if self.after.is_some_and(|a| at <= a) || synthetic {
                    self.skipped.insert(id.to_string());
                    return;
                }
                self.kept.entry(id.to_string()).or_insert(Message {
                    at,
                    model,
                    ..Default::default()
                })
            }
        };
        match self.kind {
            Kind::Claude | Kind::Sidechain => {
                let u = &v["message"]["usage"];
                if u.is_object() {
                    // Every line of a message carries the same usage,
                    // except that output can grow; keep the largest.
                    msg.input = count(&u["input_tokens"]);
                    msg.cache_read = count(&u["cache_read_input_tokens"]);
                    msg.cache_write = count(&u["cache_creation_input_tokens"]);
                    msg.cache_write_1h = count(&u["cache_creation"]["ephemeral_1h_input_tokens"]);
                    msg.output = msg.output.max(count(&u["output_tokens"]));
                }
            }
            Kind::Pi => {
                // One line is one message; its counts come from the one
                // tested mapping of pi's usage field names, so they are
                // not duplicated here.
                if let Some(u) = crate::usage::extract(Some(crate::PI_SESSION), line) {
                    msg.input = u.input_tokens.unwrap_or(0);
                    msg.cache_read = u.cache_read_tokens.unwrap_or(0);
                    msg.cache_write = u.cache_write_tokens.unwrap_or(0);
                    msg.output = msg.output.max(u.output_tokens.unwrap_or(0));
                    msg.cost = u.cost_usd;
                }
            }
        }
    }

    /// Move the mark to the fork time if `line` is the header of a pi
    /// session with a parent.
    fn feed_pi_header(&mut self, line: &str) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if v["type"] == "session" && v["parentSession"].is_string() {
            let forked = v["timestamp"].as_str().and_then(parse_ms);
            self.after = self.after.max(forked);
        }
    }

    /// The time (Unix ms) of the latest main-thread, non-synthetic assistant
    /// message fed, before or after the mark; `None` if there was none.
    pub fn last_message(&self) -> Option<i64> {
        self.last
    }

    /// Also track the latest message at or before `t` (Unix ms), for
    /// [`LeadWindows::last_message_until`].
    pub fn until(mut self, t: i64) -> Self {
        self.until = Some(t);
        self
    }

    /// As [`LeadWindows::last_message`], leaving out messages after the time
    /// given to [`LeadWindows::until`], if any: one stamped ahead of the
    /// clock does not hide the recent ones.
    pub fn last_message_until(&self) -> Option<i64> {
        self.last_until
    }

    /// The windows, ordered by day, then model. Empty when no message is
    /// after the mark.
    pub fn finish(self) -> Vec<LeadWindow> {
        #[derive(Default)]
        struct Acc {
            start: i64,
            end: i64,
            n: i64,
            input: i64,
            output: i64,
            cache_read: i64,
            cache_write: i64,
            cache_write_1h: i64,
            cost: f64,
            cost_seen: bool,
        }
        let kind = self.kind;
        let mut by: BTreeMap<(i64, Option<String>), Acc> = BTreeMap::new();
        for m in self.kept.into_values() {
            let a = by.entry((m.at.div_euclid(DAY_MS), m.model)).or_insert(Acc {
                start: i64::MAX,
                end: i64::MIN,
                ..Default::default()
            });
            a.start = a.start.min(m.at);
            a.end = a.end.max(m.at);
            a.n += 1;
            a.input = a.input.saturating_add(m.input);
            a.output = a.output.saturating_add(m.output);
            a.cache_read = a.cache_read.saturating_add(m.cache_read);
            a.cache_write = a.cache_write.saturating_add(m.cache_write);
            a.cache_write_1h = a.cache_write_1h.saturating_add(m.cache_write_1h);
            if let Some(c) = m.cost {
                a.cost = (a.cost + c).min(MAX_COST_USD);
                a.cost_seen = true;
            }
        }
        by.into_iter()
            .map(|((_, model), a)| LeadWindow {
                started_at: a.start,
                ended_at: a.end,
                usage: Usage {
                    input_tokens: Some(a.input.min(MAX_COUNT)),
                    output_tokens: Some(a.output.min(MAX_COUNT)),
                    cache_read_tokens: Some(a.cache_read.min(MAX_COUNT)),
                    cache_write_tokens: Some(a.cache_write.min(MAX_COUNT)),
                    turns: Some(a.n.min(MAX_COUNT)),
                    api_ms: None,
                    // A pi transcript reports its own cost, and pi model
                    // ids are not in the list-price table; a Claude Code
                    // transcript reports none and prices at list.
                    cost_usd: match kind {
                        Kind::Pi => a.cost_seen.then_some(a.cost),
                        _ => model.as_deref().and_then(|m| {
                            list_cost_usd(
                                m,
                                a.input,
                                a.output,
                                a.cache_read,
                                a.cache_write,
                                a.cache_write_1h,
                            )
                        }),
                    },
                },
                model,
            })
            .collect()
    }
}

/// Lead usage for `record_lead_usage`: the windows read from one session's
/// transcript after [`LeadMark::mark`].
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct NewLeadUsage {
    pub session_id: String,
    /// The session's subagent whose transcript (`<session
    /// id>/subagents/agent-<agent id>.jsonl`) the windows were read from;
    /// absent for the session's own transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub windows: Vec<LeadWindow>,
}

/// Where a lead session's recorded usage ends, for its own transcript or
/// one subagent's.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct LeadMark {
    pub session_id: String,
    /// The subagent the mark is for; absent for the session's own
    /// transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Unix ms of the last message in the transcript's recorded windows, as
    /// lead usage in any project or, for a subagent, on a review; absent if
    /// none is recorded. Only messages after it are recorded as lead usage.
    pub mark: Option<i64>,
    /// For a subagent: Unix ms of the last message counted on one of its
    /// reviews; absent if none. A review takes the messages after it, and
    /// lead windows of the agent after it are removed when it is recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_mark: Option<i64>,
}

/// The part of a subagent's transcript a review's usage was read from: its
/// messages from `started_at` to `ended_at` (Unix ms of the first and last),
/// all after the agent's previous review.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReviewUsageWindow {
    /// The Claude Code session that started the agent.
    pub session_id: String,
    pub agent_id: String,
    pub started_at: i64,
    pub ended_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RecordedLeadUsage {
    pub project: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Windows stored.
    pub recorded: usize,
    /// Windows that end at or before the session's mark, so were recorded
    /// before (a repeated call); not stored again.
    pub skipped: usize,
    /// The session's mark after this call.
    pub mark: Option<i64>,
    /// Whether this call renewed a lead lease the session holds in the
    /// project. False when the session holds none (it expired, was
    /// released or was forced over, or it is a launch reservation): a lead
    /// that keeps its lease only through this call has lost it and must
    /// suspend. Absent from an older server's response, read as false.
    #[serde(default)]
    pub lease_renewed: bool,
}

/// The windows' usage summed into one, and the time of their first and
/// last message; `None` for no windows. `cost_usd` is absent if any
/// window's is.
pub fn sum_windows(windows: &[LeadWindow]) -> Option<(Usage, i64, i64)> {
    let first = windows.first()?;
    let mut u = Usage {
        cost_usd: Some(0.0),
        ..Default::default()
    };
    let add = |a: &mut Option<i64>, b: Option<i64>| {
        *a = Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0)).min(MAX_COUNT));
    };
    let (mut start, mut end) = (first.started_at, first.ended_at);
    for w in windows {
        add(&mut u.input_tokens, w.usage.input_tokens);
        add(&mut u.output_tokens, w.usage.output_tokens);
        add(&mut u.cache_read_tokens, w.usage.cache_read_tokens);
        add(&mut u.cache_write_tokens, w.usage.cache_write_tokens);
        add(&mut u.turns, w.usage.turns);
        u.cost_usd = u.cost_usd.zip(w.usage.cost_usd).map(|(a, b)| a + b);
        start = start.min(w.started_at);
        end = end.max(w.ended_at);
    }
    Some((u, start, end))
}

/// An RFC 3339 timestamp as Unix milliseconds.
fn parse_ms(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.timestamp_millis())
}

/// The windows of `transcript` after `after`.
pub fn lead_windows(transcript: &str, after: Option<i64>) -> Vec<LeadWindow> {
    let mut w = LeadWindows::new(after);
    for line in transcript.lines() {
        w.feed(line);
    }
    w.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(id: &str, ts: &str, model: &str, input: i64, output: i64, side: bool) -> String {
        format!(
            r#"{{"type":"assistant","isSidechain":{side},"timestamp":"{ts}","message":{{"id":"{id}","model":"{model}","content":[{{"type":"text","text":"secret"}}],"usage":{{"input_tokens":{input},"output_tokens":{output},"cache_read_input_tokens":100,"cache_creation_input_tokens":10,"cache_creation":{{"ephemeral_1h_input_tokens":10}}}}}}}}"#
        )
    }

    fn transcript() -> String {
        [
            line(
                "m1",
                "2026-12-08T23:59:00.000Z",
                "claude-opus-5-5",
                1,
                5,
                false,
            ),
            // Second content block of m1, after midnight: still m1's day.
            line(
                "m1",
                "2026-12-09T00:00:01.000Z",
                "claude-opus-5-5",
                1,
                7,
                false,
            ),
            line(
                "m2",
                "2026-12-09T10:00:00.000Z",
                "claude-opus-5-5",
                2,
                3,
                false,
            ),
            line(
                "m3",
                "2026-12-09T11:00:00.000Z",
                "claude-sonnet-5-5",
                4,
                4,
                false,
            ),
            line(
                "s1",
                "2026-12-09T11:30:00.000Z",
                "claude-opus-5-5",
                50,
                50,
                true,
            ),
            line("x", "2026-12-09T11:40:00.000Z", "<synthetic>", 0, 0, false),
            r#"{"type":"user","timestamp":"2026-12-09T12:00:00Z","message":{"content":"hi"}}"#
                .to_string(),
        ]
        .join("\n")
    }

    #[test]
    fn splits_by_day_and_model_and_skips_subagents() {
        let w = lead_windows(&transcript(), None);
        assert_eq!(w.len(), 3, "{w:?}");
        let day8 = &w[0];
        assert_eq!(day8.usage.turns, Some(1));
        assert_eq!(day8.usage.output_tokens, Some(7));
        assert_eq!(day8.started_at, parse_ms("2026-12-08T23:59:00Z").unwrap());
        let opus9 = &w[1];
        assert_eq!(opus9.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(opus9.usage.input_tokens, Some(2));
        assert_eq!(opus9.started_at, opus9.ended_at);
        let sonnet9 = &w[2];
        assert_eq!(sonnet9.model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(sonnet9.usage.cache_read_tokens, Some(100));
        assert!(sonnet9.usage.cost_usd.unwrap() > 0.0);
    }

    #[test]
    fn a_subagent_transcript_counts_its_sidechain_lines() {
        // s1 is the only sidechain message in transcript().
        let mut sub = LeadWindows::subagent(None);
        let mut main = LeadWindows::new(None);
        for line in transcript().lines() {
            sub.feed(line);
            main.feed(line);
        }
        let turns = |w: Vec<LeadWindow>| w.iter().map(|w| w.usage.turns.unwrap()).sum::<i64>();
        assert_eq!(turns(sub.finish()) - turns(main.finish()), 1);
        let (u, start, end) = sum_windows(&lead_windows(&transcript(), None)).unwrap();
        assert_eq!(u.turns, Some(3));
        assert_eq!(u.input_tokens, Some(7));
        assert_eq!(start, parse_ms("2026-12-08T23:59:00Z").unwrap());
        assert_eq!(end, parse_ms("2026-12-09T11:00:00Z").unwrap());
        assert!(sum_windows(&[]).is_none());
    }

    #[test]
    fn only_messages_after_the_mark() {
        let mark = parse_ms("2026-12-08T23:59:00Z").unwrap();
        // m1's first line is at the mark, so its later line is skipped too.
        let w = lead_windows(&transcript(), Some(mark));
        let turns: i64 = w.iter().map(|w| w.usage.turns.unwrap()).sum();
        assert_eq!(turns, 2, "{w:?}");
        let last = w.iter().map(|w| w.ended_at).max().unwrap();
        assert!(lead_windows(&transcript(), Some(last)).is_empty());
        // The latest message's time is reported with or without a mark, so
        // a caller can tell "nothing new" from "no messages".
        let mut lw = LeadWindows::new(Some(last));
        for line in transcript().lines() {
            lw.feed(line);
        }
        assert_eq!(lw.last_message(), Some(last));
        assert_eq!(LeadWindows::new(None).last_message(), None);
    }

    /// One assistant line of a pi session transcript (AB-2226): the shape
    /// pi writes, with its usage field names.
    fn pi_line(id: &str, ts: &str, model: &str, input: i64, output: i64, cost: &str) -> String {
        format!(
            r#"{{"type":"message","id":"{id}","parentId":null,"timestamp":"{ts}","message":{{"role":"assistant","content":[{{"type":"toolCall","name":"bash"}}],"model":"{model}","usage":{{"input":{input},"output":{output},"cacheRead":100,"cacheWrite":10,"reasoning":3,"totalTokens":{},"cost":{{"total":{cost}}}}}}}}}"#,
            input + output + 113,
        )
    }

    fn pi_transcript() -> String {
        [
            r#"{"type":"session","version":3,"id":"s-1","timestamp":"2026-12-08T20:00:00.000Z","cwd":"/w"}"#.to_string(),
            r#"{"type":"message","id":"u1","timestamp":"2026-12-08T20:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#.to_string(),
            pi_line("a1", "2026-12-08T21:00:00.000Z", "claude-opus-5-5", 1, 2, "0.25"),
            pi_line("a2", "2026-12-09T01:00:00.000Z", "claude-opus-5-5", 3, 4, "0.5"),
            pi_line("a3", "2026-12-09T02:00:00.000Z", "qwen-3", 5, 6, "0.125"),
            r#"{"type":"model_change","id":"mc","timestamp":"2026-12-09T03:00:00.000Z","modelId":"qwen-3"}"#.to_string(),
        ]
        .join("\n")
    }

    fn feed_pi(transcript: &str, after: Option<i64>) -> Vec<LeadWindow> {
        let mut w = LeadWindows::pi(after);
        for line in transcript.lines() {
            w.feed(line);
        }
        w.finish()
    }

    #[test]
    fn pi_lines_split_by_day_and_model_and_sum_pi_counts() {
        let w = feed_pi(&pi_transcript(), None);
        assert_eq!(w.len(), 3, "{w:?}");
        let day8 = &w[0];
        assert_eq!(day8.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(day8.usage.turns, Some(1));
        assert_eq!(day8.usage.input_tokens, Some(1));
        assert_eq!(day8.usage.output_tokens, Some(2));
        assert_eq!(day8.usage.cache_read_tokens, Some(100));
        assert_eq!(day8.usage.cache_write_tokens, Some(10));
        // A pi window's cost is the cost the transcript reports, not a
        // list price.
        assert_eq!(day8.usage.cost_usd, Some(0.25));
        let opus9 = &w[1];
        assert_eq!(opus9.started_at, opus9.ended_at);
        assert_eq!(opus9.usage.input_tokens, Some(3));
        assert_eq!(opus9.usage.cost_usd, Some(0.5));
        // A model with no list price still has a cost: pi names it.
        let qwen = &w[2];
        assert_eq!(qwen.model.as_deref(), Some("qwen-3"));
        assert_eq!(qwen.usage.input_tokens, Some(5));
        assert_eq!(qwen.usage.output_tokens, Some(6));
        assert_eq!(qwen.usage.cost_usd, Some(0.125));
    }

    #[test]
    fn pi_marks_never_count_a_message_twice() {
        let mark = parse_ms("2026-12-08T21:00:00Z").unwrap();
        let w = feed_pi(&pi_transcript(), Some(mark));
        let turns: i64 = w.iter().map(|w| w.usage.turns.unwrap()).sum();
        assert_eq!(turns, 2, "{w:?}");
        let last = w.iter().map(|w| w.ended_at).max().unwrap();
        assert!(feed_pi(&pi_transcript(), Some(last)).is_empty());
        // The latest message's time is reported with or without a mark.
        let mut lw = LeadWindows::pi(Some(last));
        for line in pi_transcript().lines() {
            lw.feed(line);
        }
        assert_eq!(lw.last_message(), Some(last));
        // A message fed twice (a line rewritten, a retried read) is kept
        // once, and a second assistant line with no usage adds no counts.
        let dup = format!(
            "{}\n{}",
            pi_line(
                "a1",
                "2026-12-08T21:00:00.000Z",
                "claude-opus-5-5",
                1,
                2,
                "0.25"
            ),
            pi_line(
                "a1",
                "2026-12-08T21:00:00.500Z",
                "claude-opus-5-5",
                1,
                9,
                "0.25"
            )
        );
        let w = feed_pi(&dup, None);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].usage.turns, Some(1));
        assert_eq!(w[0].usage.output_tokens, Some(9), "the larger output wins");
        assert_eq!(w[0].usage.cost_usd, Some(0.25), "one message, one cost");
    }

    /// A fork's file holds its parent's lines, then its own.
    #[test]
    fn a_pi_fork_does_not_count_the_lines_copied_from_its_parent() {
        let fork = |parent: &str| {
            let header = format!(
                r#"{{"type":"session","version":3,"id":"s-2","timestamp":"2026-12-09T01:30:00.000Z","cwd":"/w"{parent}}}"#
            );
            let copied = pi_transcript();
            let copied: Vec<&str> = copied.lines().skip(1).take(3).collect();
            let own = pi_line("b1", "2026-12-09T02:00:00.000Z", "qwen-3", 7, 1, "0.125");
            format!("{header}\n{}\n{own}", copied.join("\n"))
        };
        let input = |t: &str, after| -> i64 {
            let w = feed_pi(t, after);
            w.iter().map(|w| w.usage.input_tokens.unwrap()).sum()
        };
        let forked = fork(r#","parentSession":"/s/parent.jsonl""#);
        assert_eq!(input(&forked, None), 7);
        // A mark later than the fork still holds.
        assert_eq!(input(&forked, parse_ms("2026-12-09T02:00:00Z")), 0);
        // Without a parent the header's time is not a mark.
        assert_eq!(input(&fork(""), None), 1 + 3 + 7);
    }

    #[test]
    fn pi_window_without_a_reported_cost_has_none() {
        let line = r#"{"type":"message","id":"a1","timestamp":"2026-12-09T01:00:00.000Z","message":{"role":"assistant","content":[],"model":"qwen-3","usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0}}}"#;
        let w = feed_pi(line, None);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].usage.cost_usd, None);
        assert_eq!(w[0].usage.turns, Some(1));
        // A message with no usage object at all is still a turn.
        let no_usage = r#"{"type":"message","id":"a2","timestamp":"2026-12-09T01:00:00.000Z","message":{"role":"assistant","content":[]}}"#;
        let w = feed_pi(no_usage, None);
        assert_eq!(w[0].usage.turns, Some(1));
        assert_eq!(w[0].usage.input_tokens, Some(0));
    }

    /// Claude's reader ignores pi lines and pi's ignores Claude's, so a
    /// wrong-layout read cannot mix counts or invent turns.
    #[test]
    fn readers_only_count_their_own_layout() {
        let mut claude = LeadWindows::new(None);
        for line in pi_transcript().lines() {
            claude.feed(line);
        }
        assert!(claude.finish().is_empty());
        let mut pi = LeadWindows::pi(None);
        for line in transcript().lines() {
            pi.feed(line);
        }
        assert!(pi.finish().is_empty());
    }
}
