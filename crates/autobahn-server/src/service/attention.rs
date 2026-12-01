//! Cross-project queries for a person or agent returning to the tracker:
//! `attention` (what is waiting on someone) and `catch_up` (what happened in
//! a window). Both read only projects the caller can see.

use schemars::JsonSchema;
use serde::Serialize;
use sqlx::{QueryBuilder, Sqlite};

use super::{Service, push_visible};
use crate::error::Result;
use crate::model::{Actor, ts};

/// The kinds of attention item, in the order `attention` returns them.
pub const ATTENTION_KINDS: [&str; 5] = [
    "review",
    "failed_attempt",
    "open_questions",
    "lease_expired",
    "blocked",
];

/// How far back a catch-up with no start time and no earlier catch-up looks.
pub const DEFAULT_CATCH_UP_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

const MAX_DETAIL_CHARS: usize = 2000;

/// Event kinds `catch_up` reports. Progress notes, lease renewals and doc
/// edits are left out: they are frequent and say little about what changed.
const CATCH_UP_KINDS: [&str; 9] = [
    "task_created",
    "task_claimed",
    "task_released",
    "task_completed",
    "task_updated",
    "handoff_written",
    "attempt_recorded",
    "attempt_reviewed",
    "lease_expired",
];

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AttentionItem {
    /// One of review, failed_attempt, open_questions, lease_expired, blocked.
    pub kind: String,
    pub project: String,
    /// Task reference such as "WEB-12".
    pub task: String,
    pub title: String,
    /// Why the task is waiting on a person.
    pub why: String,
    /// When it started waiting.
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub since: i64,
    /// For open_questions, the text of the "Open questions" section; for
    /// failed_attempt, the error. Truncated to 2000 characters.
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct HandoffSummary {
    /// First line of the handoff that is not a heading.
    pub title: String,
    /// The "Left to do" section, if the handoff has one.
    pub left_to_do: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct CatchUpEvent {
    pub id: i64,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub at: i64,
    pub actor: Option<String>,
    pub kind: String,
    pub project: Option<String>,
    pub task: Option<String>,
    pub task_title: Option<String>,
    /// Event payload. attempt_recorded carries the outcome, attempt_reviewed
    /// the verdict, task_updated the changed fields.
    #[sqlx(json)]
    pub data: serde_json::Value,
    /// For handoff_written, what the handoff says.
    #[sqlx(skip)]
    pub handoff: Option<HandoffSummary>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Holding {
    pub project: String,
    pub task: String,
    pub title: String,
    pub holder: String,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub lease_expires_at: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct CatchUp {
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub since: i64,
    /// "explicit", "last_catch_up" or "default_window" (the last 24 hours,
    /// used when the caller has never caught up).
    pub since_source: String,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub until: i64,
    /// Oldest first.
    pub events: Vec<CatchUpEvent>,
    /// True if the window held more events than `limit`; the rest are later
    /// than the last one returned.
    pub truncated: bool,
    /// Live leases in scope as of `until`.
    pub holding: Vec<Holding>,
}

#[derive(Debug, Default, Clone)]
pub struct CatchUpQuery {
    /// Start of the window. None means since the caller's last catch-up
    /// that also had no start time.
    pub since: Option<i64>,
    /// Project keys. Empty means every project the caller can see.
    pub projects: Vec<String>,
    /// Default 200, at most 1000.
    pub limit: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct Row {
    project: String,
    task: String,
    title: String,
    since: i64,
    extra: Option<String>,
}

fn clip(s: &str) -> String {
    s.chars().take(MAX_DETAIL_CHARS).collect()
}

/// The text under the markdown heading named `name` (case-insensitive,
/// optional trailing colon), up to the next heading of the same or a higher
/// level. None if there is no such heading.
pub(crate) fn section(body: &str, name: &str) -> Option<String> {
    let mut level = None;
    let mut out: Vec<&str> = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim_start();
        let hashes = trimmed.chars().take_while(|&c| c == '#').count();
        if hashes > 0 && trimmed[hashes..].starts_with(' ') {
            match level {
                Some(l) if hashes <= l => break,
                Some(_) => {}
                None => {
                    let text = trimmed[hashes..].trim().trim_end_matches(':').trim();
                    if text.eq_ignore_ascii_case(name) {
                        level = Some(hashes);
                    }
                    continue;
                }
            }
        }
        if level.is_some() {
            out.push(line);
        }
    }
    level.map(|_| out.join("\n").trim().to_string())
}

/// Whether section text says there is nothing in it.
fn is_blank_answer(text: &str) -> bool {
    text.lines()
        .map(|l| {
            l.trim()
                .trim_start_matches(['-', '*', '+', '•'])
                .trim()
                .trim_end_matches('.')
                .to_ascii_lowercase()
        })
        .all(|l| {
            matches!(
                l.as_str(),
                "" | "none" | "n/a" | "na" | "nothing" | "no open questions" | "no"
            )
        })
}

fn handoff_title(body: &str) -> String {
    let mut heading = None;
    for line in body.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line.starts_with('#') {
            heading.get_or_insert_with(|| line.trim_start_matches('#').trim().to_string());
        } else {
            return line.to_string();
        }
    }
    heading.unwrap_or_default()
}

const TASK_FROM: &str = " FROM tasks t JOIN projects p ON p.id = t.project_id";
const TASK_COLS: &str =
    "SELECT p.key AS project, p.key || '-' || t.number AS task, t.title AS title";

impl Service {
    /// Project ids for `keys`, checking visibility; None when `keys` is
    /// empty, meaning everything the caller can see.
    async fn scope_projects(&self, actor: &Actor, keys: &[String]) -> Result<Option<Vec<String>>> {
        if keys.is_empty() {
            return Ok(None);
        }
        let mut ids = Vec::new();
        for k in keys {
            ids.push(self.resolve_project(actor, k).await?.id);
        }
        Ok(Some(ids))
    }

    async fn rows(
        &self,
        actor: &Actor,
        projects: &Option<Vec<String>>,
        select: &str,
        cond: &str,
    ) -> Result<Vec<Row>> {
        let mut qb = QueryBuilder::<Sqlite>::new(select);
        qb.push(" WHERE ").push(cond);
        push_visible(&mut qb, actor, "p.customer_id");
        push_projects(&mut qb, projects, "t.project_id");
        Ok(qb.build_query_as().fetch_all(&self.pool).await?)
    }

    /// Everything waiting on a person, across the projects the caller can
    /// see (or just `project`). Ordered by kind in the order of
    /// [`ATTENTION_KINDS`], then oldest `since` first, then task reference.
    ///
    /// - `review`: tasks in state `review`; since is the task's last update.
    /// - `failed_attempt`: the task's newest attempt failed and no claim
    ///   followed it. The server records attempts only as succeeded or
    ///   failed, so a timed-out or canceled run appears here only if the
    ///   client recorded it as failed.
    /// - `open_questions`: the newest handoff of an open task has a
    ///   non-empty "Open questions" section.
    /// - `lease_expired`: an in_progress task whose lease ran out, either
    ///   not yet swept or swept back to ready with no claim since.
    /// - `blocked`: tasks in state `blocked`. The server has no separate
    ///   "blocked on a decision" state or tag, so every blocked task is listed.
    pub async fn attention(
        &self,
        actor: &Actor,
        project: Option<&str>,
    ) -> Result<Vec<AttentionItem>> {
        let keys: Vec<String> = project.map(str::to_string).into_iter().collect();
        let projects = self.scope_projects(actor, &keys).await?;
        let now = self.clock.now();
        let mut items: Vec<AttentionItem> = Vec::new();
        let open = "t.state NOT IN ('done', 'canceled')";

        let sel = format!("{TASK_COLS}, t.updated_at AS since, NULL AS extra{TASK_FROM}");
        for r in self
            .rows(actor, &projects, &sel, "t.state = 'review'")
            .await?
        {
            items.push(item(
                "review",
                r,
                "In review; waiting for a reviewer".into(),
                None,
            ));
        }

        let sel = format!(
            "{TASK_COLS}, a.created_at AS since, COALESCE(a.error, '') AS extra{TASK_FROM} \
             JOIN attempts a ON a.task_id = t.id"
        );
        let cond = format!(
            "{open} AND a.outcome = 'failed' \
             AND a.id = (SELECT a2.id FROM attempts a2 WHERE a2.task_id = t.id \
                         ORDER BY a2.created_at DESC, a2.rowid DESC LIMIT 1) \
             AND NOT EXISTS (SELECT 1 FROM events c WHERE c.task_id = t.id AND c.kind = 'task_claimed' \
                 AND c.id > COALESCE((SELECT MAX(r.id) FROM events r WHERE r.task_id = t.id \
                     AND r.kind = 'attempt_recorded' AND json_extract(r.data, '$.attempt_id') = a.id), 0))"
        );
        for r in self.rows(actor, &projects, &sel, &cond).await? {
            let detail = r.extra.as_deref().filter(|e| !e.is_empty()).map(clip);
            items.push(item(
                "failed_attempt",
                r,
                "The latest attempt failed and the task has not been redispatched".into(),
                detail,
            ));
        }

        let sel = format!(
            "{TASK_COLS}, h.created_at AS since, h.body AS extra{TASK_FROM} \
             JOIN handoffs h ON h.task_id = t.id"
        );
        let cond = format!(
            "{open} AND h.id = (SELECT h2.id FROM handoffs h2 WHERE h2.task_id = t.id \
             ORDER BY h2.created_at DESC, h2.id DESC LIMIT 1)"
        );
        for mut r in self.rows(actor, &projects, &sel, &cond).await? {
            let Some(text) = section(r.extra.as_deref().unwrap_or(""), "Open questions") else {
                continue;
            };
            if is_blank_answer(&text) {
                continue;
            }
            r.extra = None;
            items.push(item(
                "open_questions",
                r,
                "The latest handoff lists open questions".into(),
                Some(clip(&text)),
            ));
        }

        let sel = format!(
            "{TASK_COLS}, t.lease_expires_at AS since, ln.display AS extra{TASK_FROM} \
             JOIN actor_names ln ON ln.id = t.lease_actor_id"
        );
        let mut qb = QueryBuilder::<Sqlite>::new(&sel);
        qb.push(" WHERE t.state = 'in_progress' AND t.lease_expires_at <= ")
            .push_bind(now);
        push_visible(&mut qb, actor, "p.customer_id");
        push_projects(&mut qb, &projects, "t.project_id");
        let unswept: Vec<Row> = qb.build_query_as().fetch_all(&self.pool).await?;
        let sel = format!(
            "{TASK_COLS}, e.at AS since, json_extract(e.data, '$.holder') AS extra{TASK_FROM} \
             JOIN events e ON e.task_id = t.id"
        );
        let cond = "t.state = 'ready' AND e.kind = 'lease_expired' \
             AND json_extract(e.data, '$.state') = 'in_progress' \
             AND e.id = (SELECT MAX(x.id) FROM events x WHERE x.task_id = t.id AND x.kind = 'lease_expired') \
             AND NOT EXISTS (SELECT 1 FROM events c WHERE c.task_id = t.id \
                 AND c.kind = 'task_claimed' AND c.id > e.id)";
        let swept = self.rows(actor, &projects, &sel, cond).await?;
        for r in unswept.into_iter().chain(swept) {
            let who = r.extra.clone().unwrap_or_else(|| "its holder".into());
            items.push(item(
                "lease_expired",
                r,
                format!("The lease held by {who} expired while the task was in progress"),
                None,
            ));
        }

        let sel = format!("{TASK_COLS}, t.updated_at AS since, NULL AS extra{TASK_FROM}");
        for r in self
            .rows(actor, &projects, &sel, "t.state = 'blocked'")
            .await?
        {
            items.push(item("blocked", r, "Blocked".into(), None));
        }

        let rank = |k: &str| {
            ATTENTION_KINDS
                .iter()
                .position(|x| *x == k)
                .unwrap_or(usize::MAX)
        };
        items.sort_by(|a, b| {
            (rank(&a.kind), a.since, &a.task).cmp(&(rank(&b.kind), b.since, &b.task))
        });
        Ok(items)
    }

    /// Events in a window for `q.projects` (all visible projects if empty),
    /// oldest first, plus who holds which task now. A call with no
    /// `q.since` starts at the caller's previous such call and records this
    /// one as the new mark; a call with `since` leaves the mark alone. If
    /// the result is truncated the mark moves only to just before the last
    /// returned event, so the next call may repeat events from that
    /// millisecond but loses none.
    pub async fn catch_up(&self, actor: &Actor, q: &CatchUpQuery) -> Result<CatchUp> {
        let projects = self.scope_projects(actor, &q.projects).await?;
        let until = self.clock.now();
        let (since, since_source) = match q.since {
            Some(s) => (s, "explicit"),
            None => {
                let mark: Option<i64> =
                    sqlx::query_scalar("SELECT at FROM catchup_marks WHERE actor_id = ?")
                        .bind(&actor.id)
                        .fetch_optional(&self.pool)
                        .await?;
                match mark {
                    Some(m) => (m, "last_catch_up"),
                    None => (until - DEFAULT_CATCH_UP_WINDOW_MS, "default_window"),
                }
            }
        };
        let limit = q.limit.unwrap_or(200).clamp(1, 1000);

        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT e.id, e.at, an.display AS actor, e.kind, p.key AS project, \
             CASE WHEN t.id IS NULL THEN NULL ELSE p.key || '-' || t.number END AS task, \
             t.title AS task_title, e.data \
             FROM events e LEFT JOIN actor_names an ON an.id = e.actor_id \
             LEFT JOIN tasks t ON t.id = e.task_id \
             LEFT JOIN projects p ON p.id = COALESCE(t.project_id, e.project_id) \
             WHERE e.at > ",
        );
        qb.push_bind(since).push(" AND e.at <= ").push_bind(until);
        qb.push(" AND e.kind IN (");
        let mut sep = qb.separated(", ");
        for k in CATCH_UP_KINDS {
            sep.push_bind(k);
        }
        qb.push(")");
        push_visible(&mut qb, actor, "e.customer_id");
        push_projects(&mut qb, &projects, "COALESCE(t.project_id, e.project_id)");
        qb.push(" ORDER BY e.id ASC LIMIT ").push_bind(limit + 1);
        let mut events: Vec<CatchUpEvent> = qb.build_query_as().fetch_all(&self.pool).await?;
        let truncated = events.len() as i64 > limit;
        events.truncate(limit as usize);

        for ev in &mut events {
            if ev.kind != "handoff_written" {
                continue;
            }
            let Some(id) = ev.data.get("handoff_id").and_then(|v| v.as_str()) else {
                continue;
            };
            let body: Option<String> = sqlx::query_scalar("SELECT body FROM handoffs WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
            ev.handoff = body.map(|b| HandoffSummary {
                title: handoff_title(&b),
                left_to_do: section(&b, "Left to do").map(|s| clip(&s)),
            });
        }

        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT p.key AS project, p.key || '-' || t.number AS task, t.title AS title, \
             ln.display AS holder, t.lease_expires_at AS lease_expires_at \
             FROM tasks t JOIN projects p ON p.id = t.project_id \
             JOIN actor_names ln ON ln.id = t.lease_actor_id \
             WHERE t.lease_expires_at > ",
        );
        qb.push_bind(until);
        push_visible(&mut qb, actor, "p.customer_id");
        push_projects(&mut qb, &projects, "t.project_id");
        qb.push(" ORDER BY p.key, t.number");
        let holding: Vec<Holding> = qb.build_query_as().fetch_all(&self.pool).await?;

        if q.since.is_none() {
            let mark = match (truncated, events.last()) {
                (true, Some(last)) => last.at - 1,
                _ => until,
            };
            sqlx::query(
                "INSERT INTO catchup_marks (actor_id, at) VALUES (?, ?) \
                 ON CONFLICT (actor_id) DO UPDATE SET at = excluded.at",
            )
            .bind(&actor.id)
            .bind(mark)
            .execute(&self.pool)
            .await?;
        }

        Ok(CatchUp {
            since,
            since_source: since_source.into(),
            until,
            events,
            truncated,
            holding,
        })
    }
}

fn push_projects(qb: &mut QueryBuilder<Sqlite>, projects: &Option<Vec<String>>, col: &str) {
    if let Some(ids) = projects {
        qb.push(" AND ").push(col).push(" IN (");
        let mut sep = qb.separated(", ");
        for id in ids {
            sep.push_bind(id.clone());
        }
        qb.push(")");
    }
}

fn item(kind: &str, r: Row, why: String, detail: Option<String>) -> AttentionItem {
    AttentionItem {
        kind: kind.into(),
        project: r.project,
        task: r.task,
        title: r.title,
        why,
        since: r.since,
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn section_stops_at_next_heading_of_same_level() {
        let b = "## Goal\nx\n\n## Open questions\n- a\n- b\n\n## How to verify\nrun it\n";
        assert_eq!(section(b, "open questions").as_deref(), Some("- a\n- b"));
        assert_eq!(section(b, "Left to do"), None);
    }

    #[test]
    fn section_keeps_subheadings_and_allows_colon() {
        let b = "# Open questions:\n### sub\ntext\n# Next\n";
        assert_eq!(
            section(b, "Open questions").as_deref(),
            Some("### sub\ntext")
        );
    }

    #[test]
    fn blank_answers() {
        assert!(is_blank_answer(""));
        assert!(is_blank_answer("None."));
        assert!(is_blank_answer("- none"));
        assert!(!is_blank_answer("- should we keep X?"));
    }

    #[test]
    fn title_is_first_non_heading_line() {
        assert_eq!(
            handoff_title("## Goal\n\nAdd the thing\nmore"),
            "Add the thing"
        );
        assert_eq!(handoff_title("## Goal\n"), "Goal");
    }
}
