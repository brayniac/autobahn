//! Per-turn breakdowns of recorded trajectories.
//!
//! The fixtures are real captures of autobahn's own (AB) work, with every
//! text field (prompts, thinking, tool inputs and results) replaced by `x`
//! repeated to the same byte length. Ids, tool names, usage and result lines
//! are as recorded.
//!
//! - `claude-large-tool-result.jsonl`: job 6b0f1f96 (task AB-41), 23 turns,
//!   one Read result of 36,828 bytes.
//! - `claude-subagent-multi-result.jsonl`: job 6b16eb17 (task AB-107), one
//!   subagent (28 turns beside the main thread's 38) and two `result` lines.
//! - `pi-large-tool-result.jsonl`: job 6b1329fc (task AB-133), 31 turns, one
//!   bash result of 42,384 bytes; the next largest is 13,897.
//! - `claude-subagent-transcript.jsonl`: the first 88 events of the reviewer
//!   subagent's transcript from the AB-100 review, in an autobahn lead
//!   session's `subagents/` directory.

use autobahn_types::turns::{self, Breakdown, list_price_per_mtok, summarize};
use autobahn_types::usage::{self, Usage};
use autobahn_types::{CLAUDE_STREAM, PI_SESSION};

fn fixture(name: &str) -> String {
    let p = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
}

fn sums(b: &Breakdown) -> (i64, i64, i64, i64) {
    b.turns.iter().fold((0, 0, 0, 0), |a, t| {
        (
            a.0 + t.input_tokens,
            a.1 + t.cache_read_tokens,
            a.2 + t.cache_write_tokens,
            a.3 + t.output_tokens,
        )
    })
}

fn parse(format: &str, name: &str) -> (Usage, Breakdown) {
    let t = fixture(name);
    let totals = usage::extract(Some(format), &t).unwrap();
    let b = turns::breakdown(format, &t, Some(&totals)).unwrap();
    (totals, b)
}

#[test]
fn claude_large_tool_result_is_the_top_context_adder() {
    let (totals, b) = parse(CLAUDE_STREAM, "claude-large-tool-result.jsonl");
    let s = summarize(&b, 5);
    let top = &s.top_context_adders[0];
    assert_eq!((top.tool.as_str(), top.result_bytes), ("Read", 36828));
    // The 36,828 bytes added 13,962 tokens of context.
    assert!(
        (10_000..16_000).contains(&top.context_added),
        "{}",
        top.context_added
    );
    assert!(top.context_added > 2 * s.top_context_adders[1].context_added);

    // Input, cache-read and cache-write equal the result line in this run
    // (no model calls without an `assistant` event); output is a lower bound
    // (module docs of `turns`).
    let (i, r, w, o) = sums(&b);
    assert_eq!(Some(i), totals.input_tokens);
    assert_eq!(Some(r), totals.cache_read_tokens);
    assert_eq!(Some(w), totals.cache_write_tokens);
    assert!(Some(o) <= totals.output_tokens);
    assert_eq!((s.turns, s.subagent_turns), (23, 0));

    let c = s.cost_split.unwrap();
    let sum = c.input_usd + c.output_usd + c.cache_read_usd + c.cache_write_usd;
    assert!((sum - totals.cost_usd.unwrap()).abs() < 1e-9);
}

#[test]
fn claude_subagents_and_result_segments_are_all_counted() {
    let (totals, b) = parse(CLAUDE_STREAM, "claude-subagent-multi-result.jsonl");
    // modelUsage of the last result line: main thread and the subagent.
    assert_eq!(totals.cache_read_tokens, Some(4_777_311));
    assert_eq!(totals.cache_write_tokens, Some(183_068));
    assert_eq!(totals.output_tokens, Some(48_217));
    assert_eq!(totals.turns, Some(37 + 4));
    assert_eq!(totals.cost_usd, Some(3.1335502));

    // This run made no model call without an `assistant` event, so the turn
    // sums equal `modelUsage`.
    let (i, r, w, _) = sums(&b);
    assert_eq!(
        (Some(i), Some(r), Some(w)),
        (
            totals.input_tokens,
            totals.cache_read_tokens,
            totals.cache_write_tokens
        )
    );
    // The main thread alone is the two result lines' `usage` summed.
    let main_read: i64 = b
        .turns
        .iter()
        .filter(|t| t.subagent.is_none())
        .map(|t| t.cache_read_tokens)
        .sum();
    assert_eq!(main_read, 2_576_299 + 427_296);
    let s = summarize(&b, 3);
    assert_eq!((s.turns, s.subagent_turns), (38, 28));
    assert_eq!(s.turns + s.subagent_turns, b.turns.len());
}

#[test]
fn pi_large_tool_result_is_the_top_context_adder() {
    let (totals, b) = parse(PI_SESSION, "pi-large-tool-result.jsonl");
    let s = summarize(&b, 5);
    let top = &s.top_context_adders[0];
    assert_eq!((top.tool.as_str(), top.result_bytes), ("bash", 42384));
    // 11,862 tokens against 6,038 for the 13,897-byte result.
    assert!(2 * top.context_added > 3 * s.top_context_adders[1].context_added);
    // pi totals are the sum of its messages, so every field is exact.
    let (i, r, w, o) = sums(&b);
    assert_eq!(
        (Some(i), Some(r), Some(w), Some(o)),
        (
            totals.input_tokens,
            totals.cache_read_tokens,
            totals.cache_write_tokens,
            totals.output_tokens
        )
    );
    assert_eq!(Some(b.turns.len() as i64), totals.turns);
}

#[test]
fn transcript_usage_sums_distinct_messages() {
    let t = fixture("claude-subagent-transcript.jsonl");
    let u = turns::transcript_usage(&t).unwrap();
    // 88 assistant events, 49 distinct message ids.
    assert_eq!(u.turns, Some(49));
    assert!(u.output_tokens.unwrap() > 10_000, "{:?}", u.output_tokens);
    assert!(u.cost_usd.unwrap() > 0.0);
    assert_eq!(list_price_per_mtok("claude-opus-5-5[1m]"), Some(4.0));
    assert_eq!(list_price_per_mtok("unknown"), None);
}
