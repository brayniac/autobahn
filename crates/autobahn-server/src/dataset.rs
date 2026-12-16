//! `autobahn-server training-export`: write reviewed attempts out as
//! fine-tuning data.
//!
//! Only projects opted in to training are read (see `training_attempts`).
//! Each file is JSON Lines:
//!
//! - `sft.jsonl`: trajectories of accepted attempts whose reviews marked no
//!   claim unsupported, as chat messages.
//! - `dpo_attempts.jsonl`: an accepted and a rejected attempt with the same
//!   prompt. `prompt` is the shared messages up to the task, `chosen` and
//!   `rejected` the rest.
//! - `groups.jsonl`: one record per attempt group with a selection, in any
//!   state: the group's prompt, the selection, and every attempt with its
//!   conversation and diff (docs/design.md, "Attempt groups", section 7).
//!   Attempts of a group are left out of the pass above, which pairs by
//!   task, base and prompt and would pair replaced and failed attempts.
//!   Their pairs come from the selection instead, and are written to
//!   `dpo_attempts.jsonl` with a `group` field. The chosen side of a pair
//!   must also pass `is_good`.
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
//!
//! `map_labels` renames the worker's model label (`model`, `chosen_model`,
//! `rejected_model`): a label the mapping names is written as its mapped
//! value, so a renamed model exports under its current name with no code
//! change (see [`label_map`]). Renames are applied once, not chained, and
//! only to the output: exclusion globs and the mismatch check use the stored
//! names.
//!
//! SFT records carry `served_models` (the distinct `responseModel` values the
//! trajectory reported, verbatim) and `model_mismatch`, set when any served
//! model differs from the requested one (docs/inference-gateway.md, A3). DPO
//! attempt pairs carry the same per side, as `chosen_served_models`,
//! `rejected_served_models`, `chosen_model_mismatch` and
//! `rejected_model_mismatch`. Flagged attempts are kept.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

use crate::model::{AttemptOutcome, Review, Selection, Verdict, ts};
use crate::service::{Service, TrainingAttempt, TrainingGroup, unsupported};

pub use autobahn_types::{CLAUDE_STREAM, PI_SESSION};
/// Preference pairs written per prompt, at most.
const MAX_PAIRS_PER_PROMPT: usize = 4;

pub struct Options {
    /// Model name globs (`*` matches any run of characters) whose output
    /// must not appear in the dataset.
    pub exclude_models: Vec<String>,
    /// Apply the exclusion to prompt text too. Off keeps records whose
    /// prompt (but no completion) contains an excluded model's text.
    pub check_prompts: bool,
    /// Label renames applied to the exported model labels: a model name
    /// the mapping names is written as its mapped value, everywhere a
    /// record names the attempt's model. Empty keeps the stored names.
    pub map_labels: BTreeMap<String, String>,
}

#[derive(Default, serde::Serialize)]
pub struct Counts {
    pub attempts: usize,
    pub sft: usize,
    pub dpo_attempts: usize,
    /// Preference pairs from groups' selections, counted in `dpo_attempts`
    /// too.
    pub dpo_group_pairs: usize,
    /// Records written to `groups.jsonl`.
    pub groups: usize,
    pub dpo_handoff: usize,
    pub claims: usize,
    /// SFT records whose `model_mismatch` is set: a served model differed
    /// from the requested one.
    pub model_mismatch: usize,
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
    /// one, one named on an assistant turn, or a served one) is excluded.
    fn worker_excluded(&self, a: &TrainingAttempt, turn_models: &[String]) -> bool {
        self.excluded(a.model.as_deref())
            || turn_models.iter().any(|m| self.excluded(Some(m)))
            || a.served_models
                .iter()
                .flatten()
                .any(|m| self.excluded(Some(m)))
    }

    /// The attempt's model as the export labels it: the mapping's value for
    /// it when the mapping names it, the stored name itself otherwise.
    fn map_model(&self, model: Option<&str>) -> Option<String> {
        model.map(|m| {
            self.map_labels
                .get(m)
                .cloned()
                .unwrap_or_else(|| m.to_string())
        })
    }
}

/// Where `training-export` reads the label mapping when neither
/// `--label-map-file` nor `AUTOBAHN_LABEL_MAP` names a file. The directory
/// also holds the server's `server.env`.
pub const DEFAULT_LABEL_MAP: &str = "/etc/autobahn/label-map";

/// One `OLD=NEW` rename. Only the first `=` separates; both sides are
/// trimmed and must not be empty.
fn parse_rename(entry: &str) -> Option<(String, String)> {
    let (old, new) = entry.split_once('=')?;
    let (old, new) = (old.trim(), new.trim());
    (!old.is_empty() && !new.is_empty()).then(|| (old.to_string(), new.to_string()))
}

/// The label mapping: the entries of the mapping file, then the `--map-label`
/// values, which replace a file entry for the same label. The file holds one
/// `OLD=NEW` per line; blank lines and lines starting with `#` are skipped.
///
/// `file` is the file the operator named, and it must be readable. With
/// none named, [`DEFAULT_LABEL_MAP`] is read if it exists. A malformed entry
/// is an error, so a typo does not pass as no rename.
pub fn label_map(file: Option<&Path>, flags: &[String]) -> Result<BTreeMap<String, String>> {
    let path = file.unwrap_or(Path::new(DEFAULT_LABEL_MAP));
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if file.is_none() && e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(e).with_context(|| format!("reading label map {}", path.display()));
        }
    };
    let mut map = BTreeMap::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (old, new) = parse_rename(line).with_context(|| {
            format!(
                "{} line {}: expected OLD=NEW, got {line:?}",
                path.display(),
                n + 1
            )
        })?;
        map.insert(old, new);
    }
    for v in flags {
        let (old, new) =
            parse_rename(v).with_context(|| format!("--map-label expects OLD=NEW, got {v:?}"))?;
        map.insert(old, new);
    }
    Ok(map)
}

/// The review that decides an attempt's label: its newest.
fn latest(a: &TrainingAttempt) -> Option<&Review> {
    a.reviews.last()
}

/// Whether the attempt's trajectory reported a model other than the one it
/// asked for. The requested model is compared without its `<provider>/`
/// prefix; served models are stored as the endpoint returned them. Unknown
/// on either side (no served models recorded, or no requested model) is not
/// a mismatch: there is nothing to compare.
fn mismatched(a: &TrainingAttempt) -> bool {
    let Some(served) = a.served_models.as_ref().filter(|s| !s.is_empty()) else {
        return false;
    };
    let Some(requested) = a
        .model
        .as_deref()
        .map(autobahn_types::served::bare_model_id)
    else {
        return false;
    };
    served.iter().any(|m| m != requested)
}

/// The reviewer's prompt template, as `{name, version}`.
fn labeler_template(r: &Review) -> Value {
    json!({ "name": r.prompt_template, "version": r.prompt_template_version })
}

/// The worker's prompt template, as `{name, version}`.
fn worker_template(a: &TrainingAttempt) -> Value {
    json!({ "name": a.prompt_template, "version": a.prompt_template_version })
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

/// Text parts of a pi or Claude content value: a string, or an array of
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

/// A trajectory as chat messages, and the models named on its assistant
/// turns.
#[derive(Debug)]
pub struct Conversation {
    pub messages: Vec<Value>,
    /// The tools the model was offered, as OpenAI-style function
    /// definitions: from pi's system message's `toolsAdded`, or, for
    /// Claude Code, the names in the `init` line, without descriptions or
    /// parameters.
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
pub fn pi_messages(session: &str) -> Result<Conversation> {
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
            // `responseModel` is the model that served the turn, when it
            // is not the one requested.
            for model in [&m["model"], &m["responseModel"]] {
                if let Some(model) = model.as_str()
                    && !models.iter().any(|x| x == model)
                {
                    models.push(model.to_string());
                }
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
    Ok(Conversation {
        messages: out,
        tools,
        models,
    })
}

/// Convert a Claude Code stream (`--output-format stream-json --verbose`,
/// JSON Lines) to OpenAI-style chat messages. The stream does not repeat
/// the prompt, so `prompt` is the first message, as `user`, without the
/// context Claude Code adds to that turn; there is no system message, since
/// the stream does not carry Claude Code's system prompt.
///
/// Claude Code writes each content block of an API message on its own
/// line and a tool's result as soon as the tool finishes, so the lines of
/// one message (same `message.id`) can be interleaved with results. They
/// become one assistant turn, with `tool_use` blocks as `tool_calls`,
/// followed by its `tool` messages. Lines with a `parent_tool_use_id`
/// belong to a subagent and are left out, since the model saw only the
/// subagent's result, but their models are collected so the model
/// exclusion covers the result. Thinking blocks in these streams carry
/// only a signature, so no `reasoning_content` is written, and a turn with
/// nothing else is left out. A `tool_reference` block (what ToolSearch
/// returns for a tool it loads) becomes the text `Loaded tool <name>`, a
/// stand-in written here: the API gave the model the tool's definition,
/// which the stream does not carry. The skill text Claude Code adds as a
/// user line after a `Skill` tool's result becomes a `user` message after
/// the turn's `tool` messages; the API received it in the same user message
/// as the results.
///
/// Refused because the messages would differ from what the model saw:
/// - a compaction boundary;
/// - more than one `init` line (a second run, or a turn started by a
///   background task);
/// - a backgrounded task, whose completion Claude Code reports to the model
///   in text the stream does not carry;
/// - a tool result with a block other than text or `tool_reference`, such
///   as an image;
/// - a `tool` message that does not answer a call of the assistant turn
///   before it, or answers one twice.
///
/// Refused because the stream is not a usable example:
/// - a tool call with no answer;
/// - user text after the prompt other than a skill's text; in `-p` mode it
///   is text Claude Code injected, as after an output token limit;
/// - no `result` line, or a result that is an error.
pub fn claude_messages(stream: &str, prompt: &str) -> Result<Conversation> {
    let mut out = vec![json!({ "role": "user", "content": prompt })];
    let mut tools: Vec<Value> = Vec::new();
    let mut models: Vec<String> = Vec::new();
    let mut tool_names: BTreeMap<String, String> = BTreeMap::new();
    let mut inits = 0;
    let mut result: Option<Value> = None;
    // The assistant turn being built, its API message id, and the tool
    // results that follow it.
    let mut turn: Option<(String, Map<String, Value>)> = None;
    let mut results: Vec<Value> = Vec::new();
    // Skill text, emitted after the turn's results.
    let mut skill_texts: Vec<Value> = Vec::new();
    // The tool whose result came last, for the skill text that follows a
    // Skill call.
    let mut last_result: Option<String> = None;
    let flush = |turn: &mut Option<(String, Map<String, Value>)>,
                 results: &mut Vec<Value>,
                 skill_texts: &mut Vec<Value>,
                 out: &mut Vec<Value>| {
        if let Some((_, msg)) = turn.take() {
            let empty = msg["content"].as_str().is_none_or(str::is_empty)
                && !msg.contains_key("tool_calls");
            if !empty {
                out.push(Value::Object(msg));
            }
        }
        out.append(results);
        out.append(skill_texts);
    };
    let mut add_model = |m: &Value| {
        if let Some(model) = m["model"].as_str()
            && !models.iter().any(|x| x == model)
        {
            models.push(model.to_string());
        }
    };
    for (n, line) in stream.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let v: Value =
            serde_json::from_str(line).with_context(|| format!("trajectory line {}", n + 1))?;
        if !v["parent_tool_use_id"].is_null() {
            if v["type"] == "assistant" {
                add_model(&v["message"]);
            }
            continue;
        }
        match (v["type"].as_str(), v["subtype"].as_str()) {
            (Some("system"), Some("init")) => {
                inits += 1;
                if inits > 1 {
                    anyhow::bail!("trajectory has more than one init line");
                }
                for t in v["tools"].as_array().into_iter().flatten() {
                    if let Some(name) = t.as_str() {
                        tools.push(json!({ "type": "function", "function": { "name": name } }));
                    }
                }
            }
            (Some("system"), Some("compact_boundary")) => {
                anyhow::bail!("the conversation was compacted");
            }
            (Some("system"), Some("task_started")) if v["is_backgrounded"] == true => {
                anyhow::bail!("a task ran in the background");
            }
            (Some("assistant"), _) => {
                let m = &v["message"];
                add_model(m);
                last_result = None;
                let id = m["id"].as_str().unwrap_or("").to_string();
                if turn.as_ref().is_none_or(|(t, _)| *t != id || id.is_empty()) {
                    flush(&mut turn, &mut results, &mut skill_texts, &mut out);
                    let mut msg = Map::new();
                    msg.insert("role".into(), json!("assistant"));
                    msg.insert("content".into(), json!(""));
                    turn = Some((id, msg));
                }
                let msg = &mut turn.as_mut().expect("set above").1;
                for b in m["content"].as_array().into_iter().flatten() {
                    match b["type"].as_str() {
                        Some("text") => {
                            let mut text = msg["content"].as_str().unwrap_or("").to_string();
                            text.push_str(b["text"].as_str().unwrap_or(""));
                            msg.insert("content".into(), json!(text));
                        }
                        Some("tool_use") => {
                            let id = b["id"].as_str().unwrap_or("").to_string();
                            let name = b["name"].as_str().unwrap_or("").to_string();
                            tool_names.insert(id.clone(), name.clone());
                            let call = json!({
                                "id": id,
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": serde_json::to_string(&b["input"]).unwrap_or_default(),
                                }
                            });
                            msg.entry("tool_calls")
                                .or_insert_with(|| json!([]))
                                .as_array_mut()
                                .expect("an array")
                                .push(call);
                        }
                        _ => {}
                    }
                }
            }
            (Some("user"), _) => {
                let Some(blocks) = v["message"]["content"].as_array() else {
                    anyhow::bail!("user content after the prompt");
                };
                let skill_text = v["isSynthetic"] == true
                    && last_result.as_deref() == Some("Skill")
                    && !blocks.is_empty()
                    && blocks.iter().all(|b| b["type"] == "text");
                if skill_text {
                    // Claude Code runs a Skill call as soon as its block is
                    // written, so its text can come before the message's
                    // next block: hold it until the turn ends.
                    skill_texts.push(
                        json!({ "role": "user", "content": pi_text(&v["message"]["content"]) }),
                    );
                    last_result = None;
                    continue;
                }
                for b in blocks {
                    if b["type"] != "tool_result" {
                        anyhow::bail!("user content after the prompt");
                    }
                    let content = match &b["content"] {
                        Value::Array(parts) => {
                            let mut text = String::new();
                            let mut after_ref = false;
                            for part in parts {
                                match part["type"].as_str() {
                                    Some("text") => {
                                        if after_ref {
                                            text.push('\n');
                                        }
                                        text.push_str(part["text"].as_str().unwrap_or(""));
                                        after_ref = false;
                                    }
                                    Some("tool_reference") => {
                                        if !text.is_empty() {
                                            text.push('\n');
                                        }
                                        text.push_str("Loaded tool ");
                                        text.push_str(part["tool_name"].as_str().unwrap_or(""));
                                        after_ref = true;
                                    }
                                    _ => anyhow::bail!(
                                        "a tool result with a block other than text or tool_reference"
                                    ),
                                }
                            }
                            text
                        }
                        c => pi_text(c),
                    };
                    let id = b["tool_use_id"].as_str().unwrap_or("");
                    let name = tool_names.get(id).cloned().unwrap_or_default();
                    last_result = Some(name.clone());
                    results.push(json!({
                        "role": "tool",
                        "tool_call_id": id,
                        "name": name,
                        "content": content,
                    }));
                }
            }
            (Some("result"), _) => result = Some(v),
            _ => {}
        }
    }
    flush(&mut turn, &mut results, &mut skill_texts, &mut out);
    // Each tool message answers a call of the assistant turn before it,
    // once, and each call is answered.
    let mut open: Vec<&str> = Vec::new();
    for m in &out {
        if m["role"] != "tool" && !open.is_empty() {
            anyhow::bail!("a tool call with no result");
        }
        match m["role"].as_str() {
            Some("assistant") => {
                open = m["tool_calls"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c["id"].as_str())
                    .collect();
            }
            Some("tool") => {
                let id = m["tool_call_id"].as_str().unwrap_or("");
                let Some(i) = open.iter().position(|c| *c == id) else {
                    anyhow::bail!("a tool result that answers no call of the turn before it");
                };
                open.remove(i);
            }
            _ => {}
        }
    }
    if !open.is_empty() {
        anyhow::bail!("a tool call with no result");
    }
    let Some(r) = result else {
        anyhow::bail!("trajectory has no result line");
    };
    if r["is_error"] == true || r["subtype"] != "success" {
        anyhow::bail!("the run ended with {}", r["subtype"]);
    }
    Ok(Conversation {
        messages: out,
        tools,
        models,
    })
}

/// The attempt's trajectory as chat messages, or why it has none.
fn messages(a: &TrainingAttempt) -> std::result::Result<Conversation, &'static str> {
    let Some(t) = &a.trajectory else {
        return Err("no trajectory");
    };
    let conv = match a.trajectory_format.as_deref() {
        Some(PI_SESSION) => pi_messages(t),
        Some(CLAUDE_STREAM) => claude_messages(t, &a.prompt),
        _ => return Err("trajectory format not supported"),
    };
    match conv {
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

/// A preference pair record: `g` chosen, `b` rejected, with their
/// conversations. None when the two do not start with the same system
/// prompt, user message and tools.
fn pair_record(
    opts: &Options,
    g: &TrainingAttempt,
    gm: &Conversation,
    b: &TrainingAttempt,
    bm: &Conversation,
    group: Option<&str>,
) -> Option<Value> {
    let (prompt, chosen) = split_prompt(gm.messages.clone());
    let (rejected_prompt, rejected) = split_prompt(bm.messages.clone());
    if prompt != rejected_prompt || gm.tools != bm.tools {
        return None;
    }
    let mut v = json!({
        "task": g.task,
        "customer": g.customer,
        "chosen_attempt": g.id,
        "rejected_attempt": b.id,
        "chosen_model": opts.map_model(g.model.as_deref()),
        "rejected_model": opts.map_model(b.model.as_deref()),
        "chosen_served_models": g.served_models,
        "rejected_served_models": b.served_models,
        "chosen_model_mismatch": mismatched(g),
        "rejected_model_mismatch": mismatched(b),
        "labeled_by": [latest(g).map(labeled_by), latest(b).map(labeled_by)],
        "chosen_prompt_template": worker_template(g),
        "rejected_prompt_template": worker_template(b),
        "labeler_prompt_templates": [
            latest(g).map(labeler_template),
            latest(b).map(labeler_template),
        ],
        "prompt": prompt,
        "tools": gm.tools,
        "chosen": chosen,
        "rejected": rejected,
    });
    if let Some(id) = group {
        v["group"] = json!(id);
    }
    Some(v)
}

/// The system message of a conversation: its first, if that is one.
fn system_of(c: &Conversation) -> Value {
    c.messages
        .first()
        .filter(|m| m["role"] == "system")
        .map_or(Value::Null, |m| m["content"].clone())
}

/// The attempt's place in a selection's ranking, from 0.
fn tier_of(ranking: &[Vec<String>], id: &str) -> Option<usize> {
    ranking.iter().position(|t| t.iter().any(|a| a == id))
}

/// One `groups.jsonl` record, and the group's preference pairs.
fn write_group(
    g: &TrainingGroup,
    sel: &Selection,
    members: &[&TrainingAttempt],
    opts: &Options,
    groups: &mut Out,
    dpo_attempts: &mut Out,
    counts: &mut Counts,
) -> Result<()> {
    let convs: Vec<std::result::Result<Conversation, &'static str>> =
        members.iter().map(|a| messages(a)).collect();
    // Converted, and nothing by an excluded model in it.
    let excluded: Vec<bool> = members
        .iter()
        .zip(&convs)
        .map(|(a, c)| {
            let turn_models: &[String] = c.as_ref().map(|c| c.models.as_slice()).unwrap_or(&[]);
            opts.worker_excluded(a, turn_models) || opts.prompt_excluded(a)
        })
        .collect();
    let first = members.first();
    // The group's prompt is every member's prompt; one that holds text by an
    // excluded model withholds it from the record.
    let prompt_withheld = members.iter().any(|a| opts.prompt_excluded(a));
    let attempts: Vec<Value> = members
        .iter()
        .zip(&convs)
        .zip(&excluded)
        .map(|((a, conv), excluded)| {
            let link = a.group.as_ref();
            let r = latest(a);
            let mut v = json!({
                "attempt": a.id,
                "job": link.and_then(|l| l.job.as_ref()),
                "worker": link.and_then(|l| l.worker.as_ref()),
                "slot": link.and_then(|l| l.slot),
                "started_at": link.and_then(|l| l.started_at.as_ref()),
                "sibling_refs": link.and_then(|l| l.sibling_refs.as_ref()),
                "default_branch_commit": link.and_then(|l| l.default_branch_commit.as_ref()),
                "agent": a.agent,
                "model": opts.map_model(a.model.as_deref()),
                "served_models": a.served_models,
                "model_mismatch": mismatched(a),
                "outcome": a.outcome,
                "error": link.and_then(|l| l.error.as_ref()),
                "replaced_by": link.and_then(|l| l.replaced_by.as_ref()),
                "commit": link.and_then(|l| l.commit.as_ref()),
                "branch": link.and_then(|l| l.branch.as_ref()),
                "verdict": r.map(|r| r.verdict),
                "unsupported_claims": r.map_or(0, |r| unsupported(r).count()),
                "chosen": sel.chosen.as_deref() == Some(a.id.as_str()),
                "tier": tier_of(&sel.ranking, &a.id),
                "excluded": excluded,
                "trajectory_format": a.trajectory_format,
                "prompt_template": worker_template(a),
                "system": Value::Null,
                "tools": Value::Null,
                "messages": Value::Null,
                "conversion_skipped": Value::Null,
                "diff": Value::Null,
            });
            if !excluded {
                match conv {
                    Ok(c) => {
                        v["system"] = system_of(c);
                        v["tools"] = json!(c.tools);
                        v["messages"] = json!(c.messages);
                    }
                    Err(why) => v["conversion_skipped"] = json!(why),
                }
                v["diff"] = json!(a.diff);
            }
            v
        })
        .collect();
    groups.write(&json!({
        "group": g.id,
        "project": g.project,
        "task": g.task,
        "state": g.state.as_str(),
        "base": { "repo": g.repo, "commit": g.base_commit },
        "prompt": if prompt_withheld { None } else { first.map(|a| &a.prompt) },
        "prompt_sha256": g.prompt_sha256,
        "prompt_template": first.map(|a| worker_template(a)),
        "selection": {
            "chosen": sel.chosen,
            "ranking": sel.ranking,
            "reason": sel.reason,
            "selected_by": { "agent": sel.agent, "model": sel.model },
        },
        "attempts": attempts,
    }))?;
    counts.groups += 1;

    // Pairs: the chosen side is good and ranked; the rejected side is in a
    // lower tier, or rejected after succeeding without being replaced. Ties,
    // replaced attempts and failed attempts form none.
    let usable = |i: usize| !excluded[i] && convs[i].is_ok();
    let mut pairs = 0;
    // Highest tier first, so the cap keeps the pairs that matter most;
    // unranked attempts last, in slot order.
    let mut order: Vec<usize> = (0..members.len()).collect();
    order.sort_by_key(|&i| tier_of(&sel.ranking, &members[i].id).unwrap_or(usize::MAX));
    'outer: for &i in &order {
        let g_ = members[i];
        let Some(ti) = tier_of(&sel.ranking, &g_.id) else {
            continue;
        };
        if !is_good(g_) || !usable(i) {
            continue;
        }
        for &j in &order {
            let b_ = members[j];
            if i == j || !usable(j) {
                continue;
            }
            let lower = tier_of(&sel.ranking, &b_.id).is_some_and(|tj| tj > ti);
            let replaced = b_
                .group
                .as_ref()
                .is_some_and(|l| l.slot_state.as_deref() == Some("replaced"));
            let rejected = tier_of(&sel.ranking, &b_.id).is_none()
                && is_bad(b_)
                && b_.outcome == AttemptOutcome::Succeeded
                && !replaced;
            if !lower && !rejected {
                continue;
            }
            let (Ok(gc), Ok(bc)) = (&convs[i], &convs[j]) else {
                continue;
            };
            let Some(rec) = pair_record(opts, g_, gc, b_, bc, Some(&g.id)) else {
                counts.skip("dpo_attempts: same prompt, different system prompt or tools");
                continue;
            };
            dpo_attempts.write(&rec)?;
            counts.dpo_attempts += 1;
            counts.dpo_group_pairs += 1;
            pairs += 1;
            if pairs >= MAX_PAIRS_PER_PROMPT {
                break 'outer;
            }
        }
    }
    Ok(())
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
    let mut groups = Out::create(dir, "groups.jsonl")?;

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
                        let mismatch = mismatched(a);
                        if mismatch {
                            counts.model_mismatch += 1;
                        }
                        sft.write(&json!({
                            "id": a.id,
                            "task": a.task,
                            "customer": a.customer,
                            "agent": a.agent,
                            "model": opts.map_model(a.model.as_deref()),
                            "served_models": a.served_models,
                            "model_mismatch": mismatch,
                            "labeled_by": labeled_by(review),
                            "prompt_template": worker_template(a),
                            "labeler_prompt_template": labeler_template(review),
                            "messages": c.messages,
                            "tools": c.tools,
                        }))?;
                        counts.sft += 1;
                    }
                    Err(why) => counts.skip(&format!("sft: {why}")),
                }
            }
        } else if review.verdict == Verdict::Reject {
            counts.skip("sft: rejected");
        } else if a.outcome != AttemptOutcome::Succeeded {
            counts.skip("sft: the attempt did not succeed");
        } else if a.handoff.is_some() && review.claims.is_empty() {
            counts.skip("sft: handoff claims not checked");
        } else {
            // Accepted and succeeded with checked claims, so it is out only
            // for an unsupported one.
            counts.skip("sft: a handoff claim is unsupported");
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
                        "model": opts.map_model(a.model.as_deref()),
                        "corrected_by": corrector,
                        "labeled_by": labeled_by(review),
                        "prompt_template": worker_template(a),
                        "labeler_prompt_template": labeler_template(review),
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
                        "model": opts.map_model(a.model.as_deref()),
                        "labeled_by": reviewer,
                        "prompt_template": worker_template(a),
                        "labeler_prompt_template": labeler_template(review),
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
    for a in attempts.iter().filter(|a| a.group.is_none()) {
        by_input
            .entry((&a.task, &a.base_commit, &a.prompt_sha256))
            .or_default()
            .push(a);
    }
    for group in by_input.values() {
        // Converted, and nothing by an excluded model in it.
        let usable = |a: &TrainingAttempt| -> Option<Conversation> {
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
                let Some(rec) = pair_record(opts, g, gm, b, bm, None) else {
                    counts.skip("dpo_attempts: same prompt, different system prompt or tools");
                    continue;
                };
                dpo_attempts.write(&rec)?;
                counts.dpo_attempts += 1;
                pairs += 1;
                if pairs >= MAX_PAIRS_PER_PROMPT {
                    break 'outer;
                }
            }
        }
    }

    // Groups: every group with a selection, whatever its state.
    for g in svc.training_groups().await? {
        let Some(sel) = &g.selection else {
            counts.skip("groups: no selection");
            continue;
        };
        let mut members: Vec<&TrainingAttempt> = attempts
            .iter()
            .filter(|a| a.group.as_ref().is_some_and(|l| l.group == g.id))
            .collect();
        if members.is_empty() {
            // Run while the project was opted out: no prompt was stored.
            counts.skip("groups: no stored attempts");
            continue;
        }
        members.sort_by_key(|a| a.group.as_ref().and_then(|l| l.slot).unwrap_or(i64::MAX));
        write_group(
            &g,
            sel,
            &members,
            opts,
            &mut groups,
            &mut dpo_attempts,
            &mut counts,
        )?;
    }

    for o in [
        &mut sft,
        &mut dpo_attempts,
        &mut dpo_handoff,
        &mut claims,
        &mut groups,
    ] {
        o.file.flush()?;
    }
    let manifest = json!({
        "generated_at": ts::fmt(svc.clock().now()),
        "exclude_models": opts.exclude_models,
        "map_labels": opts.map_labels,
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
    fn label_map_reads_the_file_and_the_flags_and_rejects_typos() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("label-map");
        std::fs::write(&file, "# renames\n\n a = b=c \nkept=as-is\n").unwrap();
        let m = label_map(Some(&file), &["a=flag".into(), "d=e".into()]).unwrap();
        let got: Vec<_> = m.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(got, [("a", "flag"), ("d", "e"), ("kept", "as-is")]);
        // Only the first '=' separates.
        assert_eq!(label_map(Some(&file), &[]).unwrap()["a"], "b=c");
        for bad in ["no-equals", "=empty-old", "empty-new="] {
            assert!(label_map(Some(&file), &[bad.into()]).is_err(), "{bad}");
            let other = dir.path().join("bad");
            std::fs::write(&other, bad).unwrap();
            assert!(label_map(Some(&other), &[]).is_err(), "{bad}");
        }
        // A file that was named has to exist.
        assert!(label_map(Some(&dir.path().join("missing")), &[]).is_err());
    }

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

    // The real shape: each block of an API message on its own line, and a
    // tool's result written before the message's next block.
    const CLAUDE_OK: &[&str] = &[
        r#"{"type":"system","subtype":"init","tools":["Bash","Task"]}"#,
        r#"{"type":"assistant","message":{"id":"m1","model":"claude-sonnet-5-5","content":[{"type":"thinking","thinking":"","signature":"x"}]},"parent_tool_use_id":null}"#,
        r#"{"type":"assistant","message":{"id":"m1","model":"claude-sonnet-5-5","content":[{"type":"text","text":"Looking."}]},"parent_tool_use_id":null}"#,
        r#"{"type":"assistant","message":{"id":"m1","model":"claude-sonnet-5-5","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]},"parent_tool_use_id":null}"#,
        r#"{"type":"system","subtype":"task_started","task_id":"x","is_backgrounded":false}"#,
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"a.txt\n"}]},"parent_tool_use_id":null}"#,
        r#"{"type":"assistant","message":{"id":"m1","model":"claude-sonnet-5-5","content":[{"type":"tool_use","id":"t2","name":"Task","input":{"prompt":"look"}}]},"parent_tool_use_id":null}"#,
        r#"{"type":"system","subtype":"thinking_tokens","estimated_tokens":5}"#,
        // A subagent's own turn: not in the main conversation.
        r#"{"type":"assistant","message":{"id":"s1","model":"claude-haiku-5-5","content":[{"type":"text","text":"sub"}]},"parent_tool_use_id":"t2"}"#,
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":[{"type":"text","text":"found"}]}]},"parent_tool_use_id":null}"#,
        // ToolSearch loading a deferred tool.
        r#"{"type":"assistant","message":{"id":"m4","model":"claude-sonnet-5-5","content":[{"type":"tool_use","id":"t3","name":"ToolSearch","input":{"query":"select:mcp__a__b"}}]},"parent_tool_use_id":null}"#,
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t3","content":[{"type":"tool_reference","tool_name":"mcp__a__b"}]}]},"parent_tool_use_id":null}"#,
        // A skill: its text follows the Skill tool's result.
        // In parallel with a Bash call of the same message, whose block
        // comes after the skill text.
        r#"{"type":"assistant","message":{"id":"m5","model":"claude-sonnet-5-5","content":[{"type":"tool_use","id":"t4","name":"Skill","input":{"skill":"rust"}}]},"parent_tool_use_id":null}"#,
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t4","content":"Launching skill: rust"}]},"parent_tool_use_id":null}"#,
        r#"{"type":"user","isSynthetic":true,"message":{"role":"user","content":[{"type":"text","text":"Skill body."}]},"parent_tool_use_id":null}"#,
        r#"{"type":"assistant","message":{"id":"m5","model":"claude-sonnet-5-5","content":[{"type":"tool_use","id":"t5","name":"Bash","input":{"command":"pwd"}}]},"parent_tool_use_id":null}"#,
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t5","content":[{"type":"tool_reference","tool_name":"x"},{"type":"text","text":"/w"}]}]},"parent_tool_use_id":null}"#,
        // A turn that is only thinking is left out.
        r#"{"type":"assistant","message":{"id":"m2","model":"claude-sonnet-5-5","content":[{"type":"thinking","thinking":"","signature":"y"}]},"parent_tool_use_id":null}"#,
        r#"{"type":"assistant","message":{"id":"m3","model":"claude-sonnet-5-5","content":[{"type":"text","text":"Done."}]},"parent_tool_use_id":null}"#,
        r#"{"type":"result","subtype":"success","is_error":false,"result":"Done."}"#,
    ];

    #[test]
    fn claude_stream_to_messages() {
        let c = claude_messages(&CLAUDE_OK.join("\n"), "Do it.").unwrap();
        assert_eq!(
            c.tools,
            [
                json!({"type": "function", "function": {"name": "Bash"}}),
                json!({"type": "function", "function": {"name": "Task"}})
            ]
        );
        assert_eq!(c.models, ["claude-sonnet-5-5", "claude-haiku-5-5"]);
        assert_eq!(
            c.messages,
            [
                json!({"role": "user", "content": "Do it."}),
                json!({"role": "assistant", "content": "Looking.", "tool_calls": [
                    {"id": "t1", "type": "function", "function": {"name": "Bash", "arguments": "{\"command\":\"ls\"}"}},
                    {"id": "t2", "type": "function", "function": {"name": "Task", "arguments": "{\"prompt\":\"look\"}"}}
                ]}),
                json!({"role": "tool", "tool_call_id": "t1", "name": "Bash", "content": "a.txt\n"}),
                json!({"role": "tool", "tool_call_id": "t2", "name": "Task", "content": "found"}),
                json!({"role": "assistant", "content": "", "tool_calls": [
                    {"id": "t3", "type": "function", "function": {"name": "ToolSearch", "arguments": "{\"query\":\"select:mcp__a__b\"}"}}
                ]}),
                json!({"role": "tool", "tool_call_id": "t3", "name": "ToolSearch", "content": "Loaded tool mcp__a__b"}),
                json!({"role": "assistant", "content": "", "tool_calls": [
                    {"id": "t4", "type": "function", "function": {"name": "Skill", "arguments": "{\"skill\":\"rust\"}"}},
                    {"id": "t5", "type": "function", "function": {"name": "Bash", "arguments": "{\"command\":\"pwd\"}"}}
                ]}),
                json!({"role": "tool", "tool_call_id": "t4", "name": "Skill", "content": "Launching skill: rust"}),
                json!({"role": "tool", "tool_call_id": "t5", "name": "Bash", "content": "Loaded tool x\n/w"}),
                json!({"role": "user", "content": "Skill body."}),
                json!({"role": "assistant", "content": "Done."}),
            ]
        );
    }

    #[test]
    fn claude_stream_refusals() {
        let with = |extra: &str| {
            let mut l: Vec<&str> = CLAUDE_OK[..CLAUDE_OK.len() - 1].to_vec();
            l.push(extra);
            l.push(CLAUDE_OK[CLAUDE_OK.len() - 1]);
            l.join("\n")
        };
        let cases = [
            (
                with(r#"{"type":"system","subtype":"compact_boundary"}"#),
                "compacted",
            ),
            (with(CLAUDE_OK[0]), "more than one init"),
            (
                with(
                    r#"{"type":"system","subtype":"task_started","task_id":"b","is_backgrounded":true}"#,
                ),
                "background",
            ),
            (
                // What Claude Code injects after an output token limit.
                with(
                    r#"{"type":"user","isSynthetic":true,"message":{"role":"user","content":[{"type":"text","text":"Output token limit hit. Resume directly"}]},"parent_tool_use_id":null}"#,
                ),
                "user content after the prompt",
            ),
            (
                with(
                    r#"{"type":"user","message":{"role":"user","content":"hello"},"parent_tool_use_id":null}"#,
                ),
                "user content after the prompt",
            ),
            (
                // A result for a call that was never made.
                with(
                    r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"zz","content":"x"}]},"parent_tool_use_id":null}"#,
                ),
                "answers no call",
            ),
            (
                // Synthetic text after a result that is not a Skill's.
                {
                    let mut l = CLAUDE_OK.to_vec();
                    l.insert(
                        6,
                        r#"{"type":"user","isSynthetic":true,"message":{"role":"user","content":[{"type":"text","text":"x"}]},"parent_tool_use_id":null}"#,
                    );
                    l.join("\n")
                },
                "user content after the prompt",
            ),
            (
                // Text after a Skill result that is not synthetic.
                {
                    let i = CLAUDE_OK
                        .iter()
                        .position(|l| l.contains("Skill body"))
                        .unwrap();
                    let mut l = CLAUDE_OK.to_vec();
                    l[i] = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"x"}]},"parent_tool_use_id":null}"#;
                    l.join("\n")
                },
                "user content after the prompt",
            ),
            (
                // Synthetic text after a Skill result and a later assistant
                // line: not the skill's.
                {
                    let i = CLAUDE_OK
                        .iter()
                        .position(|l| l.contains("Skill body"))
                        .unwrap();
                    let mut l = CLAUDE_OK.to_vec();
                    let syn = l.remove(i);
                    l.insert(i + 1, syn);
                    l.join("\n")
                },
                "user content after the prompt",
            ),
            (
                // A call with no result.
                {
                    let i = CLAUDE_OK
                        .iter()
                        .position(|l| l.contains(r#""tool_use_id":"t5""#))
                        .unwrap();
                    let mut l = CLAUDE_OK.to_vec();
                    l.remove(i);
                    l.join("\n")
                },
                "no result",
            ),
            (
                // The last turn's call has no result.
                with(
                    r#"{"type":"assistant","message":{"id":"m9","model":"claude-sonnet-5-5","content":[{"type":"tool_use","id":"t9","name":"Bash","input":{}}]},"parent_tool_use_id":null}"#,
                ),
                "no result",
            ),
            (
                // A result for a call of an earlier turn.
                with(
                    r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t4","content":"again"}]},"parent_tool_use_id":null}"#,
                ),
                "answers no call",
            ),
            (
                // The same result twice.
                {
                    let mut l = CLAUDE_OK.to_vec();
                    l.insert(6, CLAUDE_OK[5]);
                    l.join("\n")
                },
                "answers no call",
            ),
            (
                with(
                    r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"image","source":{}}]}]},"parent_tool_use_id":null}"#,
                ),
                "other than text",
            ),
            (
                CLAUDE_OK[..CLAUDE_OK.len() - 1].join("\n"),
                "no result line",
            ),
            (
                CLAUDE_OK[..CLAUDE_OK.len() - 1].join("\n")
                    + "\n"
                    + r#"{"type":"result","subtype":"error_max_turns","is_error":true}"#,
                "error_max_turns",
            ),
        ];
        for (stream, want) in cases {
            let e = claude_messages(&stream, "p").unwrap_err().to_string();
            assert!(e.contains(want), "{want}: {e}");
        }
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
