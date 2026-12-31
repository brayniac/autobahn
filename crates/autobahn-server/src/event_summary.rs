//! One readable line per recorded event (docs/web-ui-redesign.md, L6), from
//! one function, [`event_summary`], so the pages cannot drift. The task
//! page's History renders it; the data of `/activity` and of the project
//! page's recent events carries it as `summary`.
//!
//! A summary is built from the event's kind and the fields its recorder puts
//! in `data` (`Service::record` and `record_by` callers, and the memory
//! `record` in `service/memories.rs`). A field that is missing or of another
//! type is left out of the line, never shown as JSON. A kind with no summary
//! of its own reads as its name in words. Free text an actor wrote (a note,
//! a reason, a message) is clipped to [`TEXT_CHARS`] and to its first line.

use serde_json::{Map, Value};

/// The most characters of an actor's free text a summary quotes.
pub const TEXT_CHARS: usize = 80;

/// One line saying what an event of `kind` with `data` records.
pub fn event_summary(kind: &str, data: &Value) -> String {
    let d = D(data);
    match kind {
        "task_created" => task_created(d),
        "task_claimed" => {
            let mut s = "claimed".to_string();
            if let Some(m) = d.num("lease_minutes") {
                s.push_str(&format!(" for {m} min"));
            }
            if let Some(f) = d.str("from_state") {
                s.push_str(&format!(", from {f}"));
            }
            if let Some(g) = d.str("group") {
                s.push_str(&format!(", group {g}"));
                if let Some(n) = d.num("slot") {
                    s.push_str(&format!(" slot {n}"));
                }
            }
            s
        }
        "lease_renewed" => match d.num("lease_minutes") {
            Some(m) => format!("lease renewed for {m} min"),
            None => "lease renewed".into(),
        },
        "task_released" => {
            let mut s = match d.str("state") {
                Some(st) => format!("released to {st}"),
                None => "released".into(),
            };
            if let Some(h) = d.str("forced_over") {
                s.push_str(&format!(", over {h}'s lease"));
            }
            s
        }
        "task_completed" => match d.str("state") {
            Some(st) => format!("completed as {st}"),
            None => "completed".into(),
        },
        "task_updated" => task_updated(d),
        "task_accepted" => {
            let mut s = "accepted".to_string();
            if let Some(by) = d.str("proposed_by") {
                s.push_str(&format!(" (proposed by {by})"));
            }
            if let Some(to) = d.get("state").and_then(|v| D(v).str("to")) {
                s.push_str(&format!(", now {to}"));
            }
            s
        }
        "progress" => match d.text("note") {
            Some(n) => format!("progress: {n}"),
            None => "progress".into(),
        },
        "handoff_written" => {
            let mut s = "handoff written".to_string();
            if let Some(a) = d.get("agent").and_then(agent) {
                s.push_str(&format!(" by {a}"));
            }
            if let Some(g) = d.str("group") {
                s.push_str(&format!(", group {g}"));
            }
            s
        }
        "attempt_recorded" => match d.str("outcome") {
            Some(o) => format!("attempt recorded: {o}"),
            None => "attempt recorded".into(),
        },
        "attempt_reviewed" => attempt_reviewed(d),
        "attempt_selected" => {
            let mut s = match d.str("chosen") {
                Some(c) => format!("attempt {c} selected"),
                // A selection may choose none, recorded as null.
                None if d.is_null("chosen") => "no attempt selected".into(),
                None => "attempt selected".into(),
            };
            if let Some(g) = d.str("group") {
                s.push_str(&format!(" in group {g}"));
            }
            if let Some(st) = d.str("state") {
                s.push_str(&format!(", task to {st}"));
            }
            s
        }
        "lease_expired" => lease_end("expired", d),
        "lease_broken" => lease_end("broken", d),
        "group_created" => {
            let mut s = match d.str("group") {
                Some(g) => format!("group {g} created"),
                None => "group created".into(),
            };
            if let Some(n) = d.len("workers") {
                s.push_str(&format!(" with {}", count(n, "worker")));
            }
            s
        }
        "group_abandoned" => {
            let mut s = match d.str("group") {
                Some(g) => format!("group {g} abandoned"),
                None => "group abandoned".into(),
            };
            if let Some(n) = d.len("dropped_slots").filter(|n| *n > 0) {
                s.push_str(&format!(", {} dropped", count(n, "slot")));
            }
            if let Some(r) = d.text("reason") {
                s.push_str(&format!(": {r}"));
            }
            s
        }
        "group_jobs_added" => {
            let n = d.len("slots").or_else(|| d.len("workers"));
            let mut s = match n {
                Some(n) => format!("{} added", count(n, "job")),
                None => "jobs added".into(),
            };
            if let Some(g) = d.str("group") {
                s.push_str(&format!(" to group {g}"));
            }
            if d.len("replaces").is_some_and(|n| n > 0) || d.str("replaces").is_some() {
                s.push_str(", replacing failed jobs");
            }
            s
        }
        "lead_claimed" => {
            let verb = if d.bool("converted") {
                "lead reservation converted"
            } else if d.bool("reserved") {
                "lead reserved"
            } else {
                "lead claimed"
            };
            match lead_who(d) {
                Some(w) => format!("{verb} by {w}"),
                None => verb.into(),
            }
        }
        "lead_forced" => {
            let mut s = "lead taken over".to_string();
            if let Some(h) = d.get("forced_over").and_then(|v| lead_who(D(v))) {
                s.push_str(&format!(" from {h}"));
            }
            if let Some(w) = lead_who(d) {
                s.push_str(&format!(" by {w}"));
            }
            s
        }
        "lead_released" => match lead_who(d) {
            Some(w) => format!("lead released by {w}"),
            None => "lead released".into(),
        },
        "lead_expired" => match lead_who(d) {
            Some(w) => format!("lead of {w} expired"),
            None => "lead expired".into(),
        },
        "lead_alert_raised" => match d.text("text") {
            Some(t) => format!("lead alert raised: {t}"),
            None => "lead alert raised".into(),
        },
        "lead_alert_cleared" => match d.text("reason") {
            Some(r) => format!("lead alert cleared: {r}"),
            None => "lead alert cleared".into(),
        },
        "stuck_found" => {
            let det = d.str("detector").unwrap_or_else(|| "a detector".into());
            match d.text("text") {
                Some(t) => format!("stuck: {det} filed: {t}"),
                None => format!("stuck: {det} filed"),
            }
        }
        "stuck_cleared" => {
            let det = d.str("detector").unwrap_or_else(|| "a detector".into());
            match d.str("reason") {
                Some(r) => format!("stuck: {det} cleared: {r}"),
                None => format!("stuck: {det} cleared"),
            }
        }
        "stuck_silenced" => match (d.str("detector"), d.text("reason")) {
            (Some(det), Some(r)) => format!("stuck detector {det} silenced: {r}"),
            (Some(det), None) => format!("stuck detector {det} silenced"),
            _ => "stuck detector silenced".into(),
        },
        "stuck_unsilenced" => match d.str("detector") {
            Some(det) => format!("stuck detector {det} unsilenced"),
            None => "stuck detector unsilenced".into(),
        },
        "owner_question_asked" => {
            let mut s = format!("{} asked", question(d));
            let mut extra = Vec::new();
            if let Some(n) = d.len("options") {
                extra.push(count(n, "option"));
            }
            if let Some(r) = d.str("recommendation") {
                extra.push(format!("recommends {r}"));
            }
            if !extra.is_empty() {
                s.push_str(&format!(" ({})", extra.join(", ")));
            }
            s
        }
        "owner_answered" => match d.str("answer") {
            Some(a) => format!("{} answered: {a}", question(d)),
            None => format!("{} answered", question(d)),
        },
        "owner_answer_applied" => format!("answer to {} applied", question(d)),
        "owner_question_withdrawn" => {
            let mut s = format!("{} withdrawn", question(d));
            if let Some(r) = d.text("reason") {
                s.push_str(&format!(": {r}"));
            }
            s
        }
        "doc_written" => {
            let mut s = match d.num("version") {
                Some(v) => format!("doc written, version {v}"),
                None => "doc written".into(),
            };
            if let Some(m) = d.text("message") {
                s.push_str(&format!(": {m}"));
            }
            s
        }
        "journal_synced" => {
            let parts: Vec<String> = ["added", "changed", "removed"]
                .into_iter()
                .filter_map(|k| d.num(k).filter(|n| *n > 0).map(|n| format!("{n} {k}")))
                .collect();
            if parts.is_empty() {
                "journal synced".into()
            } else {
                format!("journal synced: {}", parts.join(", "))
            }
        }
        "project_created" => match d.str("key") {
            Some(k) => format!("project {k} created"),
            None => "project created".into(),
        },
        "project_updated" => changes("project updated", d, &[]),
        "project_renamed" => match (d.str("from"), d.str("to")) {
            (Some(f), Some(t)) => format!("project renamed from {f} to {t}"),
            _ => "project renamed".into(),
        },
        "project_merged" => match (d.str("from"), d.str("to")) {
            (Some(f), Some(t)) => format!("project {f} merged into {t}"),
            _ => "project merged".into(),
        },
        "workstream_created" => match d.str("workstream") {
            Some(w) => format!("workstream {w} created"),
            None => "workstream created".into(),
        },
        "workstream_updated" => {
            let head = match d.str("workstream") {
                Some(w) => format!("workstream {w} updated"),
                None => "workstream updated".into(),
            };
            changes(&head, d, &["workstream"])
        }
        "customer_created" => match d.str("slug") {
            Some(c) => format!("customer {c} created"),
            None => "customer created".into(),
        },
        "memory_created" => {
            let mut notes = Vec::new();
            if d.bool("injection_pattern_matched") {
                notes.push("injection pattern matched".to_string());
            }
            if d.bool("supersedes_owner") {
                notes.push("supersedes the owner's".to_string());
            }
            notes.extend(conflicts(d));
            with_notes("memory created", notes)
        }
        "memory_accepted" => {
            let mut notes = Vec::new();
            if let Some(c) = d.strs("changed").filter(|c| !c.is_empty()) {
                notes.push(format!("changed {}", words(&c.join(", "))));
            }
            notes.extend(conflicts(d));
            with_notes("memory accepted", notes)
        }
        "memory_activated" => match d.str("route") {
            Some(r) => format!("memory activated, route {r}"),
            None => "memory activated".into(),
        },
        "memory_verified" => {
            if d.bool("was_stale") {
                "memory verified, was stale".into()
            } else {
                "memory verified".into()
            }
        }
        "memory_flagged_stale" => match d.str("source_task_state") {
            Some(s) => format!("memory flagged stale, source task {s}"),
            None => "memory flagged stale".into(),
        },
        "memory_retracted" => match d.str("from") {
            Some(f) => format!("memory retracted, was {f}"),
            None => "memory retracted".into(),
        },
        "memory_superseded" => match d.str("superseded_by") {
            Some(n) => format!("memory superseded by {n}"),
            None => "memory superseded".into(),
        },
        "model_changed" => {
            let mut s = match d.str("attempt") {
                Some(a) => format!("attempt {a} model changed"),
                None => "model changed".into(),
            };
            match (d.str("from"), d.str("to")) {
                (Some(f), Some(t)) => s.push_str(&format!(" from {f} to {t}")),
                (None, Some(t)) => s.push_str(&format!(" to {t}")),
                _ => {}
            }
            s
        }
        "training_changed" => match (d.setting("from"), d.setting("to")) {
            (Some(f), Some(t)) => format!("training changed from {f} to {t}"),
            (None, Some(t)) => format!("training changed to {t}"),
            _ => "training changed".into(),
        },
        "training_opt_in_changed" => match d.get("training_opt_in").and_then(Value::as_bool) {
            Some(true) => "training opt-in turned on".into(),
            Some(false) => "training opt-in turned off".into(),
            None => "training opt-in changed".into(),
        },
        "usage_backfilled" => match d.str("attempt") {
            Some(a) => format!("usage backfilled for attempt {a}"),
            None => "usage backfilled".into(),
        },
        other => words(other),
    }
}

/// A kind or key in words: `model_changed` reads "model changed".
fn words(s: &str) -> String {
    s.replace(['_', '.'], " ")
}

fn count(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

/// The first line of `s` with text on it, clipped to [`TEXT_CHARS`].
fn clip(s: &str) -> String {
    let s = s.trim();
    let line = s.lines().next().unwrap_or("").trim();
    let mut out: String = line.chars().take(TEXT_CHARS).collect();
    if line.chars().nth(TEXT_CHARS).is_some() || s.lines().nth(1).is_some() {
        out.push('…');
    }
    out
}

fn with_notes(head: &str, notes: Vec<String>) -> String {
    if notes.is_empty() {
        head.into()
    } else {
        format!("{head}: {}", notes.join(", "))
    }
}

/// A short scalar as text; anything else (an object, an array, null) is
/// `None`, so it is never printed as JSON.
fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(clip(s)),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(true) => Some("on".into()),
        Value::Bool(false) => Some("off".into()),
        _ => None,
    }
}

/// An event's data, read field by field.
#[derive(Clone, Copy)]
struct D<'a>(&'a Value);

impl<'a> D<'a> {
    fn get(self, k: &str) -> Option<&'a Value> {
        self.0.get(k).filter(|v| !v.is_null())
    }
    fn obj(self) -> Option<&'a Map<String, Value>> {
        self.0.as_object()
    }
    /// A non-empty string field, clipped.
    fn str(self, k: &str) -> Option<String> {
        self.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(clip)
    }
    /// Free text an actor wrote: as [`D::str`].
    fn text(self, k: &str) -> Option<String> {
        self.str(k)
    }
    fn num(self, k: &str) -> Option<i64> {
        self.get(k).and_then(Value::as_i64)
    }
    /// Whether the field is present and null, unlike a missing one.
    fn is_null(self, k: &str) -> bool {
        self.0.get(k).is_some_and(Value::is_null)
    }
    /// An on/off setting that may be inherited, which is stored as null.
    fn setting(self, k: &str) -> Option<&'static str> {
        // `get` leaves null out.
        match self.0.get(k)? {
            Value::Bool(true) => Some("on"),
            Value::Bool(false) => Some("off"),
            Value::Null => Some("inherit"),
            _ => None,
        }
    }
    fn bool(self, k: &str) -> bool {
        self.get(k).and_then(Value::as_bool).unwrap_or(false)
    }
    fn len(self, k: &str) -> Option<usize> {
        self.get(k).and_then(Value::as_array).map(Vec::len)
    }
    fn strs(self, k: &str) -> Option<Vec<&'a str>> {
        self.get(k)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
    }
}

/// "AB-12#q1" as "question #q1".
fn question(d: D) -> String {
    match d.str("question") {
        Some(q) => match q.split_once('#') {
            Some((_, n)) => format!("question #{n}"),
            None => format!("question {q}"),
        },
        None => "question".into(),
    }
}

/// The agent of an `AgentInfo` object: its model, else its program.
fn agent(v: &Value) -> Option<String> {
    let d = D(v);
    d.str("model").or_else(|| d.str("agent"))
}

/// Who a lead lease event is about: the client, else the holder.
fn lead_who(d: D) -> Option<String> {
    d.str("client").or_else(|| d.str("holder"))
}

fn task_created(d: D) -> String {
    let mut s = if d.bool("proposed") {
        match d.str("requested_state") {
            Some(r) => format!("proposed, asking for {r}"),
            None => "proposed".into(),
        }
    } else {
        match d.str("state") {
            Some(st) => format!("created in {st}"),
            None => "created".into(),
        }
    };
    if let Some(w) = d.str("workstream") {
        s.push_str(&format!(", ws {w}"));
    }
    s
}

fn lease_end(how: &str, d: D) -> String {
    let mut s = match d.str("holder") {
        Some(h) => format!("lease of {h} {how}"),
        None => format!("lease {how}"),
    };
    if let Some(to) = d.str("to") {
        s.push_str(&format!(", back to {to}"));
    }
    s
}

fn attempt_reviewed(d: D) -> String {
    let mut s = match d.str("verdict") {
        Some(v) => format!("attempt reviewed: {v}"),
        None => "attempt reviewed".into(),
    };
    if let Some(n) = d.num("findings").filter(|n| *n > 0) {
        s.push_str(&format!(", {}", count(n as usize, "finding")));
    }
    if let (Some(u), Some(c)) = (d.num("unsupported_claims"), d.num("claims"))
        && u > 0
    {
        s.push_str(&format!(", {u} of {c} claims unsupported"));
    }
    s
}

/// `task_updated`: each changed field in words, in a fixed order.
fn task_updated(d: D) -> String {
    let Some(m) = d.obj() else {
        return "updated".into();
    };
    let mut parts = Vec::new();
    if d.bool("reproposed") {
        parts.push("reproposed".to_string());
    }
    if d.bool("declined") {
        parts.push("declined".to_string());
    }
    for key in ["state", "priority", "blocked_on", "workstream"] {
        if let Some(v) = m.get(key) {
            parts.push(from_to(key, v));
        }
    }
    for key in ["title", "body", "acceptance", "labels"] {
        if m.contains_key(key) {
            parts.push(format!("{key} changed"));
        }
    }
    if m.contains_key("assignee") {
        parts.push(match d.str("assignee") {
            Some(a) => format!("assigned to {a}"),
            None => "assignee cleared".into(),
        });
    }
    if let Some(h) = d.str("forced_over_lease") {
        parts.push(format!("over {h}'s lease"));
    }
    const KNOWN: [&str; 12] = [
        "reproposed",
        "declined",
        "state",
        "priority",
        "blocked_on",
        "workstream",
        "title",
        "body",
        "acceptance",
        "labels",
        "assignee",
        "forced_over_lease",
    ];
    for k in m.keys().filter(|k| !KNOWN.contains(&k.as_str())) {
        parts.push(format!("{} changed", words(k)));
    }
    if parts.is_empty() {
        "updated".into()
    } else {
        parts.join(", ")
    }
}

/// `{ "from": a, "to": b }` as "key a → b"; a scalar as "key b"; anything
/// else as "key changed".
fn from_to(key: &str, v: &Value) -> String {
    let key = words(key);
    let d = D(v);
    let from = d.get("from").and_then(scalar);
    let to = d.get("to").and_then(scalar);
    match (from, to) {
        (Some(f), Some(t)) => format!("{key} {f} → {t}"),
        (None, Some(t)) if v.get("from").is_some() => format!("{key} set to {t}"),
        (Some(f), None) if v.get("to").is_some() => format!("{key} {f} cleared"),
        _ => match scalar(v) {
            Some(t) => format!("{key} {t}"),
            None => format!("{key} changed"),
        },
    }
}

/// The fields of a `project_updated` or `workstream_updated` event, skipping
/// `skip`.
fn changes(head: &str, d: D, skip: &[&str]) -> String {
    let Some(m) = d.obj() else {
        return head.into();
    };
    let parts: Vec<String> = m
        .iter()
        .filter(|(k, _)| !skip.contains(&k.as_str()))
        .map(|(k, v)| match v {
            // `summary: true`, `goal: true`: a text field that changed.
            Value::Bool(true) if matches!(k.as_str(), "summary" | "goal") => {
                format!("{} changed", words(k))
            }
            Value::String(_) | Value::Number(_) | Value::Bool(_) => from_to(k, v),
            Value::Object(_) => from_to(k, v),
            _ => format!("{} changed", words(k)),
        })
        .collect();
    with_notes(head, parts)
}

/// The conflict ids a memory write records (`memory_conflicts.rs`).
fn conflicts(d: D) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(n) = d.len("matches_retracted_ids").filter(|n| *n > 0) {
        out.push(format!("matches {}", memories(n, "retracted ")));
    }
    if let Some(n) = d.len("contradicts_ids").filter(|n| *n > 0) {
        out.push(format!("contradicts {}", memories(n, "")));
    }
    if let Some(n) = d.len("similar_ids").filter(|n| *n > 0) {
        out.push(format!("similar to {}", memories(n, "")));
    }
    out
}

fn memories(n: usize, adj: &str) -> String {
    if n == 1 {
        format!("1 {adj}memory")
    } else {
        format!("{n} {adj}memories")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Every kind the server records, with data shaped as its recorder
    /// writes it, and the summary it reads as. The kinds are those of
    /// docs/web-ui-redesign.md section 7, checked against the recorders.
    #[test]
    fn every_recorded_kind_has_its_summary() {
        let agent = json!({ "agent": "claude-code", "model": "claude-opus-5-5" });
        let lease = json!({
            "scope": "", "session": "s1", "client": "mac-studio-1", "reserved": false,
            "expires_at": "2026-12-31T10:00:00Z",
        });
        let cases: Vec<(&str, Value, &str)> = vec![
            (
                "task_created",
                json!({ "title": "T", "state": "ready", "workstream": "obs", "labels": [] }),
                "created in ready, ws obs",
            ),
            (
                "task_claimed",
                json!({ "lease_minutes": 120, "from_state": "ready", "agent": agent }),
                "claimed for 120 min, from ready",
            ),
            (
                "task_released",
                json!({ "state": "review", "note": "n", "handoff_id": null, "forced_over": null }),
                "released to review",
            ),
            (
                "task_completed",
                json!({ "state": "done", "summary": "s", "agent": agent }),
                "completed as done",
            ),
            (
                "task_updated",
                json!({ "state": { "from": "ready", "to": "blocked" }, "title": "New", "priority": { "from": 2, "to": 1 } }),
                "state ready → blocked, priority 2 → 1, title changed",
            ),
            (
                "task_accepted",
                json!({ "proposed_by": "scout", "state": { "from": "backlog", "to": "ready" }, "priority": { "from": 2, "to": 2 } }),
                "accepted (proposed by scout), now ready",
            ),
            (
                "progress",
                json!({ "note": "tests pass\nmore detail" }),
                "progress: tests pass…",
            ),
            (
                "handoff_written",
                json!({ "handoff_id": "h1", "code": null, "agent": agent }),
                "handoff written by claude-opus-5-5",
            ),
            (
                "attempt_recorded",
                json!({ "attempt_id": "a1", "outcome": "succeeded", "agent": agent, "content_stored": false }),
                "attempt recorded: succeeded",
            ),
            (
                "attempt_reviewed",
                json!({ "attempt_id": "a1", "review_id": "r1", "verdict": "reject", "findings": 2, "claims": 5, "unsupported_claims": 1 }),
                "attempt reviewed: reject, 2 findings, 1 of 5 claims unsupported",
            ),
            (
                "attempt_selected",
                json!({ "group": "g1", "chosen": "a2", "ranking": [], "reason": "r", "state": "review" }),
                "attempt a2 selected in group g1, task to review",
            ),
            (
                "lease_expired",
                json!({ "holder": "dana/pi", "state": "in_progress", "to": "ready", "handoff_since_claim": false }),
                "lease of dana/pi expired, back to ready",
            ),
            (
                "lease_broken",
                json!({ "holder": "dana/pi", "job": "j1", "attempt_id": null, "state": "in_progress", "to": "review", "agent": null }),
                "lease of dana/pi broken, back to review",
            ),
            (
                "lease_renewed",
                json!({ "lease_minutes": 30, "from_state": "in_progress", "agent": null }),
                "lease renewed for 30 min",
            ),
            (
                "group_created",
                json!({ "group": "g1", "workers": ["a", "b"], "repo": "r", "base_commit": "c", "handoff_id": null }),
                "group g1 created with 2 workers",
            ),
            (
                "group_abandoned",
                json!({ "group": "g1", "reason": "superseded", "dropped_slots": [1] }),
                "group g1 abandoned, 1 slot dropped: superseded",
            ),
            (
                "group_jobs_added",
                json!({ "group": "g1", "request": "q", "workers": ["a"], "replaces": null, "slots": [2] }),
                "1 job added to group g1",
            ),
            (
                "lead_claimed",
                lease.clone(),
                "lead claimed by mac-studio-1",
            ),
            (
                "lead_released",
                lease.clone(),
                "lead released by mac-studio-1",
            ),
            (
                "lead_expired",
                json!({ "holder": "dana", "session": "s1", "client": null, "reserved": false, "scope": "" }),
                "lead of dana expired",
            ),
            (
                "lead_forced",
                {
                    let mut d = lease.clone();
                    d["forced_over"] = json!({ "holder": "dana", "client": "pi-4" });
                    d
                },
                "lead taken over from pi-4 by mac-studio-1",
            ),
            (
                "lead_alert_raised",
                json!({ "alert": "x", "text": "no capable client", "since": "t" }),
                "lead alert raised: no capable client",
            ),
            (
                "lead_alert_cleared",
                json!({ "alert": "x", "reason": "client back" }),
                "lead alert cleared: client back",
            ),
            (
                "stuck_found",
                json!({ "finding": "f", "detector": "group_idle", "action": "filed", "text": "idle", "since": "t" }),
                "stuck: group_idle filed: idle",
            ),
            (
                "stuck_cleared",
                json!({ "finding": "f", "detector": "group_idle", "action": "cleared", "reason": "resolved" }),
                "stuck: group_idle cleared: resolved",
            ),
            (
                "stuck_silenced",
                json!({ "detector": "ready_undemanded", "reason": "parked" }),
                "stuck detector ready_undemanded silenced: parked",
            ),
            (
                "stuck_unsilenced",
                json!({ "detector": "ready_undemanded", "reason": null }),
                "stuck detector ready_undemanded unsilenced",
            ),
            (
                "owner_question_asked",
                json!({ "question": "AB-12#q1", "kind": "choice", "options": ["keep", "drop"], "recommendation": "keep" }),
                "question #q1 asked (2 options, recommends keep)",
            ),
            (
                "owner_answered",
                json!({ "question": "AB-12#q1", "answer": "keep", "note": null }),
                "question #q1 answered: keep",
            ),
            (
                "owner_answer_applied",
                json!({ "question": "AB-12#q1", "note": null, "client": null }),
                "answer to question #q1 applied",
            ),
            (
                "owner_question_withdrawn",
                json!({ "question": "AB-12#q1", "reason": "moot", "was": "open" }),
                "question #q1 withdrawn: moot",
            ),
            (
                "doc_written",
                json!({ "version": 3, "message": "fix typo" }),
                "doc written, version 3: fix typo",
            ),
            (
                "journal_synced",
                json!({ "repo": "r", "commit": "c", "from_commit": null, "added": 2, "changed": 0, "removed": 1 }),
                "journal synced: 2 added, 1 removed",
            ),
            (
                "project_created",
                json!({ "key": "NOVA", "name": "Checkout" }),
                "project NOVA created",
            ),
            (
                "project_updated",
                json!({ "status": "paused", "summary": true, "lead.enabled": true }),
                "project updated: status paused, summary changed, lead enabled on",
            ),
            (
                "project_renamed",
                json!({ "from": "OLD", "to": "NEW", "forced": false, "leased": [] }),
                "project renamed from OLD to NEW",
            ),
            (
                "project_merged",
                json!({ "from": "OLD", "to": "NEW", "tasks": 3 }),
                "project OLD merged into NEW",
            ),
            (
                "workstream_created",
                json!({ "workstream": "obs", "name": "Obs", "state": "active", "done_condition": null }),
                "workstream obs created",
            ),
            (
                "workstream_updated",
                json!({ "workstream": "obs", "goal": true, "state": { "from": "active", "to": "done" } }),
                "workstream obs updated: goal changed, state active → done",
            ),
            (
                "customer_created",
                json!({ "slug": "acme", "name": "Acme" }),
                "customer acme created",
            ),
            (
                "memory_created",
                json!({ "similar_ids": ["m1", "m2"] }),
                "memory created: similar to 2 memories",
            ),
            (
                "memory_accepted",
                json!({ "changed": ["body", "reverify_after_days"] }),
                "memory accepted: changed body, reverify after days",
            ),
            (
                "memory_activated",
                json!({ "route": "auto" }),
                "memory activated, route auto",
            ),
            (
                "memory_verified",
                json!({ "was_stale": true }),
                "memory verified, was stale",
            ),
            (
                "memory_flagged_stale",
                json!({ "source_task_state": "done" }),
                "memory flagged stale, source task done",
            ),
            (
                "memory_retracted",
                json!({ "from": "active", "previously_superseded_id": null }),
                "memory retracted, was active",
            ),
            (
                "memory_superseded",
                json!({ "superseded_by": "m9" }),
                "memory superseded by m9",
            ),
            (
                "model_changed",
                json!({ "attempt": "a1", "from": "x", "to": "y", "reason": "r" }),
                "attempt a1 model changed from x to y",
            ),
            (
                "training_changed",
                json!({ "from": null, "to": false }),
                "training changed from inherit to off",
            ),
            (
                "training_opt_in_changed",
                json!({ "training_opt_in": true }),
                "training opt-in turned on",
            ),
            (
                "usage_backfilled",
                json!({ "attempt": "a1", "job_id": "j", "usage": {}, "by": "x" }),
                "usage backfilled for attempt a1",
            ),
            // A kind with no summary of its own reads as its name in words.
            (
                "widget_frobbed",
                json!({ "a": { "b": 1 } }),
                "widget frobbed",
            ),
        ];
        let wrong: Vec<String> = cases
            .iter()
            .filter_map(|(kind, data, want)| {
                let got = event_summary(kind, data);
                (got != *want).then(|| format!("{kind}: got {got:?}, want {want:?}"))
            })
            .collect();
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        // 47 recorded kinds and the fallback.
        assert_eq!(cases.len(), 48);
    }

    /// A selection of none does not read as a selection.
    #[test]
    fn a_selection_of_none_says_so() {
        let none = json!({ "group": "g1", "chosen": null, "ranking": [], "reason": "r", "state": "ready" });
        assert_eq!(
            event_summary("attempt_selected", &none),
            "no attempt selected in group g1, task to ready"
        );
        assert_eq!(
            event_summary("attempt_selected", &json!({ "group": "g1" })),
            "attempt selected in group g1"
        );
    }

    /// A project's training setting is true, false or null (it inherits).
    #[test]
    fn a_training_setting_reads_in_words() {
        for (from, to, want) in [
            (json!(true), json!(null), "from on to inherit"),
            (json!(false), json!(true), "from off to on"),
        ] {
            assert_eq!(
                event_summary("training_changed", &json!({ "from": from, "to": to })),
                format!("training changed {want}")
            );
        }
    }

    /// A note is stored as it was sent, so it may start with blank lines.
    #[test]
    fn a_note_that_starts_with_a_blank_line_keeps_its_text() {
        for (note, want) in [
            ("\nReal text", "progress: Real text"),
            ("\n\n  Real text\nmore", "progress: Real text…"),
            ("Real text\n\n", "progress: Real text"),
        ] {
            assert_eq!(event_summary("progress", &json!({ "note": note })), want);
        }
    }

    /// Data missing every field still gives a line, and never JSON.
    #[test]
    fn missing_fields_never_print_json() {
        for kind in [
            "task_created",
            "task_claimed",
            "task_updated",
            "project_updated",
            "workstream_updated",
            "lead_forced",
            "owner_question_asked",
            "memory_created",
        ] {
            for data in [json!(null), json!({}), json!({ "state": [1, 2] })] {
                let s = event_summary(kind, &data);
                assert!(!s.contains('{') && !s.contains('['), "{kind}: {s}");
                assert!(!s.is_empty());
            }
        }
    }
}
