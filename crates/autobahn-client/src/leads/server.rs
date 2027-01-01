//! The server calls the leads loop makes, behind [`LeadServer`] so the
//! decision logic is tested with a fake. [`TrackerServer`] is the real one.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use crate::Client;
use crate::tracker::Tracker;

/// What the loop reads of `lead_demand`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Demand {
    #[serde(default)]
    pub needed: bool,
    #[serde(default)]
    pub reasons: Vec<Reason>,
    #[serde(default)]
    pub lead_lease: Option<Lease>,
    /// A lease or reservation past its expiry that the server's sweep has
    /// not cleared. Until it does, `last_end` is the end before this one.
    #[serde(default)]
    pub expired_lease: Option<Lease>,
    #[serde(default)]
    pub last_release: Option<Release>,
    #[serde(default)]
    pub last_end: Option<End>,
    #[serde(default)]
    pub client_questions: Vec<Question>,
    #[serde(default)]
    pub capable: bool,
    #[serde(default)]
    pub missing: Vec<String>,
    #[serde(default)]
    pub capable_note: Option<String>,
    /// The project's lead settings, re-read every pass, so a project
    /// flipped back on launches again without a restart.
    #[serde(default)]
    pub settings: Settings,
}

/// What the loop reads of `lead_demand`'s `settings`.
#[derive(Debug, Clone, Deserialize)]
pub struct Settings {
    /// `lead.enabled`: false means no automatic lead on any client
    /// (AB-3708). A server that sends no settings counts as enabled.
    #[serde(default = "enabled_default")]
    pub enabled: bool,
    /// `lead.allow_merge`: whether an unattended lead may merge. The loop
    /// does not act on it; the lead reads it from its own `lead_demand`
    /// call. Absent, as from a server before it, reads as false.
    #[serde(default)]
    pub allow_merge: bool,
    /// `lead.allow_release` (AB-5490): whether an unattended lead may
    /// release without a per-release owner question. Read as
    /// `allow_merge` is. Absent, as from a server before it, reads as
    /// false.
    #[serde(default)]
    pub allow_release: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_merge: false,
            allow_release: false,
        }
    }
}

fn enabled_default() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct Reason {
    pub kind: String,
    #[serde(default)]
    pub task: String,
    #[serde(deserialize_with = "de_ts")]
    pub since: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Lease {
    pub session: String,
    #[serde(default)]
    pub holder: String,
    #[serde(default)]
    pub client: Option<String>,
    #[serde(default)]
    pub reserved: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    pub session: String,
    #[serde(deserialize_with = "de_ts")]
    pub at: i64,
    #[serde(default)]
    pub handoff_path: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct End {
    /// "released" or "expired".
    pub kind: String,
    pub session: String,
    #[serde(deserialize_with = "de_ts")]
    pub at: i64,
}

/// A lead handoff doc, as `list_docs` lists it.
#[derive(Debug, Clone)]
pub struct HandoffDoc {
    /// `handoffs/lead-YYYY-MM-DD`.
    pub path: String,
    /// When its current version was written (`updated_at`).
    pub written_ms: i64,
}

/// Whether `path` is an unscoped lead's handoff doc,
/// `handoffs/lead-YYYY-MM-DD` (a topic lead's
/// `handoffs/lead-YYYY-MM-DD-<scope>` is not). The same rule as the
/// server's `lead_demand`.
pub fn is_lead_handoff_path(path: &str) -> bool {
    let Some(date) = path.strip_prefix("handoffs/lead-") else {
        return false;
    };
    let b = date.as_bytes();
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            _ => c.is_ascii_digit(),
        })
}

#[derive(Debug, Clone, Deserialize)]
pub struct Question {
    pub id: String,
    pub state: String,
    #[serde(default)]
    pub answer: Option<String>,
    #[serde(default)]
    pub answer_note: Option<String>,
}

fn de_ts<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<i64, D::Error> {
    let v = Value::deserialize(d)?;
    match &v {
        Value::Number(n) => n
            .as_i64()
            .ok_or_else(|| serde::de::Error::custom("timestamp out of range")),
        Value::String(s) => chrono::DateTime::parse_from_rfc3339(s)
            .map(|t| t.timestamp_millis())
            .map_err(serde::de::Error::custom),
        _ => Err(serde::de::Error::custom("timestamp is not a string")),
    }
}

/// What `register_client` sends.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Registration {
    pub client: String,
    pub display: String,
    pub version: String,
    pub tags: Vec<String>,
    pub facts: serde_json::Map<String, Value>,
    pub lead_projects: Vec<String>,
    /// The budget summary (AB-5349); left out when the client has no
    /// `[subscriptions]`. A server from before it ignores the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<autobahn_types::budget::BudgetReport>,
}

/// The owner question the client asks when a project's lead keeps dying.
#[derive(Debug, Clone, Serialize)]
pub struct OwnerQuestion {
    /// "decision" (None reads as decision on the server) or "action"
    /// (AB-3986). Sent either way; a server older than the kind ignores
    /// the field, so an action's options are passed explicitly and such a
    /// server files it as a decision with the same answers.
    pub kind: Option<String>,
    pub question: String,
    pub context: String,
    pub options: Vec<Value>,
    pub recommendation: String,
}

/// What a `lead_demand` call asks for beyond the project: the per-project
/// opt-ins of `[leads.projects]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DemandAsk {
    /// Count open research flags (`research_inbox`).
    pub research_inbox: bool,
    /// Count ready tasks untouched this many minutes (`ready_aged`).
    pub ready_aged_minutes: Option<u32>,
}

impl DemandAsk {
    pub fn of(p: &crate::config::LeadProject) -> Self {
        Self {
            research_inbox: p.research_inbox,
            ready_aged_minutes: p.ready_aged_threshold(),
        }
    }
}

/// The server calls of the leads loop.
#[allow(async_fn_in_trait)]
pub trait LeadServer {
    async fn demand(&self, project: &str, client: &str, ask: DemandAsk) -> Result<Demand>;
    /// `claim_lead {client, session, reserve: true}`.
    async fn reserve(&self, project: &str, session: &str, client: &str) -> Result<()>;
    /// `release_lead {session}`.
    async fn release(&self, project: &str, session: &str) -> Result<()>;
    /// Whether `record_lead_usage` recorded anything for `session`
    /// (`lead_usage_mark` has a mark).
    async fn usage_recorded(&self, project: &str, session: &str) -> Result<bool>;
    /// Record a dead session's usage from its transcript, in `profile` (the
    /// `CLAUDE_CONFIG_DIR` it ran under, AB-3041), else in the service's
    /// own profile ([`TrackerServer::profile`]). The loop passes
    /// `$HOME/.claude` for a session with no recorded profile (AB-4113), so
    /// `None` reaches here only when the loop has no preflight environment
    /// or no `HOME`.
    async fn record_usage(
        &self,
        project: &str,
        session: &str,
        profile: Option<&std::path::Path>,
    ) -> Result<()>;
    /// The project's lead handoff docs (`handoffs/lead-YYYY-MM-DD`), each
    /// with when its current version was written, from `list_docs`. The
    /// check before `/exit` (AB-3818) accepts a release that named its
    /// `handoff_path`; otherwise it calls this and looks for a lead doc
    /// version written during the session, so a lead that released first
    /// and suspended only when nudged still gets its doc seen.
    async fn lead_handoffs(&self, project: &str) -> Result<Vec<HandoffDoc>>;
    async fn register(&self, r: &Registration) -> Result<()>;
    /// The open task titled `title` in `project`, else a new one, blocked
    /// and labelled needs-owner. Returns its reference.
    async fn owner_task(&self, project: &str, title: &str, body: &str) -> Result<String>;
    /// Move an owner task the client opened to done: what it asked for
    /// holds again.
    async fn close_owner_task(&self, task: &str) -> Result<()>;
    /// `ask_owner` with `applied_by: "client"`. Returns the question id.
    async fn ask_owner(&self, task: &str, q: &OwnerQuestion, client: &str) -> Result<String>;
    async fn apply_answer(&self, id: &str, note: &str, client: &str) -> Result<()>;
    /// Withdraw an open or answered question this client asked, when it no
    /// longer matters (for example the login it asked about is valid now).
    async fn withdraw_question(&self, id: &str, reason: &str) -> Result<()>;
}

/// [`LeadServer`] over the client's [`Tracker`].
pub struct TrackerServer {
    pub client: Client,
    /// The Claude Code profile a dead session's transcript is read from.
    pub profile: Option<PathBuf>,
}

impl TrackerServer {
    pub fn new(tracker: Tracker, profile: Option<PathBuf>, state_dir: PathBuf) -> Self {
        Self {
            client: Client {
                tracker,
                agent: "autobahn-client".into(),
                default_dir: state_dir.clone(),
                machine: None,
                state_dir: Some(state_dir),
            },
            profile,
        }
    }

    fn t(&self) -> &Tracker {
        &self.client.tracker
    }
}

impl LeadServer for TrackerServer {
    async fn demand(&self, project: &str, client: &str, ask: DemandAsk) -> Result<Demand> {
        // Over MCP: the `finished=` timestamps of the HTTP form are not
        // sent, so nothing needs percent-encoding. A server from before
        // AB-3694 ignores ready_aged_minutes.
        let mut args = json!({
            "project": project,
            "client": client,
            "research_inbox": ask.research_inbox,
        });
        if let Some(m) = ask.ready_aged_minutes {
            args["ready_aged_minutes"] = json!(m);
        }
        self.t().call("lead_demand", args).await
    }

    async fn reserve(&self, project: &str, session: &str, client: &str) -> Result<()> {
        let _: Value = self
            .t()
            .call(
                "claim_lead",
                json!({"project": project, "session": session, "client": client, "reserve": true}),
            )
            .await?;
        Ok(())
    }

    async fn release(&self, project: &str, session: &str) -> Result<()> {
        let _: Value = self
            .t()
            .call(
                "release_lead",
                json!({"project": project, "session": session}),
            )
            .await?;
        Ok(())
    }

    async fn usage_recorded(&self, project: &str, session: &str) -> Result<bool> {
        let v: Value = self
            .t()
            .call(
                "lead_usage_mark",
                json!({"project": project, "session_id": session}),
            )
            .await?;
        Ok(!v["mark"].is_null())
    }

    async fn record_usage(
        &self,
        project: &str,
        session: &str,
        profile: Option<&std::path::Path>,
    ) -> Result<()> {
        let profile = profile
            .or(self.profile.as_deref())
            .context("no Claude Code profile (CLAUDE_CONFIG_DIR or HOME) to read from")?;
        self.client
            .record_lead_usage(profile, project, session)
            .await?;
        Ok(())
    }

    async fn lead_handoffs(&self, project: &str) -> Result<Vec<HandoffDoc>> {
        #[derive(Deserialize)]
        struct Item {
            path: String,
            #[serde(deserialize_with = "de_ts")]
            updated_at: i64,
        }
        #[derive(Deserialize)]
        struct Items {
            items: Vec<Item>,
        }
        let v: Items = self
            .t()
            .call("list_docs", json!({"project": project}))
            .await?;
        Ok(v.items
            .into_iter()
            .filter(|i| is_lead_handoff_path(&i.path))
            .map(|i| HandoffDoc {
                path: i.path,
                written_ms: i.updated_at,
            })
            .collect())
    }

    async fn register(&self, r: &Registration) -> Result<()> {
        let _: Value = self
            .t()
            .call("register_client", serde_json::to_value(r)?)
            .await?;
        Ok(())
    }

    async fn owner_task(&self, project: &str, title: &str, body: &str) -> Result<String> {
        let found: Value = self
            .t()
            .call(
                "search_tasks",
                json!({"project": project, "query": title, "open_only": true, "limit": 50}),
            )
            .await?;
        if let Some(t) = found["items"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|t| t["title"].as_str() == Some(title))
            && let Some(r) = t["ref"].as_str()
        {
            return Ok(r.to_string());
        }
        let made: Value = self
            .t()
            .call(
                "create_task",
                json!({"project": project, "title": title, "body": body, "state": "blocked",
                       "labels": ["needs-owner"]}),
            )
            .await?;
        made["ref"]
            .as_str()
            .map(String::from)
            .context("create_task returned no ref")
    }

    async fn close_owner_task(&self, task: &str) -> Result<()> {
        let _: Value = self
            .t()
            .call("update_task", json!({"task": task, "state": "done"}))
            .await?;
        Ok(())
    }

    async fn ask_owner(&self, task: &str, q: &OwnerQuestion, client: &str) -> Result<String> {
        let v: Value = self
            .t()
            .call("ask_owner", ask_owner_args(task, q, client))
            .await?;
        v["id"]
            .as_str()
            .map(String::from)
            .context("ask_owner returned no id")
    }

    async fn apply_answer(&self, id: &str, note: &str, client: &str) -> Result<()> {
        let _: Value = self
            .t()
            .call(
                "apply_answer",
                json!({"id": id, "note": note, "client": client}),
            )
            .await?;
        Ok(())
    }

    async fn withdraw_question(&self, id: &str, reason: &str) -> Result<()> {
        let _: Value = self
            .t()
            .call("withdraw_question", json!({"id": id, "reason": reason}))
            .await?;
        Ok(())
    }
}

/// The `ask_owner` arguments for a question this client applies itself.
fn ask_owner_args(task: &str, q: &OwnerQuestion, client: &str) -> Value {
    json!({"task": task, "kind": q.kind, "question": q.question,
           "context": q.context,
           "options": q.options, "recommendation": q.recommendation,
           "allow_other": true, "applied_by": "client", "client": client})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ask_owner_sends_the_kind() {
        let q = OwnerQuestion {
            kind: Some("action".into()),
            question: "Sign in.".into(),
            context: "why".into(),
            options: vec![json!({"id": "done", "label": "Done"})],
            recommendation: "done".into(),
        };
        let v = ask_owner_args("AB-1", &q, "c1");
        assert_eq!(v["kind"], "action");
        assert_eq!(v["task"], "AB-1");
        assert_eq!(v["applied_by"], "client");
        assert_eq!(v["client"], "c1");
        assert_eq!(v["recommendation"], "done");
        assert_eq!(v["options"][0]["id"], "done");
    }

    #[test]
    fn demand_parses_the_servers_shape() {
        let d: Demand = serde_json::from_value(json!({
            "project": "AB", "needed": true,
            "reasons": [{"kind": "review", "task": "AB-1", "since": "2026-12-27T10:00:00+00:00"}],
            "oldest_since": "2026-12-27T10:00:00Z",
            "lead_lease": {"project": "AB", "scope": null, "holder": "a/b", "session": "s",
                           "client": "c", "reserved": true, "since": "2026-12-27T10:00:00Z",
                           "expires_at": "2026-12-27T10:05:00Z"},
            "last_release": null,
            "last_end": {"kind": "released", "by": "a", "session": "s0",
                         "at": "2026-12-27T09:00:00Z"},
            "client_questions": [{"id": "AB-2#q1", "state": "answered", "answer": "reset"}],
            "settings": {"enabled": true, "requires": [], "allow_merge": true,
                         "allow_release": true},
            "capable": true, "missing": []
        }))
        .unwrap();
        assert!(d.settings.allow_merge && d.settings.allow_release);
        assert!(d.needed && d.capable);
        assert_eq!(d.reasons[0].since, 1_798_365_600_000);
        assert!(d.lead_lease.unwrap().reserved);
        assert_eq!(d.last_end.unwrap().kind, "released");
        assert_eq!(d.client_questions[0].answer.as_deref(), Some("reset"));
    }

    #[test]
    fn lead_handoff_paths_match_the_servers_rule() {
        assert!(is_lead_handoff_path("handoffs/lead-2026-12-25"));
        assert!(!is_lead_handoff_path("handoffs/lead-2026-12-25-memory"));
        assert!(!is_lead_handoff_path("handoffs/lead-2026-12-2"));
        assert!(!is_lead_handoff_path("handoffs/lead-notes"));
        assert!(!is_lead_handoff_path("design/lead-2026-12-25"));
    }
}
