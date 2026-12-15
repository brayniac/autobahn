//! Per-turn usage inside one trajectory: what each model call cost, which
//! tools it called, how large their results were, and how much the next
//! call's context grew.
//!
//! A turn is one model response:
//!
//! - `claude-stream-json` and `claude-transcript-jsonl` (a Claude Code
//!   session or subagent transcript): one distinct `message.id` among the
//!   `assistant` events. Claude Code writes one event per content block, each
//!   carrying the same `usage`, so events are merged by id. An event with
//!   `parent_tool_use_id` set was made by a subagent; its turn records that
//!   id in [`Turn::subagent`].
//! - `pi-session-jsonl`: one assistant `message`.
//! - `antigravity-stream-json` is not supported here: `step_update` events
//!   carry per-call usage, but the stream does not expose tool call
//!   names/ids, tool result byte sizes (needed for `tools` and
//!   `top_context_adders`), subagent thread ids (needed for `subagent` and
//!   accurate per-thread `context_growth`), or per-turn costs / model list
//!   prices (`cost_split`), and autobahn-client uploads usage only for this
//!   format rather than the transcript.
//!
//! A turn's context is `input + cache_read + cache_write`, the size of the
//! prompt it was sent. [`Turn::context_growth`] is the next turn's context in
//! the same thread (main or one subagent) minus this one's: the tokens this
//! turn's output and tool results added, less anything compaction removed.
//!
//! Tolerance against the trajectory's own totals ([`crate::usage::extract`]):
//! input, cache-read and cache-write sums over the turns equal the totals in
//! most runs. `modelUsage` also counts model calls that write no `assistant`
//! event (Haiku calls, for example), so the attempt's columns can be larger.
//! Output is exact for pi and for transcripts. In `claude-stream-json`, an `assistant`
//! event's `output_tokens` is the count when the message started streaming,
//! so the turn sum is a lower bound and the `result` line's figure is the one
//! to use (job 6b1716e8: 1,576 summed against 34,903 reported).

use std::collections::HashMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::usage::{MAX_COUNT, Usage};
use crate::{CLAUDE_STREAM, CLAUDE_TRANSCRIPT, PI_SESSION};

/// Most turns kept from one trajectory; later turns are counted in
/// [`Breakdown::dropped_turns`] and left out.
pub const MAX_TURNS: usize = 10_000;
/// Most tool calls kept per turn.
pub const MAX_TOOLS_PER_TURN: usize = 64;
/// Longest tool name kept, in bytes; longer names are cut at a char boundary.
pub const MAX_TOOL_NAME: usize = 128;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolCall {
    pub name: String,
    /// Bytes of the tool result's text, 0 if no result was seen.
    pub result_bytes: u64,
    #[serde(skip)]
    id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Turn {
    /// Position among all turns, in the order they first appear.
    pub index: u32,
    /// The tool-use id of the Agent call whose subagent made this turn;
    /// absent for the main thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    /// The part of `cache_write_tokens` written with a one-hour lifetime
    /// (Claude only), which is priced higher than the five-minute kind.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write_1h_tokens: i64,
    pub tools: Vec<ToolCall>,
    /// Next turn's context in the same thread minus this turn's. Absent for
    /// a thread's last turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_growth: Option<i64>,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

impl Turn {
    /// Tokens in the prompt this turn was sent.
    pub fn context(&self) -> i64 {
        self.input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }
}

/// Notional cost split by token kind. The parts sum to the attempt's
/// reported cost. Not a charge for subscription use.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CostSplit {
    pub input_usd: f64,
    pub output_usd: f64,
    pub cache_read_usd: f64,
    pub cache_write_usd: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Breakdown {
    pub format: String,
    pub turns: Vec<Turn>,
    /// Turns past [`MAX_TURNS`], counted and not kept.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dropped_turns: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_split: Option<CostSplit>,
}

/// One tool call ranked by the context it added.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContextAdder {
    pub turn: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<String>,
    pub tool: String,
    pub result_bytes: u64,
    /// The turn's context growth, shared among its tool calls in proportion
    /// to their result bytes (equally if none had a result).
    pub context_added: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TurnTotals {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Summary {
    pub format: String,
    /// Main-thread turns.
    pub turns: usize,
    /// Turns made by subagents.
    pub subagent_turns: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dropped_turns: i64,
    /// Context of the first and last main-thread turn, and the largest.
    pub first_context: Option<i64>,
    pub last_context: Option<i64>,
    pub peak_context: Option<i64>,
    /// Sums over every turn, subagents included. See the module docs for how
    /// these compare with the attempt's totals.
    pub turn_totals: TurnTotals,
    pub tool_calls: usize,
    pub tool_result_bytes: u64,
    /// Tool calls by context added, largest first.
    pub top_context_adders: Vec<ContextAdder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_split: Option<CostSplit>,
}

/// The breakdown of `trajectory` in `format`, or `None` if the format has no
/// turns or none were found. `totals` is the trajectory's usage from
/// [`crate::usage::extract`]; it is used only for the cost split.
pub fn breakdown(format: &str, trajectory: &str, totals: Option<&Usage>) -> Option<Breakdown> {
    let mut e = TurnExtractor::new(format)?;
    for line in trajectory.lines() {
        e.feed(line);
    }
    e.finish(totals)
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Claude,
    Pi,
}

/// [`breakdown`] fed one line at a time. Memory use is one line plus the
/// kept turns.
pub struct TurnExtractor {
    kind: Kind,
    format: String,
    turns: Vec<Turn>,
    /// Claude message id to its turn.
    by_message: HashMap<String, usize>,
    /// Tool-use id to (turn, call).
    by_call: HashMap<String, (usize, usize)>,
    dropped: i64,
    /// Pi: summed `usage.cost` parts, if any message reported them.
    pi_cost: Option<CostSplit>,
}

impl TurnExtractor {
    /// `None` if `format` has no turns.
    pub fn new(format: &str) -> Option<Self> {
        let kind = match format {
            CLAUDE_STREAM | CLAUDE_TRANSCRIPT => Kind::Claude,
            PI_SESSION => Kind::Pi,
            _ => return None,
        };
        Some(Self {
            kind,
            format: format.to_string(),
            turns: Vec::new(),
            by_message: HashMap::new(),
            by_call: HashMap::new(),
            dropped: 0,
            pi_cost: None,
        })
    }

    /// One line of the trajectory, without its newline.
    pub fn feed(&mut self, line: &str) {
        match self.kind {
            Kind::Claude => {
                // Cheap pre-check before parsing.
                if !line.contains("assistant") && !line.contains("tool_result") {
                    return;
                }
                let Ok(v) = serde_json::from_str::<Value>(line) else {
                    return;
                };
                match v["type"].as_str() {
                    Some("assistant") => self.claude_assistant(&v),
                    Some("user") => self.results(&v["message"]["content"], "tool_use_id"),
                    _ => {}
                }
            }
            Kind::Pi => {
                let Ok(v) = serde_json::from_str::<Value>(line) else {
                    return;
                };
                let m = &v["message"];
                if v["type"] != "message" {
                    return;
                }
                match m["role"].as_str() {
                    Some("assistant") if m["usage"].is_object() => self.pi_assistant(m),
                    Some("toolResult") => {
                        if let Some(id) = m["toolCallId"].as_str() {
                            self.set_result(id, content_bytes(&m["content"]));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn new_turn(&mut self, subagent: Option<String>) -> Option<usize> {
        if self.turns.len() >= MAX_TURNS {
            self.dropped = self.dropped.saturating_add(1);
            return None;
        }
        let index = self.turns.len();
        self.turns.push(Turn {
            index: index as u32,
            subagent,
            ..Default::default()
        });
        Some(index)
    }

    fn claude_assistant(&mut self, v: &Value) {
        let m = &v["message"];
        let id = m["id"].as_str();
        let i = match id.and_then(|id| self.by_message.get(id)) {
            Some(&i) => i,
            None => {
                let sub = v["parent_tool_use_id"].as_str().map(str::to_string);
                let Some(i) = self.new_turn(sub) else {
                    return;
                };
                if let Some(id) = id {
                    self.by_message.insert(id.to_string(), i);
                }
                i
            }
        };
        let u = &m["usage"];
        let t = &mut self.turns[i];
        if u.is_object() {
            // Every event of a message carries the same usage, except that
            // output can grow; keep the largest.
            t.input_tokens = count(&u["input_tokens"]);
            t.cache_read_tokens = count(&u["cache_read_input_tokens"]);
            t.cache_write_tokens = count(&u["cache_creation_input_tokens"]);
            t.cache_write_1h_tokens = count(&u["cache_creation"]["ephemeral_1h_input_tokens"]);
            t.output_tokens = t.output_tokens.max(count(&u["output_tokens"]));
        }
        self.calls(i, &m["content"], "tool_use", "id");
    }

    fn pi_assistant(&mut self, m: &Value) {
        let Some(i) = self.new_turn(None) else {
            return;
        };
        let u = &m["usage"];
        let t = &mut self.turns[i];
        t.input_tokens = count(&u["input"]);
        t.output_tokens = count(&u["output"]);
        t.cache_read_tokens = count(&u["cacheRead"]);
        t.cache_write_tokens = count(&u["cacheWrite"]);
        let c = &u["cost"];
        if c.is_object() {
            let s = self.pi_cost.get_or_insert_with(CostSplit::default);
            s.input_usd += usd(&c["input"]);
            s.output_usd += usd(&c["output"]);
            s.cache_read_usd += usd(&c["cacheRead"]);
            s.cache_write_usd += usd(&c["cacheWrite"]);
        }
        self.calls(i, &m["content"], "toolCall", "id");
    }

    fn calls(&mut self, turn: usize, content: &Value, kind: &str, id_field: &str) {
        let Some(blocks) = content.as_array() else {
            return;
        };
        for b in blocks {
            if b["type"] != kind {
                continue;
            }
            let id = b[id_field].as_str().unwrap_or_default();
            if !id.is_empty() && self.by_call.contains_key(id) {
                continue;
            }
            let tools = &mut self.turns[turn].tools;
            if tools.len() >= MAX_TOOLS_PER_TURN {
                continue;
            }
            tools.push(ToolCall {
                name: cut(b["name"].as_str().unwrap_or("?")),
                result_bytes: 0,
                id: id.to_string(),
            });
            if !id.is_empty() {
                self.by_call
                    .insert(id.to_string(), (turn, self.turns[turn].tools.len() - 1));
            }
        }
    }

    fn results(&mut self, content: &Value, id_field: &str) {
        let Some(blocks) = content.as_array() else {
            return;
        };
        for b in blocks {
            if b["type"] != "tool_result" {
                continue;
            }
            if let Some(id) = b[id_field].as_str() {
                self.set_result(id, content_bytes(&b["content"]));
            }
        }
    }

    fn set_result(&mut self, id: &str, bytes: u64) {
        if let Some(&(t, c)) = self.by_call.get(id) {
            let call = &mut self.turns[t].tools[c];
            call.result_bytes = call.result_bytes.saturating_add(bytes);
        }
    }

    /// The breakdown, or `None` if no turn was found. `totals` gives the
    /// Claude cost split (see [`claude_cost_split`]).
    pub fn finish(mut self, totals: Option<&Usage>) -> Option<Breakdown> {
        if self.turns.is_empty() {
            return None;
        }
        // Context growth within each thread.
        let mut last: HashMap<Option<String>, usize> = HashMap::new();
        for i in 0..self.turns.len() {
            let key = self.turns[i].subagent.clone();
            if let Some(prev) = last.insert(key, i) {
                let g = self.turns[i].context() - self.turns[prev].context();
                self.turns[prev].context_growth = Some(g);
            }
        }
        let cost_split = match self.kind {
            Kind::Pi => self.pi_cost.take(),
            Kind::Claude => totals.and_then(|t| claude_cost_split(t, &self.turns)),
        };
        Some(Breakdown {
            format: self.format,
            turns: self.turns,
            dropped_turns: self.dropped,
            cost_split,
        })
    }
}

/// Claude Code's notional cost split by token kind, from the relative list
/// prices: input 1, output 5, cache read 0.05, five-minute cache write 1.25,
/// one-hour cache write 2. The ratios were fitted to `modelUsage` of 675
/// recorded `result` lines (Opus 5.5 and Sonnet 5.5), which they reproduce
/// exactly; scaling them to the reported `cost_usd` removes the per-model
/// price. The one-hour share of cache writes is taken from the turns.
///
/// This is an approximation in two ways. One set of ratios is applied to the
/// summed tokens of every model, so a run that mixes models with different
/// absolute prices and different token mixes is split as if one model made
/// every call. The one-hour share is estimated from the turns rather than
/// read from `modelUsage`'s `cacheCreationEphemeral1hInputTokens`, so calls
/// with no `assistant` event are assumed to have the turns' share.
/// `None` without a reported cost or with no tokens.
pub fn claude_cost_split(totals: &Usage, turns: &[Turn]) -> Option<CostSplit> {
    let cost = totals.cost_usd?;
    let f = |v: Option<i64>| v.unwrap_or(0) as f64;
    let (cw_all, cw_1h) = turns.iter().fold((0f64, 0f64), |(a, b), t| {
        (
            a + t.cache_write_tokens as f64,
            b + t.cache_write_1h_tokens as f64,
        )
    });
    let share_1h = if cw_all > 0.0 { cw_1h / cw_all } else { 0.0 };
    let input = f(totals.input_tokens);
    let output = f(totals.output_tokens) * 5.0;
    let read = f(totals.cache_read_tokens) * 0.05;
    let cw = f(totals.cache_write_tokens);
    let write = cw * share_1h * 2.0 + cw * (1.0 - share_1h) * 1.25;
    let w = input + output + read + write;
    if w <= 0.0 {
        return None;
    }
    let k = cost / w;
    Some(CostSplit {
        input_usd: input * k,
        output_usd: output * k,
        cache_read_usd: read * k,
        cache_write_usd: write * k,
    })
}

/// Summarise `b`, keeping the `top` largest context adders.
pub fn summarize(b: &Breakdown, top: usize) -> Summary {
    let main: Vec<&Turn> = b.turns.iter().filter(|t| t.subagent.is_none()).collect();
    let mut totals = TurnTotals::default();
    let mut adders = Vec::new();
    let mut tool_calls = 0;
    let mut bytes = 0u64;
    for t in &b.turns {
        totals.input_tokens = totals.input_tokens.saturating_add(t.input_tokens);
        totals.output_tokens = totals.output_tokens.saturating_add(t.output_tokens);
        totals.cache_read_tokens = totals.cache_read_tokens.saturating_add(t.cache_read_tokens);
        totals.cache_write_tokens = totals
            .cache_write_tokens
            .saturating_add(t.cache_write_tokens);
        tool_calls += t.tools.len();
        let turn_bytes: u64 = t.tools.iter().map(|c| c.result_bytes).sum();
        bytes = bytes.saturating_add(turn_bytes);
        let growth = t.context_growth.unwrap_or(0).max(0);
        for c in &t.tools {
            let share = if turn_bytes > 0 {
                c.result_bytes as f64 / turn_bytes as f64
            } else {
                1.0 / t.tools.len() as f64
            };
            adders.push(ContextAdder {
                turn: t.index,
                subagent: t.subagent.clone(),
                tool: c.name.clone(),
                result_bytes: c.result_bytes,
                context_added: (growth as f64 * share).round() as i64,
            });
        }
    }
    adders.sort_by(|a, b| {
        b.context_added
            .cmp(&a.context_added)
            .then(b.result_bytes.cmp(&a.result_bytes))
            .then(a.turn.cmp(&b.turn))
    });
    adders.truncate(top);
    Summary {
        format: b.format.clone(),
        turns: main.len(),
        subagent_turns: b.turns.len() - main.len(),
        dropped_turns: b.dropped_turns,
        first_context: main.first().map(|t| t.context()),
        last_context: main.last().map(|t| t.context()),
        peak_context: main.iter().map(|t| t.context()).max(),
        turn_totals: totals,
        tool_calls,
        tool_result_bytes: bytes,
        top_context_adders: adders,
        cost_split: b.cost_split.clone(),
    }
}

/// Usage of a Claude Code transcript (a session's or a subagent's `.jsonl`),
/// summed over its turns, with a notional cost if the model's list prices
/// are known ([`list_price_per_mtok`]). `None` if it has no turns.
pub fn transcript_usage(transcript: &str) -> Option<Usage> {
    let mut e = TurnExtractor::new(CLAUDE_TRANSCRIPT)?;
    let mut model: Option<String> = None;
    for line in transcript.lines() {
        if model.is_none()
            && line.contains("\"model\"")
            && let Ok(v) = serde_json::from_str::<Value>(line)
            && v["type"] == "assistant"
            && let Some(m) = v["message"]["model"].as_str()
            && !m.starts_with('<')
        {
            model = Some(m.to_string());
        }
        e.feed(line);
    }
    let b = e.finish(None)?;
    Some(usage_of_turns(&b.turns, model.as_deref()))
}

/// The turns' sums as [`Usage`], with `turns` set and a notional cost from
/// [`list_price_per_mtok`] for `model`.
pub fn usage_of_turns(turns: &[Turn], model: Option<&str>) -> Usage {
    let mut t = TurnTotals::default();
    let mut cw_1h = 0i64;
    for x in turns {
        t.input_tokens = t.input_tokens.saturating_add(x.input_tokens);
        t.output_tokens = t.output_tokens.saturating_add(x.output_tokens);
        t.cache_read_tokens = t.cache_read_tokens.saturating_add(x.cache_read_tokens);
        t.cache_write_tokens = t.cache_write_tokens.saturating_add(x.cache_write_tokens);
        cw_1h = cw_1h.saturating_add(x.cache_write_1h_tokens);
    }
    let cost = model.and_then(|m| {
        list_cost_usd(
            m,
            t.input_tokens,
            t.output_tokens,
            t.cache_read_tokens,
            t.cache_write_tokens,
            cw_1h,
        )
    });
    Usage {
        input_tokens: Some(t.input_tokens.min(MAX_COUNT)),
        output_tokens: Some(t.output_tokens.min(MAX_COUNT)),
        cache_read_tokens: Some(t.cache_read_tokens.min(MAX_COUNT)),
        cache_write_tokens: Some(t.cache_write_tokens.min(MAX_COUNT)),
        turns: Some((turns.len() as i64).min(MAX_COUNT)),
        api_ms: None,
        cost_usd: cost,
    }
}

/// Notional cost in USD of the given token counts at `model`'s list price
/// ([`list_price_per_mtok`]), with the price ratios of [`claude_cost_split`].
/// `cache_write_1h` is the part of `cache_write` written with a one-hour
/// lifetime. `None` for a model whose price is not known.
pub fn list_cost_usd(
    model: &str,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    cache_write_1h: i64,
) -> Option<f64> {
    list_price_per_mtok(model).map(|p| {
        let cw_5m = (cache_write - cache_write_1h).max(0);
        p * (input as f64
            + 5.0 * output as f64
            + 0.05 * cache_read as f64
            + 1.25 * cw_5m as f64
            + 2.0 * cache_write_1h as f64)
            / 1e6
    })
}

/// List price of one million input tokens in USD, for the models whose
/// price was fitted from Claude Code's reported `costUSD` (see
/// [`claude_cost_split`] for the ratios of the other kinds). `None` for any
/// other model.
pub fn list_price_per_mtok(model: &str) -> Option<f64> {
    // A model id may carry a context suffix such as "[1m]".
    let base = model.split('[').next().unwrap_or(model);
    match base {
        "claude-opus-5-5" => Some(4.0),
        "claude-sonnet-5-5" => Some(2.0),
        _ => None,
    }
}

pub(crate) fn count(v: &Value) -> i64 {
    v.as_i64()
        .filter(|n| (0..=MAX_COUNT).contains(n))
        .unwrap_or(0)
}

fn usd(v: &Value) -> f64 {
    v.as_f64()
        .filter(|c| c.is_finite() && *c >= 0.0)
        .unwrap_or(0.0)
}

fn cut(name: &str) -> String {
    if name.len() <= MAX_TOOL_NAME {
        return name.to_string();
    }
    let mut end = MAX_TOOL_NAME;
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].to_string()
}

/// Bytes of a tool result: a string's length, or the summed length of the
/// text blocks in an array; a non-text block counts as its JSON length.
fn content_bytes(c: &Value) -> u64 {
    match c {
        Value::String(s) => s.len() as u64,
        Value::Array(blocks) => blocks
            .iter()
            .map(|b| match b["text"].as_str() {
                Some(t) => t.len() as u64,
                None => serde_json::to_string(b).map_or(0, |s| s.len() as u64),
            })
            .sum(),
        Value::Null => 0,
        other => other.to_string().len() as u64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_of_one_message_merge_and_results_attach() {
        let t = concat!(
            r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"thinking","thinking":"x"}],"usage":{"input_tokens":1,"cache_read_input_tokens":100,"cache_creation_input_tokens":10,"output_tokens":2}}}"#,
            "\n",
            r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"tool_use","id":"t1","name":"Bash"},{"type":"tool_use","id":"t2","name":"Read"}],"usage":{"input_tokens":1,"cache_read_input_tokens":100,"cache_creation_input_tokens":10,"output_tokens":7}}}"#,
            "\n",
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"abcd"},{"type":"tool_result","tool_use_id":"t2","content":[{"type":"text","text":"abcdefghijkl"}]}]}}"#,
            "\n",
            r#"{"type":"assistant","message":{"id":"m2","content":[],"usage":{"input_tokens":1,"cache_read_input_tokens":110,"cache_creation_input_tokens":40,"output_tokens":3}}}"#,
            "\n",
        );
        let b = breakdown(CLAUDE_STREAM, t, None).unwrap();
        assert_eq!(b.turns.len(), 2);
        let t0 = &b.turns[0];
        assert_eq!(t0.output_tokens, 7);
        assert_eq!(
            t0.tools.iter().map(|c| c.result_bytes).collect::<Vec<_>>(),
            [4, 12]
        );
        assert_eq!(t0.context_growth, Some(151 - 111));
        assert_eq!(b.turns[1].context_growth, None);
        let s = summarize(&b, 5);
        // 40 tokens of growth split 4:12 by bytes.
        assert_eq!(s.top_context_adders[0].tool, "Read");
        assert_eq!(s.top_context_adders[0].context_added, 30);
        assert_eq!(s.top_context_adders[1].context_added, 10);
        assert_eq!((s.first_context, s.last_context), (Some(111), Some(151)));
    }

    #[test]
    fn subagent_turns_are_their_own_thread() {
        let t = concat!(
            r#"{"type":"assistant","message":{"id":"a","content":[{"type":"tool_use","id":"ag","name":"Agent"}],"usage":{"cache_read_input_tokens":100}}}"#,
            "\n",
            r#"{"type":"assistant","parent_tool_use_id":"ag","message":{"id":"s1","content":[],"usage":{"cache_read_input_tokens":10}}}"#,
            "\n",
            r#"{"type":"assistant","message":{"id":"b","content":[],"usage":{"cache_read_input_tokens":130}}}"#,
            "\n",
            r#"{"type":"assistant","parent_tool_use_id":"ag","message":{"id":"s2","content":[],"usage":{"cache_read_input_tokens":25}}}"#,
            "\n",
        );
        let b = breakdown(CLAUDE_STREAM, t, None).unwrap();
        assert_eq!(b.turns[0].context_growth, Some(30));
        assert_eq!(b.turns[1].context_growth, Some(15));
        assert_eq!(b.turns[1].subagent.as_deref(), Some("ag"));
        let s = summarize(&b, 1);
        assert_eq!((s.turns, s.subagent_turns), (2, 2));
    }

    #[test]
    fn turns_past_the_cap_are_counted_not_kept() {
        let line = r#"{"type":"message","message":{"role":"assistant","usage":{"input":1}}}"#;
        let t = format!("{line}\n").repeat(MAX_TURNS + 3);
        let b = breakdown(PI_SESSION, &t, None).unwrap();
        assert_eq!(b.turns.len(), MAX_TURNS);
        assert_eq!(b.dropped_turns, 3);
    }

    #[test]
    fn long_tool_names_are_cut_on_a_char_boundary() {
        let name = "é".repeat(MAX_TOOL_NAME);
        let c = cut(&name);
        assert!(c.len() <= MAX_TOOL_NAME && name.starts_with(&c));
    }

    #[test]
    fn nothing_usable_is_none() {
        assert!(breakdown(CLAUDE_STREAM, "garbage\n{}", None).is_none());
        assert!(breakdown("other", "{}", None).is_none());
    }

    #[test]
    fn cost_split_sums_to_the_reported_cost() {
        let totals = Usage {
            input_tokens: Some(122),
            output_tokens: Some(34903),
            cache_read_tokens: Some(6448781),
            cache_write_tokens: Some(137682),
            cost_usd: Some(3.0897602),
            ..Default::default()
        };
        let turn = Turn {
            cache_write_tokens: 137682,
            cache_write_1h_tokens: 137682,
            ..Default::default()
        };
        let s = claude_cost_split(&totals, &[turn]).unwrap();
        let sum = s.input_usd + s.output_usd + s.cache_read_usd + s.cache_write_usd;
        assert!((sum - 3.0897602).abs() < 1e-9);
        // Opus 5.5 at $4 per million input tokens: cache reads at $0.20.
        assert!((s.cache_read_usd - 6448781.0 * 0.2e-6).abs() < 1e-6);
    }
}
