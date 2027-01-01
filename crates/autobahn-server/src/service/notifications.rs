//! The notification outbox (AB-2530): rows queued by `ask_owner` (kind
//! `owner_question`) and by the server's own alerts (kind `lead_alert`,
//! AB-2531), delivered by [`crate::notify::drain`] from the server's 60 s
//! background loop.
//!
//! - Questions asked on one project within [`COALESCE_MS`] of the first
//!   one go into that first notification, which is due at the end of the
//!   window, so a lead asking three questions in a row sends one push.
//! - A failed delivery is retried [`RETRY_DELAYS_MS`] later (1, 5 and 30
//!   minutes), then the row is `failed` and listed in the web inbox.
//! - A row due while no delivery is configured becomes `unsent`: recorded
//!   and shown in the inbox only, and never delivered later, so turning a
//!   flag on does not send a backlog.
//!
//! The stored payload is the full one, with links as paths; the drain adds
//! `--public-url` and applies `--notify-payload minimal` when it delivers.
//! Design: project doc `design/lead-sessions-in-tmux`, section 6;
//! `docs/design.md`, "Push notifications".

use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;

use super::{Service, new_id};
use crate::error::{Error, Result};
use crate::model::Actor;

/// How long a pending `owner_question` notification takes further
/// questions on its project, from its first question; it is due at the end.
pub const COALESCE_MS: i64 = 2 * 60_000;
/// The wait before each retry after a failed delivery. A failure after the
/// last one marks the row failed, so a row is tried at most
/// `RETRY_DELAYS_MS.len() + 1` times.
pub const RETRY_DELAYS_MS: [i64; 3] = [60_000, 5 * 60_000, 30 * 60_000];
/// Characters of a question carried in the payload.
pub const QUESTION_EXCERPT_CHARS: usize = 200;
/// Longest error text kept on a row, in characters.
const MAX_ERROR_CHARS: usize = 2_000;

pub const KIND_OWNER_QUESTION: &str = "owner_question";
pub const KIND_LEAD_ALERT: &str = "lead_alert";

/// The payload as stored. Delivery turns it into the JSON a command or URL
/// receives with [`Payload::render`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Payload {
    /// `owner_question` or `lead_alert`.
    pub kind: String,
    /// The project key.
    pub project: String,
    /// The first question's task reference, or the alert's task if any.
    pub task: Option<String>,
    /// That task's title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The questions, oldest first (owner_question only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<PayloadQuestion>,
    /// The alert's text (lead_alert only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alert: Option<String>,
    /// The inbox link, as a path: `/inbox#KEY-N-qM` for one question,
    /// `/inbox` otherwise.
    pub url: String,
}

/// One question in a payload. Never the question's context.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PayloadQuestion {
    /// `KEY-N#qM`.
    pub id: String,
    /// "decision" or "action" (AB-3986); a payload stored before the kind
    /// existed reads as decision.
    #[serde(default = "default_kind")]
    pub kind: String,
    /// The question's task, `KEY-N`.
    pub task: String,
    /// The question's first [`QUESTION_EXCERPT_CHARS`] characters, cut
    /// with no ellipsis.
    pub question: String,
    /// `"<id>: <label>"` for each option.
    pub options: Vec<String>,
    /// The recommended option's id.
    pub recommendation: String,
}

/// What delivery sends: everything, or only kind, project, task and url.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PayloadMode {
    #[default]
    Full,
    Minimal,
}

impl std::str::FromStr for PayloadMode {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        match s {
            "full" => Ok(PayloadMode::Full),
            "minimal" => Ok(PayloadMode::Minimal),
            _ => Err(format!("notify payload must be full or minimal, got {s:?}")),
        }
    }
}

impl Payload {
    /// The JSON delivered: `url` prefixed with `public_url` (a base with no
    /// trailing slash) when given, and only kind, project, task and url
    /// with [`PayloadMode::Minimal`].
    pub fn render(&self, public_url: Option<&str>, mode: PayloadMode) -> serde_json::Value {
        let url = format!("{}{}", public_url.unwrap_or(""), self.url);
        match mode {
            PayloadMode::Minimal => serde_json::json!({
                "kind": self.kind,
                "project": self.project,
                "task": self.task,
                "url": url,
            }),
            PayloadMode::Full => {
                let mut v = serde_json::to_value(self).expect("payload serializes");
                v["url"] = serde_json::Value::String(url);
                v
            }
        }
    }

    fn set_url(&mut self) {
        self.url = match self.questions.as_slice() {
            [q] => format!("/inbox#{}", q.id.replace('#', "-")),
            _ => "/inbox".to_string(),
        };
    }
}

/// The kind of a question stored before kinds existed.
fn default_kind() -> String {
    crate::service::questions::KIND_DECISION.to_string()
}

/// The first `n` characters of `s`, with an ellipsis when cut.
fn excerpt(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n).collect();
    out.push('…');
    out
}

/// A notification as the outbox holds it.
#[derive(Debug, Clone)]
pub struct Notification {
    pub id: String,
    pub kind: String,
    /// The project key when read.
    pub project: String,
    /// The task reference when read, if any.
    pub task: Option<String>,
    pub payload: Payload,
    /// pending, sent, failed or unsent.
    pub state: String,
    pub attempts: i64,
    /// Channels that already took it: "command", "url".
    pub delivered: Vec<String>,
    pub next_at: Option<i64>,
    pub sent_at: Option<i64>,
    pub failed_at: Option<i64>,
    pub error: Option<String>,
    pub created_at: i64,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    kind: String,
    project: String,
    task: Option<String>,
    payload: String,
    state: String,
    attempts: i64,
    delivered: String,
    next_at: Option<i64>,
    sent_at: Option<i64>,
    failed_at: Option<i64>,
    error: Option<String>,
    created_at: i64,
}

impl Row {
    fn public(self) -> Result<Notification> {
        let payload = serde_json::from_str(&self.payload)
            .map_err(|e| Error::Invalid(format!("stored payload of a notification: {e}")))?;
        let delivered = serde_json::from_str(&self.delivered).unwrap_or_default();
        Ok(Notification {
            id: self.id,
            kind: self.kind,
            project: self.project,
            task: self.task,
            payload,
            state: self.state,
            attempts: self.attempts,
            delivered,
            next_at: self.next_at,
            sent_at: self.sent_at,
            failed_at: self.failed_at,
            error: self.error,
            created_at: self.created_at,
        })
    }
}

const SELECT: &str = "SELECT n.id, n.kind, p.key AS project, \
    CASE WHEN t.id IS NULL THEN NULL ELSE tp.key || '-' || t.number END AS task, \
    n.payload, n.state, n.attempts, n.delivered, n.next_at, n.sent_at, n.failed_at, \
    n.error, n.created_at \
    FROM notifications n JOIN projects p ON p.id = n.project_id \
    LEFT JOIN tasks t ON t.id = n.task_id LEFT JOIN projects tp ON tp.id = t.project_id";

/// The question an `ask_owner` call just created, for the outbox.
pub(crate) struct QueuedQuestion<'a> {
    pub question_row_id: &'a str,
    /// "decision" or "action".
    pub kind: &'a str,
    pub project_id: &'a str,
    pub project_key: &'a str,
    pub task_id: &'a str,
    pub task_ref: &'a str,
    pub task_title: &'a str,
    pub id: &'a str,
    pub question: &'a str,
    pub options: Vec<String>,
    pub recommendation: &'a str,
}

impl Service {
    /// Queue a question in `ask_owner`'s transaction: into the project's
    /// pending `owner_question` notification when one is still in its
    /// coalescing window and untried, else into a new one due at the end of
    /// its window. Returns the notification's id.
    pub(crate) async fn queue_question_notification(
        &self,
        conn: &mut SqliteConnection,
        q: QueuedQuestion<'_>,
    ) -> Result<String> {
        let now = self.clock.now();
        let pq = PayloadQuestion {
            id: q.id.to_string(),
            kind: q.kind.to_string(),
            task: q.task_ref.to_string(),
            question: q
                .question
                .trim()
                .chars()
                .take(QUESTION_EXCERPT_CHARS)
                .collect(),
            options: q.options,
            recommendation: q.recommendation.to_string(),
        };
        let open: Option<(String, String)> = sqlx::query_as(
            "SELECT id, payload FROM notifications WHERE project_id = ? AND kind = ? \
             AND state = 'pending' AND attempts = 0 AND created_at > ? \
             ORDER BY created_at LIMIT 1",
        )
        .bind(q.project_id)
        .bind(KIND_OWNER_QUESTION)
        .bind(now - COALESCE_MS)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some((id, payload)) = open {
            let mut p: Payload = serde_json::from_str(&payload)
                .map_err(|e| Error::Invalid(format!("stored payload of a notification: {e}")))?;
            p.questions.push(pq);
            p.set_url();
            sqlx::query("UPDATE notifications SET payload = ? WHERE id = ?")
                .bind(serde_json::to_string(&p).expect("payload serializes"))
                .bind(&id)
                .execute(&mut *conn)
                .await?;
            return Ok(id);
        }
        let mut p = Payload {
            kind: KIND_OWNER_QUESTION.into(),
            project: q.project_key.into(),
            task: Some(q.task_ref.into()),
            title: Some(q.task_title.into()),
            questions: vec![pq],
            alert: None,
            url: String::new(),
        };
        p.set_url();
        let id = new_id();
        sqlx::query(
            "INSERT INTO notifications (id, kind, project_id, task_id, question_id, payload, \
             next_at, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(KIND_OWNER_QUESTION)
        .bind(q.project_id)
        .bind(q.task_id)
        .bind(q.question_row_id)
        .bind(serde_json::to_string(&p).expect("payload serializes"))
        .bind(now + COALESCE_MS)
        .bind(now)
        .execute(&mut *conn)
        .await?;
        Ok(id)
    }

    /// Queue a `lead_alert` for `project` (a key), due now: for the
    /// server's own alerts, such as no capable client being alive
    /// (AB-2531). Not coalesced. `task` is a task reference in the project,
    /// if the alert is about one. Returns the notification's id.
    pub async fn queue_lead_alert(
        &self,
        project: &str,
        task: Option<&str>,
        alert: &str,
    ) -> Result<String> {
        self.queue_lead_alert_linked(project, task, alert, "/inbox")
            .await
    }

    /// [`Service::queue_lead_alert`] linking to `url`, a path of the web
    /// UI, instead of the inbox.
    pub async fn queue_lead_alert_linked(
        &self,
        project: &str,
        task: Option<&str>,
        alert: &str,
        url: &str,
    ) -> Result<String> {
        let mut tx = self.write_tx().await?;
        let id = self
            .queue_lead_alert_in(&mut tx, project, task, alert, url)
            .await?;
        tx.commit().await?;
        Ok(id)
    }

    /// [`Service::queue_lead_alert_linked`] inside the caller's transaction,
    /// so the caller can mark what the alert is for in the same commit.
    pub(crate) async fn queue_lead_alert_in(
        &self,
        tx: &mut SqliteConnection,
        project: &str,
        task: Option<&str>,
        alert: &str,
        url: &str,
    ) -> Result<String> {
        let (project_id, key): (String, String) = sqlx::query_as(
            "SELECT id, key FROM projects WHERE key = ? COLLATE NOCASE AND merged_into IS NULL",
        )
        .bind(project.trim())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| Error::NotFound(format!("project {project:?}")))?;
        let task_row: Option<(String, String, String)> = match task {
            None => None,
            Some(r) => {
                let (k, n) = r
                    .trim()
                    .rsplit_once('-')
                    .and_then(|(k, n)| Some((k, n.parse::<i64>().ok()?)))
                    .ok_or_else(|| Error::Invalid(format!("task reference {r:?}")))?;
                if !k.eq_ignore_ascii_case(&key) {
                    return Err(Error::Invalid(format!("{r} is not a task of {key}")));
                }
                Some(
                    sqlx::query_as(
                        "SELECT id, ? || '-' || number, title FROM tasks \
                         WHERE project_id = ? AND number = ?",
                    )
                    .bind(&key)
                    .bind(&project_id)
                    .bind(n)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or_else(|| Error::NotFound(format!("task {r:?}")))?,
                )
            }
        };
        let now = self.clock.now();
        let p = Payload {
            kind: KIND_LEAD_ALERT.into(),
            project: key,
            task: task_row.as_ref().map(|t| t.1.clone()),
            title: task_row.as_ref().map(|t| t.2.clone()),
            questions: Vec::new(),
            alert: Some(alert.trim().to_string()),
            url: url.into(),
        };
        let id = new_id();
        sqlx::query(
            "INSERT INTO notifications (id, kind, project_id, task_id, payload, next_at, \
             created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(KIND_LEAD_ALERT)
        .bind(&project_id)
        .bind(task_row.as_ref().map(|t| &t.0))
        .bind(serde_json::to_string(&p).expect("payload serializes"))
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        Ok(id)
    }

    /// Pending notifications due now, oldest due first, at most `limit`.
    pub async fn due_notifications(&self, limit: i64) -> Result<Vec<Notification>> {
        let sql = format!(
            "{SELECT} WHERE n.state = 'pending' AND n.next_at <= ? \
             ORDER BY n.next_at, n.created_at, n.id LIMIT ?"
        );
        let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(self.clock.now())
            .bind(limit)
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter().map(Row::public).collect()
    }

    /// Every notification, newest first, at most `limit`: for tests and
    /// the admin.
    pub async fn notifications(&self, limit: i64) -> Result<Vec<Notification>> {
        let sql = format!("{SELECT} ORDER BY n.created_at DESC, n.id DESC LIMIT ?");
        let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(limit)
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter().map(Row::public).collect()
    }

    /// Failed notifications in projects `actor` can see that failed at or
    /// after `since`, newest first, at most `limit`: the inbox's list.
    pub async fn failed_notifications(
        &self,
        actor: &Actor,
        since: i64,
        limit: i64,
    ) -> Result<Vec<Notification>> {
        let mut qb = sqlx::QueryBuilder::new(format!(
            "{SELECT} WHERE n.state = 'failed' AND p.merged_into IS NULL AND n.failed_at >= "
        ));
        qb.push_bind(since);
        super::push_visible(&mut qb, actor, "p.customer_id");
        qb.push(" ORDER BY n.failed_at DESC, n.id DESC LIMIT ")
            .push_bind(limit);
        let rows: Vec<Row> = qb.build_query_as().fetch_all(&self.pool).await?;
        rows.into_iter().map(Row::public).collect()
    }

    /// Record a delivery attempt of a pending notification. `delivered` is
    /// every channel that has now taken it; `error` is None when every
    /// configured channel took it, which marks it sent. Otherwise the row
    /// is retried after the next delay of [`RETRY_DELAYS_MS`], or marked
    /// failed after the last. Returns the new state.
    pub async fn record_notification_attempt(
        &self,
        id: &str,
        delivered: &[String],
        error: Option<&str>,
    ) -> Result<String> {
        let mut tx = self.write_tx().await?;
        let attempts: i64 = sqlx::query_scalar(
            "SELECT attempts FROM notifications WHERE id = ? AND state = 'pending'",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| Error::NotFound(format!("pending notification {id:?}")))?;
        let attempts = attempts + 1;
        let now = self.clock.now();
        let delivered = serde_json::to_string(delivered).expect("strings serialize");
        let error = error.map(|e| excerpt(e, MAX_ERROR_CHARS));
        let state = match &error {
            None => {
                sqlx::query(
                    "UPDATE notifications SET state = 'sent', attempts = ?, delivered = ?, \
                     next_at = NULL, sent_at = ?, error = NULL WHERE id = ?",
                )
                .bind(attempts)
                .bind(&delivered)
                .bind(now)
                .bind(id)
                .execute(&mut *tx)
                .await?;
                "sent"
            }
            Some(e) => match RETRY_DELAYS_MS.get(attempts as usize - 1) {
                Some(delay) => {
                    sqlx::query(
                        "UPDATE notifications SET attempts = ?, delivered = ?, next_at = ?, \
                         error = ? WHERE id = ?",
                    )
                    .bind(attempts)
                    .bind(&delivered)
                    .bind(now + delay)
                    .bind(e)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                    "pending"
                }
                None => {
                    sqlx::query(
                        "UPDATE notifications SET state = 'failed', attempts = ?, \
                         delivered = ?, next_at = NULL, failed_at = ?, error = ? WHERE id = ?",
                    )
                    .bind(attempts)
                    .bind(&delivered)
                    .bind(now)
                    .bind(e)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                    "failed"
                }
            },
        };
        tx.commit().await?;
        Ok(state.to_string())
    }

    /// Mark every due pending notification `unsent`: the drain's step when
    /// no delivery is configured. Returns how many.
    pub async fn mark_due_notifications_unsent(&self) -> Result<u64> {
        Ok(sqlx::query(
            "UPDATE notifications SET state = 'unsent', next_at = NULL \
             WHERE state = 'pending' AND next_at <= ?",
        )
        .bind(self.clock.now())
        .execute(&self.pool)
        .await?
        .rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(n: usize) -> Payload {
        let mut p = Payload {
            kind: KIND_OWNER_QUESTION.into(),
            project: "AB".into(),
            task: Some("AB-1".into()),
            title: Some("t".into()),
            questions: (1..=n)
                .map(|i| PayloadQuestion {
                    id: format!("AB-1#q{i}"),
                    kind: default_kind(),
                    task: "AB-1".into(),
                    question: "q".into(),
                    options: vec!["a: A".into()],
                    recommendation: "a".into(),
                })
                .collect(),
            alert: None,
            url: String::new(),
        };
        p.set_url();
        p
    }

    #[test]
    fn url_points_at_the_one_question_or_the_inbox() {
        assert_eq!(payload(1).url, "/inbox#AB-1-q1");
        assert_eq!(payload(2).url, "/inbox");
    }

    #[test]
    fn render_prefixes_the_public_url_and_trims_to_minimal() {
        let p = payload(1);
        let full = p.render(Some("https://ab.example"), PayloadMode::Full);
        assert_eq!(full["url"], "https://ab.example/inbox#AB-1-q1");
        assert_eq!(full["questions"][0]["options"][0], "a: A");
        let min = p.render(None, PayloadMode::Minimal);
        let keys: Vec<&String> = min.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["kind", "project", "task", "url"]);
        assert_eq!(min["url"], "/inbox#AB-1-q1");
    }

    #[test]
    fn excerpt_cuts_on_characters() {
        assert_eq!(excerpt("  abc ", 3), "abc");
        assert_eq!(excerpt("éééé", 2), "éé…");
    }

    #[test]
    fn payload_mode_parses() {
        assert_eq!("full".parse(), Ok(PayloadMode::Full));
        assert_eq!("minimal".parse(), Ok(PayloadMode::Minimal));
        assert!("x".parse::<PayloadMode>().is_err());
    }
}
