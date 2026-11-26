//! `autobahn-server training-export`: write reviewed attempts out as
//! fine-tuning data.
//!
//! Only customers opted in to training are read. Each file is JSON Lines:
//!
//! - `sft.jsonl`: trajectories of accepted attempts whose reviews marked no
//!   claim unsupported, as chat messages.
//! - `dpo_attempts.jsonl`: an accepted and a rejected attempt with the same
//!   prompt. `prompt` is the shared messages up to the task, `chosen` and
//!   `rejected` the rest.
//! - `dpo_handoff.jsonl`: the worker's handoff (rejected) against the
//!   reviewer's corrected one (chosen). The prompt is the task prompt plus
//!   the diff, not the worker's full trajectory, so it approximates the
//!   situation the worker wrote the handoff in.
//! - `claims.jsonl`: one checked claim per line, with the handoff and diff
//!   it was checked against; an evaluation set for handoff accuracy.
//! - `manifest.json`: counts, the options used, and why records were
//!   skipped.
//!
//! A record is dropped when a model matching `exclude_models` wrote any of:
//! the worker's trajectory (the configured model, or one named on an
//! assistant turn), its handoff, the corrected handoff, the claim evidence
//! (the reviewer's model), or, unless `check_prompts` is off, text in the
//! prompt (the task's authors and editors and the handoff it carried).
//! Tool output in a trajectory is not checked. When any exclusion is set,
//! an agent whose model was not recorded counts as excluded; a person
//! never does. Use it for models whose terms do not allow training
//! on their output. Each record names the model whose review selected it
//! (`labeled_by`), which this does not filter.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

use crate::model::{AttemptOutcome, Review, Verdict, ts};
use crate::service::{Service, TrainingAttempt, unsupported};

/// The trajectory format autobahn-client records for pi.
pub const PI_SESSION: &str = "pi-session-jsonl";
/// Preference pairs written per prompt, at most.
const MAX_PAIRS_PER_PROMPT: usize = 4;

pub struct Options {
    /// Model name globs (`*` matches any run of characters) whose output
    /// must not appear in the dataset.
    pub exclude_models: Vec<String>,
    /// Apply the exclusion to prompt text too. Off keeps records whose
    /// prompt (but no completion) contains an excluded model's text.
    pub check_prompts: bool,
}

#[derive(Default, serde::Serialize)]
pub struct Counts {
    pub attempts: usize,
    pub sft: usize,
    pub dpo_attempts: usize,
    pub dpo_handoff: usize,
    pub claims: usize,
    pub skipped: BTreeMap<String, usize>,
}

impl Counts {
    fn skip(&mut self, why: &str) {
        *self.skipped.entry(why.to_string()).or_default() += 1;
    }
}

/// `*`-only glob match, case-insensitive.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && p[pi] != '*' && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

impl Options {
    /// Whether text by `model` must be left out. Unknown counts as
    /// excluded once any exclusion is set.
    fn excluded(&self, model: Option<&str>) -> bool {
        if self.exclude_models.is_empty() {
            return false;
        }
        match model.map(str::trim).filter(|m| !m.is_empty()) {
            None => true,
            Some(m) => self.exclude_models.iter().any(|g| glob_match(g, m)),
        }
    }

    /// Whether the attempt's prompt holds text by an excluded model. An
    /// author without "/" is a person.
    fn prompt_excluded(&self, a: &TrainingAttempt) -> bool {
        self.check_prompts
            && a.prompt_sources
                .iter()
                .any(|s| s.author.contains('/') && self.excluded(s.model.as_deref()))
    }

    /// Whether any model that wrote part of the attempt (the configured
    /// one, or one named on an assistant turn) is excluded.
    fn worker_excluded(&self, a: &TrainingAttempt, turn_models: &[String]) -> bool {
        self.excluded(a.model.as_deref()) || turn_models.iter().any(|m| self.excluded(Some(m)))
    }
}

/// The review that decides an attempt's label: its newest.
fn latest(a: &TrainingAttempt) -> Option<&Review> {
    a.reviews.last()
}

fn labeled_by(r: &Review) -> Value {
    json!(r.agent.as_ref().and_then(|a| a.model.clone()))
}

/// Whether the attempt is a clean positive example: succeeded, accepted by
/// its newest review, its handoff's claims checked (if it has a handoff),
/// and none of them unsupported.
fn is_good(a: &TrainingAttempt) -> bool {
    a.outcome == AttemptOutcome::Succeeded
        && latest(a).is_some_and(|r| {
            r.verdict == Verdict::Accept
                && (a.handoff.is_none() || !r.claims.is_empty())
                && unsupported(r).next().is_none()
        })
}

fn is_bad(a: &TrainingAttempt) -> bool {
    latest(a).is_some_and(|r| r.verdict == Verdict::Reject)
}

/// Text parts of a pi content value: a string, or an array of
/// `{type: "text", text}` parts (other part types are dropped).
fn pi_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|p| p["type"] == "text")
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// Entry types that carry no conversation text and can be skipped. Any
/// other type on the path (compaction, context edits, extension messages)
/// changes what the model saw in a way this conversion does not reproduce,
/// so the trajectory is refused.
const PI_SKIPPABLE: &[&str] = &[
    "session",
    "model_change",
    "thinking_level_change",
    "message",
];

/// A pi session as chat messages, and the models named on its assistant
/// turns.
#[derive(Debug)]
pub struct PiConversation {
    pub messages: Vec<Value>,
    /// The tools the model was offered, as OpenAI-style function
    /// definitions, from the system message's `toolsAdded`.
    pub tools: Vec<Value>,
    pub models: Vec<String>,
}

/// Convert a pi session (JSON Lines) to OpenAI-style chat messages. pi
/// stores a tree of entries linked by `parentId`; the conversation is the
/// path from the last message back to the root. Assistant reasoning goes in
/// `reasoning_content`, and the system message's `toolsAdded` becomes
/// `tools`.
///
/// Refused because the converted messages would differ from what the model
/// saw: more than one root entry (two sessions, or one that pi reset); a
/// `parentId` that names no entry; entry types and message roles this does
/// not model; a system message after the first (pi writes those as patches
/// to the first) or one that removes tools.
///
/// Refused because the session is not a usable example: no user message,
/// or an assistant turn that ended in an error, was aborted or hit the
/// length limit.
pub fn pi_messages(session: &str) -> Result<PiConversation> {
    let mut entries: BTreeMap<String, Value> = BTreeMap::new();
    let mut last_message: Option<String> = None;
    let mut roots = 0;
    for (n, line) in session.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let v: Value =
            serde_json::from_str(line).with_context(|| format!("trajectory line {}", n + 1))?;
        // The header; every session also starts with a root entry, so two
        // sessions show as two roots.
        if v["type"] == "session" {
            continue;
        }
        if v["parentId"].is_null() {
            roots += 1;
        }
        let Some(id) = v["id"].as_str().map(String::from) else {
            continue;
        };
        if v["type"] == "message" {
            last_message = Some(id.clone());
        }
        entries.insert(id, v);
    }
    if roots > 1 {
        anyhow::bail!("trajectory holds more than one session");
    }
    let mut path = Vec::new();
    let mut cur = last_message;
    while let Some(id) = cur {
        let Some(e) = entries.get(&id) else {
            anyhow::bail!("trajectory parentId {id:?} names no entry");
        };
        if path.len() > entries.len() {
            anyhow::bail!("trajectory parentId links form a cycle");
        }
        path.push(e);
        cur = e["parentId"].as_str().map(String::from);
    }
    path.reverse();

    let mut out = Vec::new();
    let mut tools: Vec<Value> = Vec::new();
    let mut models: Vec<String> = Vec::new();
    for e in path {
        let kind = e["type"].as_str().unwrap_or("");
        if !PI_SKIPPABLE.contains(&kind) {
            anyhow::bail!("unsupported pi entry type {kind:?} in the conversation");
        }
        if kind != "message" {
            continue;
        }
        let m = &e["message"];
        if m["role"] == "assistant" {
            if let Some(r @ ("error" | "aborted" | "length")) = m["stopReason"].as_str() {
                anyhow::bail!("an assistant turn ended with stopReason {r:?}");
            }
            if let Some(model) = m["model"].as_str()
                && !models.iter().any(|x| x == model)
            {
                models.push(model.to_string());
            }
        }
        match m["role"].as_str() {
            Some("system") => {
                if !out.is_empty() {
                    anyhow::bail!("a system message after the start of the conversation");
                }
                if m.get("toolsRemoved").is_some_and(|v| !v.is_null()) {
                    anyhow::bail!("a system message that removes tools");
                }
                for t in m["toolsAdded"].as_array().into_iter().flatten() {
                    tools.push(json!({
                        "type": "function",
                        "function": {
                            "name": t["name"],
                            "description": t["description"],
                            "parameters": t["parameters"],
                        }
                    }));
                }
                let mut text = pi_text(&m["content"]);
                if text.is_empty()
                    && let Some(sections) = m["sections"].as_object()
                {
                    text = sections
                        .values()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n\n");
                }
                out.push(json!({ "role": "system", "content": text }));
            }
            Some("user") => out.push(json!({ "role": "user", "content": pi_text(&m["content"]) })),
            Some("assistant") => {
                let parts = m["content"].as_array().cloned().unwrap_or_default();
                let text: String = parts
                    .iter()
                    .filter(|p| p["type"] == "text")
                    .filter_map(|p| p["text"].as_str())
                    .collect();
                let thinking: String = parts
                    .iter()
                    .filter(|p| p["type"] == "thinking")
                    .filter_map(|p| p["thinking"].as_str())
                    .collect();
                let calls: Vec<Value> = parts
                    .iter()
                    .filter(|p| p["type"] == "toolCall")
                    .map(|p| {
                        json!({
                            "id": p["id"],
                            "type": "function",
                            "function": {
                                "name": p["name"],
                                "arguments": serde_json::to_string(&p["arguments"]).unwrap_or_default(),
                            }
                        })
                    })
                    .collect();
                let mut msg = Map::new();
                msg.insert("role".into(), json!("assistant"));
                msg.insert("content".into(), json!(text));
                if !thinking.is_empty() {
                    msg.insert("reasoning_content".into(), json!(thinking));
                }
                if !calls.is_empty() {
                    msg.insert("tool_calls".into(), Value::Array(calls));
                }
                out.push(Value::Object(msg));
            }
            Some("toolResult") => out.push(json!({
                "role": "tool",
                "tool_call_id": m["toolCallId"],
                "name": m["toolName"],
                "content": pi_text(&m["content"]),
            })),
            other => anyhow::bail!("unsupported pi message role {other:?}"),
        }
    }
    if !out.iter().any(|m| m["role"] == "user") {
        anyhow::bail!("trajectory has no user message");
    }
    Ok(PiConversation {
        messages: out,
        tools,
        models,
    })
}

/// The attempt's trajectory as chat messages, or why it has none.
fn messages(a: &TrainingAttempt) -> std::result::Result<PiConversation, &'static str> {
    let Some(t) = &a.trajectory else {
        return Err("no trajectory");
    };
    if a.trajectory_format.as_deref() != Some(PI_SESSION) {
        return Err("trajectory format not supported");
    }
    match pi_messages(t) {
        Ok(c) if c.messages.iter().any(|m| m["role"] == "assistant") => Ok(c),
        Ok(_) => Err("trajectory has no assistant turns"),
        Err(_) => {
            Err("trajectory not convertible (unparseable, unsupported entries or errored turns)")
        }
    }
}

/// Split messages after the first user message: the shared prompt, and the
/// model's part.
fn split_prompt(mut m: Vec<Value>) -> (Vec<Value>, Vec<Value>) {
    let at = m
        .iter()
        .position(|x| x["role"] == "user")
        .map_or(0, |i| i + 1);
    let rest = m.split_off(at);
    (m, rest)
}

fn handoff_prompt(a: &TrainingAttempt) -> String {
    format!(
        "{}\n\nYou have finished working. These are your changes:\n\n```diff\n{}\n```\n\n\
         Write the handoff now.",
        a.prompt.trim_end(),
        a.diff.as_deref().unwrap_or("").trim_end()
    )
}

struct Out {
    file: std::io::BufWriter<std::fs::File>,
}

impl Out {
    fn create(dir: &Path, name: &str) -> Result<Self> {
        let p = dir.join(name);
        let f = std::fs::File::create(&p).with_context(|| format!("creating {}", p.display()))?;
        Ok(Self {
            file: std::io::BufWriter::new(f),
        })
    }

    fn write(&mut self, v: &Value) -> Result<()> {
        serde_json::to_writer(&mut self.file, v)?;
        self.file.write_all(b"\n")?;
        Ok(())
    }
}

pub async fn export(svc: &Service, dir: &Path, opts: &Options) -> Result<Counts> {
    std::fs::create_dir_all(dir)?;
    let attempts = svc.training_attempts().await?;
    let mut counts = Counts {
        attempts: attempts.len(),
        ..Default::default()
    };
    let mut sft = Out::create(dir, "sft.jsonl")?;
    let mut dpo_attempts = Out::create(dir, "dpo_attempts.jsonl")?;
    let mut dpo_handoff = Out::create(dir, "dpo_handoff.jsonl")?;
    let mut claims = Out::create(dir, "claims.jsonl")?;

    for a in &attempts {
        let conv = messages(a);
        let turn_models: &[String] = conv.as_ref().map(|c| c.models.as_slice()).unwrap_or(&[]);
        let worker_excluded = opts.worker_excluded(a, turn_models);
        let prompt_excluded = opts.prompt_excluded(a);
        let Some(review) = latest(a) else {
            counts.skip("not reviewed");
            continue;
        };

        // SFT: clean positives only.
        if is_good(a) {
            if worker_excluded {
                counts.skip("sft: worker model excluded");
            } else if prompt_excluded {
                counts.skip("sft: prompt has excluded text");
            } else {
                match &conv {
                    Ok(c) => {
                        sft.write(&json!({
                            "id": a.id,
                            "task": a.task,
                            "customer": a.customer,
                            "agent": a.agent,
                            "model": a.model,
                            "labeled_by": labeled_by(review),
                            "messages": c.messages,
                            "tools": c.tools,
                        }))?;
                        counts.sft += 1;
                    }
                    Err(why) => counts.skip(&format!("sft: {why}")),
                }
            }
        } else if a.outcome == AttemptOutcome::Succeeded
            && review.verdict == Verdict::Accept
            && a.handoff.is_some()
            && review.claims.is_empty()
        {
            counts.skip("sft: handoff claims not checked");
        }

        // Handoff preference: the worker's handoff against the corrected one.
        if let Some(corrected) = &review.corrected_handoff {
            let corrector = review
                .corrected_by
                .as_ref()
                .and_then(|c| c.model.as_deref());
            match &a.handoff {
                None => counts.skip("dpo_handoff: attempt has no handoff"),
                Some(h) if h.trim() == corrected.trim() => {
                    counts.skip("dpo_handoff: corrected handoff is unchanged")
                }
                Some(_) if worker_excluded => counts.skip("dpo_handoff: worker model excluded"),
                Some(_) if prompt_excluded => counts.skip("dpo_handoff: prompt has excluded text"),
                Some(_) if opts.excluded(corrector) => {
                    counts.skip("dpo_handoff: corrector model excluded")
                }
                Some(h) => {
                    dpo_handoff.write(&json!({
                        "id": a.id,
                        "task": a.task,
                        "customer": a.customer,
                        "model": a.model,
                        "corrected_by": corrector,
                        "labeled_by": labeled_by(review),
                        "prompt": [{ "role": "user", "content": handoff_prompt(a) }],
                        "chosen": [{ "role": "assistant", "content": corrected }],
                        "rejected": [{ "role": "assistant", "content": h }],
                    }))?;
                    counts.dpo_handoff += 1;
                }
            }
        }

        // Claim labels.
        if !review.claims.is_empty() {
            let reviewer = review.agent.as_ref().and_then(|r| r.model.as_deref());
            if worker_excluded {
                counts.skip("claims: worker model excluded");
            } else if opts.excluded(reviewer) {
                counts.skip("claims: reviewer model excluded");
            } else if let Some(h) = &a.handoff {
                for c in &review.claims {
                    claims.write(&json!({
                        "attempt": a.id,
                        "task": a.task,
                        "customer": a.customer,
                        "model": a.model,
                        "labeled_by": reviewer,
                        "handoff": h,
                        "diff": a.diff,
                        "claim": c.claim,
                        "supported": c.supported,
                        "evidence": c.evidence,
                    }))?;
                    counts.claims += 1;
                }
            } else {
                counts.skip("claims: attempt has no handoff");
            }
        }
    }

    // Attempt preference: one good and one bad attempt at the same task,
    // from the same commit, with the same prompt. A pair is written only if
    // the two conversations also start with the same system prompt, user
    // message and tools, so chosen and rejected answer the same input.
    let mut by_input: BTreeMap<(&str, &str, &str), Vec<&TrainingAttempt>> = BTreeMap::new();
    for a in &attempts {
        by_input
            .entry((&a.task, &a.base_commit, &a.prompt_sha256))
            .or_default()
            .push(a);
    }
    for group in by_input.values() {
        // Converted, and nothing by an excluded model in it.
        let usable = |a: &TrainingAttempt| -> Option<PiConversation> {
            let c = messages(a).ok()?;
            (!opts.worker_excluded(a, &c.models) && !opts.prompt_excluded(a)).then_some(c)
        };
        let good: Vec<_> = group
            .iter()
            .filter(|a| is_good(a))
            .filter_map(|a| usable(a).map(|m| (*a, m)))
            .collect();
        let bad: Vec<_> = group
            .iter()
            .filter(|a| is_bad(a))
            .filter_map(|a| usable(a).map(|m| (*a, m)))
            .collect();
        let mut pairs = 0;
        'outer: for (g, gm) in &good {
            for (b, bm) in &bad {
                let (prompt, chosen) = split_prompt(gm.messages.clone());
                let (rejected_prompt, rejected) = split_prompt(bm.messages.clone());
                if prompt != rejected_prompt || gm.tools != bm.tools {
                    counts.skip("dpo_attempts: same prompt, different system prompt or tools");
                    continue;
                }
                dpo_attempts.write(&json!({
                    "task": g.task,
                    "customer": g.customer,
                    "chosen_attempt": g.id,
                    "rejected_attempt": b.id,
                    "chosen_model": g.model,
                    "rejected_model": b.model,
                    "labeled_by": [latest(g).map(labeled_by), latest(b).map(labeled_by)],
                    "prompt": prompt,
                    "tools": gm.tools,
                    "chosen": chosen,
                    "rejected": rejected,
                }))?;
                counts.dpo_attempts += 1;
                pairs += 1;
                if pairs >= MAX_PAIRS_PER_PROMPT {
                    break 'outer;
                }
            }
        }
    }

    for o in [&mut sft, &mut dpo_attempts, &mut dpo_handoff, &mut claims] {
        o.file.flush()?;
    }
    let manifest = json!({
        "generated_at": ts::fmt(ts::now()),
        "exclude_models": opts.exclude_models,
        "counts": counts,
    });
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest)? + "\n",
    )?;
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob_match("claude-*", "claude-opus-5-5"));
        assert!(glob_match("CLAUDE-*", "claude-opus-5-5"));
        assert!(glob_match("*opus*", "claude-opus-5-5"));
        assert!(glob_match("gpt-5.5", "gpt-5.5"));
        assert!(!glob_match("gpt-5.5", "gpt-5.5-codex"));
        assert!(!glob_match("claude-*", "Qwen3.5-9B"));
        assert!(glob_match("*", ""));
        assert!(!glob_match("a*b", "ac"));
    }

    #[test]
    fn pi_session_to_messages() {
        let session = [
            r#"{"type":"session","version":3,"id":"s"}"#,
            r#"{"type":"model_change","id":"m","parentId":null}"#,
            r#"{"type":"message","id":"1","parentId":"m","message":{"role":"system","content":"","sections":{"preamble":"You are pi.","tools":"- bash"},"toolsAdded":[{"name":"bash","description":"Run a command","parameters":{"type":"object"}}]}}"#,
            r#"{"type":"message","id":"2","parentId":"1","message":{"role":"user","content":[{"type":"text","text":"Do it."}]}}"#,
            r#"{"type":"message","id":"3","parentId":"2","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hmm"},{"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"ls"}}]}}"#,
            // An abandoned branch: not on the path from the last message.
            r#"{"type":"message","id":"x","parentId":"2","message":{"role":"assistant","content":[{"type":"text","text":"abandoned"}]}}"#,
            r#"{"type":"message","id":"4","parentId":"3","message":{"role":"toolResult","toolCallId":"c1","toolName":"bash","content":[{"type":"text","text":"a.txt\n"}]}}"#,
            r#"{"type":"message","id":"5","parentId":"4","message":{"role":"assistant","content":[{"type":"text","text":"Done."}]}}"#,
        ]
        .join("\n");
        let c = pi_messages(&session).unwrap();
        assert_eq!(
            c.tools,
            [json!({"type": "function", "function": {
                "name": "bash", "description": "Run a command", "parameters": {"type": "object"}}})]
        );
        let m = c.messages;
        let roles: Vec<&str> = m.iter().map(|x| x["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["system", "user", "assistant", "tool", "assistant"]);
        assert_eq!(m[0]["content"], "You are pi.\n\n- bash");
        assert_eq!(m[1]["content"], "Do it.");
        assert_eq!(m[2]["reasoning_content"], "hmm");
        assert_eq!(m[2]["tool_calls"][0]["function"]["name"], "bash");
        assert_eq!(
            m[2]["tool_calls"][0]["function"]["arguments"],
            r#"{"command":"ls"}"#
        );
        assert_eq!(m[3]["tool_call_id"], "c1");
        assert_eq!(m[3]["content"], "a.txt\n");
        assert_eq!(m[4]["content"], "Done.");
        assert!(!m.iter().any(|x| x["content"] == "abandoned"));
    }

    #[test]
    fn pi_sessions_this_cannot_reproduce_are_refused() {
        let base = [
            r#"{"type":"message","id":"1","parentId":null,"message":{"role":"user","content":"go"}}"#,
            r#"{"type":"message","id":"2","parentId":"1","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]}}"#,
        ];
        assert!(pi_messages(&base.join("\n")).is_ok());
        // A compaction on the path changes what the model saw.
        let compacted = [
            base[0],
            r#"{"type":"compaction","id":"c","parentId":"1","summary":"s","firstKeptEntryId":"1"}"#,
            r#"{"type":"message","id":"2","parentId":"c","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]}}"#,
        ];
        assert!(pi_messages(&compacted.join("\n")).is_err());
        // An assistant turn that errored is not a training target.
        let errored = [
            base[0],
            r#"{"type":"message","id":"2","parentId":"1","message":{"role":"assistant","stopReason":"error","content":[]}}"#,
        ];
        assert!(pi_messages(&errored.join("\n")).is_err());

        let refused = |lines: &[&str], why: &str| {
            let e = pi_messages(&lines.join("\n")).unwrap_err().to_string();
            assert!(e.contains(why), "expected {why:?}, got {e:?}");
        };
        // Cut off at the length limit.
        refused(
            &[
                base[0],
                r#"{"type":"message","id":"2","parentId":"1","message":{"role":"assistant","stopReason":"length","content":[]}}"#,
            ],
            "\"length\"",
        );
        // A later system message is a patch to the first, not a prompt.
        refused(
            &[
                base[0],
                r#"{"type":"message","id":"s2","parentId":"1","message":{"role":"system","content":"C"}}"#,
                r#"{"type":"message","id":"2","parentId":"s2","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]}}"#,
            ],
            "system message after",
        );
        refused(
            &[
                r#"{"type":"message","id":"0","parentId":null,"message":{"role":"system","content":"S","toolsRemoved":["bash"]}}"#,
                r#"{"type":"message","id":"1","parentId":"0","message":{"role":"user","content":"go"}}"#,
            ],
            "removes tools",
        );
        // A role this does not model.
        refused(
            &[
                base[0],
                r#"{"type":"message","id":"b","parentId":"1","message":{"role":"bashExecution","command":"ls"}}"#,
                r#"{"type":"message","id":"2","parentId":"b","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]}}"#,
            ],
            "bashExecution",
        );
        // A parent that is not in the file would drop the start.
        refused(
            &[
                r#"{"type":"message","id":"2","parentId":"gone","message":{"role":"assistant","content":[{"type":"text","text":"x"}]}}"#,
            ],
            "names no entry",
        );
        // Two runs in one directory.
        refused(
            &[
                r#"{"type":"session","id":"a"}"#,
                base[0],
                base[1],
                r#"{"type":"session","id":"b"}"#,
                r#"{"type":"message","id":"3","parentId":null,"message":{"role":"user","content":"again"}}"#,
            ],
            "more than one session",
        );
        refused(
            &[
                base[0],
                r#"{"type":"message","id":"3","parentId":null,"message":{"role":"user","content":"again"}}"#,
            ],
            "more than one session",
        );
        // No prompt.
        refused(
            &[
                r#"{"type":"message","id":"2","parentId":null,"message":{"role":"assistant","content":[{"type":"text","text":"x"}]}}"#,
            ],
            "no user message",
        );
    }
}
