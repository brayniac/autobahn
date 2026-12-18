//! Token usage and timing read out of an attempt's trajectory.
//!
//! - `claude-stream-json`: `"type":"result"` lines. A run that ended its
//!   turn and was woken again (by a background task finishing) writes one
//!   per segment, all at the end. Each line's `usage` and `num_turns` cover
//!   only its segment and only the main thread; its `modelUsage`,
//!   `duration_api_ms` and `total_cost_usd` are cumulative and include
//!   subagents (fixture `claude-subagent-multi-result.jsonl`, from an AB-107
//!   job: two result lines, `usage` summing to the main thread's 3,003,595
//!   cache-read tokens, `modelUsage` 4,777,311 with one subagent). Tokens
//!   come from the last line's `modelUsage` summed over models, else from
//!   `usage` summed over the lines; turns are `num_turns` summed; API time
//!   and cost from the last line.
//! - `pi-session-jsonl`: each assistant message carries `usage`; the
//!   attempt's usage is the sum over them.
//! - `antigravity-stream-json`: `agy --output-format stream-json` events.
//!   Some `step_update` events carry `step_update.usage`, and the final
//!   `result` event carries `result.usage` (including on a quota error).
//!   Token counts (`input_tokens`, `output_tokens`, `cache_read_tokens`)
//!   come from the final `result` event's `usage`, or from the sum of the
//!   `step_update` events if the process was killed before `result`; steps
//!   and `result` are never summed together. `thinking_tokens` is left out
//!   (`total_tokens` is `input_tokens + output_tokens`, so thinking is
//!   inferred to be part of `output_tokens` and cache reads separate from
//!   `input_tokens`). `turns` is the count of `step_update` events carrying
//!   usage (`result.num_turns` is 1 for a whole run). Non-JSON lines (such
//!   as `"root agent idle; ..."`) are skipped; `cache_write_tokens`,
//!   `api_ms` and `cost_usd` are `None`.
//!
//! A field the trajectory does not report is `None`. A trajectory with no
//! usage at all gives `None` from [`extract`], never an error.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ANTIGRAVITY_STREAM, CLAUDE_STREAM, PI_SESSION};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Usage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turns: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

impl Usage {
    /// `self` with every field outside the bounds [`extract`] applies
    /// (`0..=MAX_COUNT`, `0.0..=MAX_COST_USD`, finite) set to `None`, or
    /// `None` if nothing is left. For usage a client reports itself.
    pub fn bounded(self) -> Option<Usage> {
        let c = |v: Option<i64>| v.filter(|n| (0..=MAX_COUNT).contains(n));
        let u = Usage {
            input_tokens: c(self.input_tokens),
            output_tokens: c(self.output_tokens),
            cache_read_tokens: c(self.cache_read_tokens),
            cache_write_tokens: c(self.cache_write_tokens),
            turns: c(self.turns),
            api_ms: c(self.api_ms),
            cost_usd: self
                .cost_usd
                .filter(|c| c.is_finite() && (0.0..=MAX_COST_USD).contains(c)),
        };
        (!u.is_empty()).then_some(u)
    }

    fn is_empty(&self) -> bool {
        *self == Usage::default()
    }
}

/// Usage from `trajectory` in `format`, or `None` if the format is not
/// supported or the trajectory reports none.
pub fn extract(format: Option<&str>, trajectory: &str) -> Option<Usage> {
    let mut e = LineExtractor::new(format?)?;
    for line in trajectory.lines() {
        e.feed(line);
    }
    e.finish()
}

/// [`extract`] fed one line at a time, so a caller can read a trajectory
/// from a file without holding it in memory. Memory use is one line.
pub struct LineExtractor {
    kind: Kind,
    /// Claude: `usage` and `num_turns` summed over the `result` lines, with
    /// API time and cost from the last.
    segments: Option<Usage>,
    /// Claude: the last `result` line's `modelUsage` token sums.
    model_usage: Option<Usage>,
    /// Pi / Antigravity: the running sum over step/message events.
    sum: Usage,
    total_cost: Option<f64>,
    /// Antigravity: the last `result` event's usage. Replaces `sum`'s token
    /// counts at `finish`, keeping `sum.turns`.
    agy_result: Option<Usage>,
}

#[derive(Clone, Copy)]
enum Kind {
    Claude,
    Pi,
    Antigravity,
}

impl LineExtractor {
    /// `None` if `format` is not one with usage.
    pub fn new(format: &str) -> Option<Self> {
        let kind = match format {
            CLAUDE_STREAM => Kind::Claude,
            PI_SESSION => Kind::Pi,
            ANTIGRAVITY_STREAM => Kind::Antigravity,
            _ => return None,
        };
        Some(Self {
            kind,
            segments: None,
            model_usage: None,
            sum: Usage::default(),
            total_cost: None,
            agy_result: None,
        })
    }

    /// One line of the trajectory, without its newline.
    pub fn feed(&mut self, line: &str) {
        match self.kind {
            Kind::Claude => {
                // Cheap pre-check: skip parsing lines that cannot be a result.
                if !line.contains("\"result\"") {
                    return;
                }
                if let Ok(v) = serde_json::from_str::<Value>(line)
                    && v["type"] == "result"
                {
                    let seg = claude_result(&v);
                    self.segments = Some(match self.segments.take() {
                        None => seg,
                        Some(acc) => add_segment(acc, seg),
                    });
                    if let Some(m) = model_usage(&v["modelUsage"]) {
                        self.model_usage = Some(m);
                    }
                }
            }
            Kind::Pi => {
                if let Ok(e) = serde_json::from_str::<Value>(line) {
                    pi_line(&mut self.sum, &mut self.total_cost, &e);
                }
            }
            Kind::Antigravity => {
                // Cheap pre-check: non-JSON lines and events without usage
                // never contribute counts.
                if !line.contains("\"usage\"") {
                    return;
                }
                if let Ok(v) = serde_json::from_str::<Value>(line) {
                    agy_line(&mut self.sum, &mut self.agy_result, &v);
                }
            }
        }
    }

    pub fn finish(mut self) -> Option<Usage> {
        let u = match self.kind {
            Kind::Claude => {
                let mut u = self.segments.unwrap_or_default();
                if let Some(m) = self.model_usage {
                    u.input_tokens = m.input_tokens;
                    u.output_tokens = m.output_tokens;
                    u.cache_read_tokens = m.cache_read_tokens;
                    u.cache_write_tokens = m.cache_write_tokens;
                }
                u
            }
            Kind::Pi => {
                self.sum.cost_usd = self.total_cost;
                self.sum
            }
            Kind::Antigravity => match self.agy_result {
                Some(mut res) => {
                    res.turns = self.sum.turns;
                    res
                }
                None => self.sum,
            },
        };
        (!u.is_empty()).then_some(u)
    }
}

/// Largest token, turn or millisecond count accepted from one field.
/// Larger values are treated as not reported, so no stored sum can
/// approach `i64::MAX`.
pub const MAX_COUNT: i64 = 1_000_000_000_000;

/// Largest cost in USD accepted from one field.
pub const MAX_COST_USD: f64 = 1_000_000.0;

/// A non-negative integer no larger than [`MAX_COUNT`]; anything else
/// (fractions, negatives, strings, huge values) is `None`.
fn count(v: &Value) -> Option<i64> {
    v.as_i64().filter(|n| (0..=MAX_COUNT).contains(n))
}

fn cost(v: &Value) -> Option<f64> {
    let c = v.as_f64().or_else(|| v["total"].as_f64())?;
    (c.is_finite() && (0.0..=MAX_COST_USD).contains(&c)).then_some(c)
}

fn claude_result(r: &Value) -> Usage {
    let u = &r["usage"];
    Usage {
        input_tokens: count(&u["input_tokens"]),
        output_tokens: count(&u["output_tokens"]),
        cache_read_tokens: count(&u["cache_read_input_tokens"]),
        cache_write_tokens: count(&u["cache_creation_input_tokens"]),
        turns: count(&r["num_turns"]),
        api_ms: count(&r["duration_api_ms"]),
        cost_usd: cost(&r["total_cost_usd"]),
    }
}

/// `acc` plus a later result line `seg`: counts summed (capped at
/// [`MAX_COUNT`]), API time and cost replaced by the later line's, which are
/// cumulative.
fn add_segment(acc: Usage, seg: Usage) -> Usage {
    let add = |a: Option<i64>, b: Option<i64>| match (a, b) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0)).min(MAX_COUNT)),
    };
    Usage {
        input_tokens: add(acc.input_tokens, seg.input_tokens),
        output_tokens: add(acc.output_tokens, seg.output_tokens),
        cache_read_tokens: add(acc.cache_read_tokens, seg.cache_read_tokens),
        cache_write_tokens: add(acc.cache_write_tokens, seg.cache_write_tokens),
        turns: add(acc.turns, seg.turns),
        api_ms: seg.api_ms.or(acc.api_ms),
        cost_usd: seg.cost_usd.or(acc.cost_usd),
    }
}

/// Token sums over the models in a `modelUsage` object, or `None` if it is
/// absent or reports no token count.
fn model_usage(m: &Value) -> Option<Usage> {
    let models = m.as_object()?;
    let mut u = Usage::default();
    let sum = |acc: &mut Option<i64>, v: &Value| {
        if let Some(n) = count(v) {
            *acc = Some(acc.unwrap_or(0).saturating_add(n).min(MAX_COUNT));
        }
    };
    for v in models.values() {
        sum(&mut u.input_tokens, &v["inputTokens"]);
        sum(&mut u.output_tokens, &v["outputTokens"]);
        sum(&mut u.cache_read_tokens, &v["cacheReadInputTokens"]);
        sum(&mut u.cache_write_tokens, &v["cacheCreationInputTokens"]);
    }
    (!u.is_empty()).then_some(u)
}

fn pi_line(out: &mut Usage, total_cost: &mut Option<f64>, e: &Value) {
    fn add(acc: &mut Option<i64>, v: Option<i64>) {
        if let Some(v) = v {
            *acc = Some(acc.unwrap_or(0).saturating_add(v).min(MAX_COUNT));
        }
    }
    let m = &e["message"];
    if e["type"] != "message" || m["role"] != "assistant" || !m["usage"].is_object() {
        return;
    }
    let u = &m["usage"];
    add(&mut out.input_tokens, count(&u["input"]));
    add(&mut out.output_tokens, count(&u["output"]));
    add(&mut out.cache_read_tokens, count(&u["cacheRead"]));
    add(&mut out.cache_write_tokens, count(&u["cacheWrite"]));
    add(&mut out.turns, Some(1));
    if let Some(c) = cost(&u["cost"]) {
        *total_cost = Some((total_cost.unwrap_or(0.0) + c).min(MAX_COST_USD));
    }
}

fn agy_usage(u: &Value) -> Option<Usage> {
    if !u.is_object() {
        return None;
    }
    let out = Usage {
        input_tokens: count(&u["input_tokens"]),
        output_tokens: count(&u["output_tokens"]),
        cache_read_tokens: count(&u["cache_read_tokens"]),
        ..Default::default()
    };
    (!out.is_empty()).then_some(out)
}

/// Longest `conversation_id` kept; real ids are UUIDs.
pub const MAX_CONVERSATION_ID: usize = 128;

/// The `conversation_id` of an Antigravity stream's `init` event, if `line`
/// is one with a plausible id ([`is_conversation_id`]). The id only: nothing
/// else of the line is returned.
pub fn agy_conversation_id(line: &str) -> Option<String> {
    if !line.contains("\"init\"") {
        return None;
    }
    let v: Value = serde_json::from_str(line).ok()?;
    if v["event"] != "init" {
        return None;
    }
    let id = v["conversation_id"].as_str()?;
    is_conversation_id(id).then(|| id.to_string())
}

/// Whether `id` is a plausible conversation id: 1 to [`MAX_CONVERSATION_ID`]
/// ASCII letters, digits, `-` or `_`.
pub fn is_conversation_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_CONVERSATION_ID
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn agy_line(step_sum: &mut Usage, result_usage: &mut Option<Usage>, v: &Value) {
    fn add(acc: &mut Option<i64>, v: Option<i64>) {
        if let Some(v) = v {
            *acc = Some(acc.unwrap_or(0).saturating_add(v).min(MAX_COUNT));
        }
    }
    match v["event"].as_str() {
        Some("step_update") => {
            if let Some(u) = agy_usage(&v["step_update"]["usage"]) {
                add(&mut step_sum.input_tokens, u.input_tokens);
                add(&mut step_sum.output_tokens, u.output_tokens);
                add(&mut step_sum.cache_read_tokens, u.cache_read_tokens);
                add(&mut step_sum.turns, Some(1));
            }
        }
        Some("result") => {
            if let Some(u) = agy_usage(&v["result"]["usage"]) {
                *result_usage = Some(u);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_result_line() {
        let t = concat!(
            "{\"type\":\"system\"}\n",
            "{\"type\":\"result\",\"subtype\":\"success\",\"duration_ms\":447000,\"duration_api_ms\":48600,\"num_turns\":15,\"total_cost_usd\":0.32,\"usage\":{\"input_tokens\":10,\"cache_creation_input_tokens\":20,\"cache_read_input_tokens\":668000,\"output_tokens\":30}}\n"
        );
        let u = extract(Some(CLAUDE_STREAM), t).unwrap();
        assert_eq!(u.input_tokens, Some(10));
        assert_eq!(u.cache_write_tokens, Some(20));
        assert_eq!(u.cache_read_tokens, Some(668000));
        assert_eq!(u.output_tokens, Some(30));
        assert_eq!((u.turns, u.api_ms), (Some(15), Some(48600)));
        assert_eq!(u.cost_usd, Some(0.32));
    }

    #[test]
    fn nothing_usable_is_none() {
        assert_eq!(
            extract(Some(CLAUDE_STREAM), "not json\n{\"type\":\"system\"}"),
            None
        );
        assert_eq!(extract(Some(PI_SESSION), "garbage"), None);
        assert_eq!(
            extract(
                Some(ANTIGRAVITY_STREAM),
                "root agent idle; waiting\n{\"event\":\"init\",\"conversation_id\":\"c1\",\"init\":{\"model\":\"m\"}}\n"
            ),
            None
        );
        assert_eq!(extract(Some("other"), "{}"), None);
        assert_eq!(extract(None, "{}"), None);
    }

    fn result_line(extra: &str) -> String {
        format!("{{\"type\":\"result\"{extra}}}\n")
    }

    #[test]
    fn claude_sums_result_segments() {
        let t = format!(
            "{}{}",
            result_line(
                ",\"num_turns\":1,\"duration_api_ms\":70,\"total_cost_usd\":2.0,\"usage\":{\"output_tokens\":5}"
            ),
            result_line(
                ",\"num_turns\":9,\"duration_api_ms\":70,\"total_cost_usd\":2.0,\"usage\":{\"output_tokens\":50}"
            )
        );
        let u = extract(Some(CLAUDE_STREAM), &t).unwrap();
        assert_eq!((u.turns, u.output_tokens), (Some(10), Some(55)));
        assert_eq!((u.api_ms, u.cost_usd), (Some(70), Some(2.0)));
    }

    #[test]
    fn claude_model_usage_replaces_segment_tokens() {
        let mu = ",\"num_turns\":3,\"usage\":{\"output_tokens\":5,\"cache_read_input_tokens\":10},\
            \"modelUsage\":{\"a\":{\"inputTokens\":1,\"outputTokens\":20,\"cacheReadInputTokens\":100,\"cacheCreationInputTokens\":7},\
            \"b\":{\"inputTokens\":2,\"outputTokens\":30,\"cacheReadInputTokens\":200,\"cacheCreationInputTokens\":0}}";
        let u = extract(Some(CLAUDE_STREAM), &result_line(mu)).unwrap();
        assert_eq!(u.input_tokens, Some(3));
        assert_eq!(u.output_tokens, Some(50));
        assert_eq!(u.cache_read_tokens, Some(300));
        assert_eq!(u.cache_write_tokens, Some(7));
        assert_eq!(u.turns, Some(3));
    }

    #[test]
    fn negative_and_fractional_counts_are_none() {
        let t = result_line(
            ",\"num_turns\":-3,\"duration_api_ms\":1.5,\"total_cost_usd\":-1.0,\"usage\":{\"output_tokens\":-5,\"input_tokens\":7}",
        );
        let u = extract(Some(CLAUDE_STREAM), &t).unwrap();
        assert_eq!(u.output_tokens, None);
        assert_eq!(u.turns, None);
        assert_eq!(u.api_ms, None);
        assert_eq!(u.cost_usd, None);
        assert_eq!(u.input_tokens, Some(7));
    }

    #[test]
    fn implausible_values_are_none() {
        let t = result_line(
            ",\"num_turns\":1e30,\"total_cost_usd\":1.5e308,\"usage\":{\"output_tokens\":9223372036854775807,\"input_tokens\":4}",
        );
        let u = extract(Some(CLAUDE_STREAM), &t).unwrap();
        assert_eq!(u.output_tokens, None);
        assert_eq!(u.turns, None);
        assert_eq!(u.cost_usd, None);
        assert_eq!(u.input_tokens, Some(4));
    }

    #[test]
    fn line_feeding_matches_extract() {
        let pi = "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"usage\":{\"input\":3,\"output\":4,\"cost\":{\"total\":0.5}}}}\nnot json\n";
        let claude = format!(
            "{{\"type\":\"system\"}}\n{}{}",
            result_line(",\"num_turns\":1,\"usage\":{\"output_tokens\":5}"),
            result_line(",\"num_turns\":9,\"usage\":{\"output_tokens\":50}")
        );
        let agy = concat!(
            "{\"event\":\"init\",\"conversation_id\":\"conv-1\",\"init\":{\"model\":\"gemini-test\"}}\n",
            "{\"event\":\"step_update\",\"step_update\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":4,\"thinking_tokens\":2,\"cache_read_tokens\":50,\"total_tokens\":14}}}\n",
            "root agent idle; heartbeat\n",
            "{\"event\":\"result\",\"result\":{\"status\":\"completed\",\"duration_seconds\":3.2,\"num_turns\":1,\"usage\":{\"input_tokens\":10,\"output_tokens\":4,\"thinking_tokens\":2,\"cache_read_tokens\":50,\"total_tokens\":14}}}\n",
        );
        for (f, t) in [
            (PI_SESSION, pi.repeat(3)),
            (CLAUDE_STREAM, claude),
            (CLAUDE_STREAM, "garbage\n".to_string()),
            (ANTIGRAVITY_STREAM, agy.to_string()),
        ] {
            let mut e = LineExtractor::new(f).unwrap();
            t.lines().for_each(|l| e.feed(l));
            assert_eq!(e.finish(), extract(Some(f), &t));
        }
        assert!(LineExtractor::new("other").is_none());
    }

    #[test]
    fn pi_sums_are_capped() {
        let line = "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"usage\":{\"output\":900000000000,\"cost\":{\"total\":900000.0}}}}\n";
        let u = extract(Some(PI_SESSION), &line.repeat(3)).unwrap();
        assert_eq!(u.output_tokens, Some(MAX_COUNT));
        assert_eq!(u.cost_usd, Some(MAX_COST_USD));
        assert_eq!(u.turns, Some(3));
    }

    #[test]
    fn agy_conversation_id_is_read_from_init_only() {
        let init = r#"{"event":"init","conversation_id":"conv-1_A","init":{"model":"m"}}"#;
        assert_eq!(agy_conversation_id(init).as_deref(), Some("conv-1_A"));
        // Only the init event carries the id the run can be resumed by.
        let other = r#"{"event":"result","conversation_id":"conv-2","init":{}}"#;
        assert_eq!(agy_conversation_id(other), None);
        assert_eq!(agy_conversation_id("not json \"init\""), None);
        for bad in ["", "has space", "a/b", "é"] {
            let l = format!(r#"{{"event":"init","conversation_id":"{bad}"}}"#);
            assert_eq!(agy_conversation_id(&l), None, "{bad:?}");
        }
        let long = "x".repeat(MAX_CONVERSATION_ID + 1);
        let l = format!(r#"{{"event":"init","conversation_id":"{long}"}}"#);
        assert_eq!(agy_conversation_id(&l), None);
    }

    #[test]
    fn agy_finished_run_uses_result_without_double_counting_steps() {
        // Invented agy stream-json log: two step_updates with usage, one
        // step_update without usage, and a final result event. `num_turns`
        // is 1 for the whole run, so `turns` counts the two usage steps.
        // Result tokens are deliberately slightly different from the step
        // sum to verify result replaces steps rather than adding to them.
        let t = concat!(
            r#"{"event":"init","conversation_id":"conv-fin-1","init":{"model":"gemini-synth"}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"status":"running"}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"usage":{"input_tokens":120,"output_tokens":45,"thinking_tokens":20,"cache_read_tokens":500,"total_tokens":165}}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"usage":{"input_tokens":80,"output_tokens":55,"thinking_tokens":15,"cache_read_tokens":900,"total_tokens":135}}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"completed","duration_seconds":18.4,"num_turns":1,"usage":{"input_tokens":205,"output_tokens":100,"thinking_tokens":35,"cache_read_tokens":1400,"total_tokens":305}}}"#,
            "\n",
        );
        let u = extract(Some(ANTIGRAVITY_STREAM), t).unwrap();
        assert_eq!(u.input_tokens, Some(205));
        assert_eq!(u.output_tokens, Some(100));
        assert_eq!(u.cache_read_tokens, Some(1400));
        assert_eq!(u.cache_write_tokens, None);
        assert_eq!(u.turns, Some(2));
        assert_eq!(u.api_ms, None);
        assert_eq!(u.cost_usd, None);
    }

    #[test]
    fn agy_quota_error_result_keeps_usage_without_double_counting() {
        let t = concat!(
            r#"{"event":"init","conversation_id":"conv-quota-1","init":{"model":"gemini-synth"}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"usage":{"input_tokens":300,"output_tokens":60,"thinking_tokens":10,"cache_read_tokens":1000,"total_tokens":360}}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"error","error":"quota exceeded","finished_reason":"quota","duration_seconds":9.1,"num_turns":1,"usage":{"input_tokens":300,"output_tokens":60,"thinking_tokens":10,"cache_read_tokens":1000,"total_tokens":360}}}"#,
            "\n",
        );
        let u = extract(Some(ANTIGRAVITY_STREAM), t).unwrap();
        assert_eq!(u.input_tokens, Some(300));
        assert_eq!(u.output_tokens, Some(60));
        assert_eq!(u.cache_read_tokens, Some(1000));
        assert_eq!(u.cache_write_tokens, None);
        assert_eq!(u.turns, Some(1));
        assert_eq!(u.api_ms, None);
        assert_eq!(u.cost_usd, None);
    }

    #[test]
    fn agy_killed_before_result_sums_steps() {
        let t = concat!(
            r#"{"event":"init","conversation_id":"conv-kill-1","init":{"model":"gemini-synth"}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"usage":{"input_tokens":100,"output_tokens":30,"thinking_tokens":12,"cache_read_tokens":400,"total_tokens":130}}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"status":"tool_running"}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"usage":{"input_tokens":50,"output_tokens":70,"thinking_tokens":25,"cache_read_tokens":600,"total_tokens":120}}}"#,
            "\n",
        );
        let u = extract(Some(ANTIGRAVITY_STREAM), t).unwrap();
        assert_eq!(u.input_tokens, Some(150));
        assert_eq!(u.output_tokens, Some(100));
        assert_eq!(u.cache_read_tokens, Some(1000));
        assert_eq!(u.cache_write_tokens, None);
        assert_eq!(u.turns, Some(2));
        assert_eq!(u.api_ms, None);
        assert_eq!(u.cost_usd, None);
    }

    #[test]
    fn agy_ignores_non_json_lines() {
        let t = concat!(
            "starting worker\n",
            r#"{"event":"init","conversation_id":"conv-noisy-1","init":{"model":"gemini-synth"}}"#,
            "\n",
            "root agent idle; waiting for step\n",
            "{not valid json \"usage\"\n",
            r#"{"event":"step_update","step_update":{"usage":{"input_tokens":40,"output_tokens":15,"thinking_tokens":5,"cache_read_tokens":200,"total_tokens":55}}}"#,
            "\n",
            "root agent idle; still running\n",
            r#"{"event":"result","result":{"status":"completed","duration_seconds":4.0,"num_turns":1,"usage":{"input_tokens":40,"output_tokens":15,"thinking_tokens":5,"cache_read_tokens":200,"total_tokens":55}}}"#,
            "\n",
            "trailing stderr text\n",
        );
        let u = extract(Some(ANTIGRAVITY_STREAM), t).unwrap();
        assert_eq!(u.input_tokens, Some(40));
        assert_eq!(u.output_tokens, Some(15));
        assert_eq!(u.cache_read_tokens, Some(200));
        assert_eq!(u.turns, Some(1));
        assert_eq!(u.cost_usd, None);
    }

    #[test]
    fn agy_sums_are_capped_and_invalid_values_dropped() {
        let step = r#"{"event":"step_update","step_update":{"usage":{"input_tokens":900000000000,"output_tokens":-5,"cache_read_tokens":1.5}}}"#;
        let u = extract(Some(ANTIGRAVITY_STREAM), &format!("{step}\n{step}\n")).unwrap();
        assert_eq!(u.input_tokens, Some(MAX_COUNT));
        assert_eq!(u.output_tokens, None);
        assert_eq!(u.cache_read_tokens, None);
        assert_eq!(u.turns, Some(2));
    }
}

#[cfg(test)]
mod bounded_tests {
    use super::*;

    #[test]
    fn bounded_drops_out_of_range_fields() {
        let u = Usage {
            input_tokens: Some(5),
            output_tokens: Some(-1),
            turns: Some(MAX_COUNT + 1),
            cost_usd: Some(f64::NAN),
            ..Default::default()
        };
        let b = u.bounded().unwrap();
        assert_eq!(b.input_tokens, Some(5));
        assert_eq!((b.output_tokens, b.turns, b.cost_usd), (None, None, None));
        assert_eq!(
            Usage {
                api_ms: Some(-4),
                ..Default::default()
            }
            .bounded(),
            None
        );
    }
}
