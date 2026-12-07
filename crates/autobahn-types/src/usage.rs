//! Token usage and timing read out of an attempt's trajectory.
//!
//! - `claude-stream-json`: the last `"type":"result"` line carries `usage`,
//!   `num_turns`, `duration_api_ms` and `total_cost_usd`.
//! - `pi-session-jsonl`: each assistant message carries `usage`; the
//!   attempt's usage is the sum over them.
//!
//! A field the trajectory does not report is `None`. A trajectory with no
//! usage at all gives `None` from [`extract`], never an error.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{CLAUDE_STREAM, PI_SESSION};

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
    let u = match format? {
        CLAUDE_STREAM => claude(trajectory),
        PI_SESSION => pi(trajectory),
        _ => return None,
    };
    (!u.is_empty()).then_some(u)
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

fn claude(t: &str) -> Usage {
    let result = t
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .rfind(|v| v["type"] == "result");
    let Some(r) = result else {
        return Usage::default();
    };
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

fn pi(t: &str) -> Usage {
    fn add(acc: &mut Option<i64>, v: Option<i64>) {
        if let Some(v) = v {
            *acc = Some(acc.unwrap_or(0).saturating_add(v).min(MAX_COUNT));
        }
    }
    let mut out = Usage::default();
    let mut total_cost: Option<f64> = None;
    for line in t.lines() {
        let Ok(e) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let m = &e["message"];
        if e["type"] != "message" || m["role"] != "assistant" || !m["usage"].is_object() {
            continue;
        }
        let u = &m["usage"];
        add(&mut out.input_tokens, count(&u["input"]));
        add(&mut out.output_tokens, count(&u["output"]));
        add(&mut out.cache_read_tokens, count(&u["cacheRead"]));
        add(&mut out.cache_write_tokens, count(&u["cacheWrite"]));
        add(&mut out.turns, Some(1));
        if let Some(c) = cost(&u["cost"]) {
            total_cost = Some((total_cost.unwrap_or(0.0) + c).min(MAX_COST_USD));
        }
    }
    out.cost_usd = total_cost;
    out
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
        assert_eq!(extract(Some("other"), "{}"), None);
        assert_eq!(extract(None, "{}"), None);
    }

    fn result_line(extra: &str) -> String {
        format!("{{\"type\":\"result\"{extra}}}\n")
    }

    #[test]
    fn claude_uses_last_result_line() {
        let t = format!(
            "{}{}",
            result_line(",\"num_turns\":1,\"usage\":{\"output_tokens\":5}"),
            result_line(",\"num_turns\":9,\"usage\":{\"output_tokens\":50}")
        );
        let u = extract(Some(CLAUDE_STREAM), &t).unwrap();
        assert_eq!((u.turns, u.output_tokens), (Some(9), Some(50)));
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
    fn pi_sums_are_capped() {
        let line = "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"usage\":{\"output\":900000000000,\"cost\":{\"total\":900000.0}}}}\n";
        let u = extract(Some(PI_SESSION), &line.repeat(3)).unwrap();
        assert_eq!(u.output_tokens, Some(MAX_COUNT));
        assert_eq!(u.cost_usd, Some(MAX_COST_USD));
        assert_eq!(u.turns, Some(3));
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
