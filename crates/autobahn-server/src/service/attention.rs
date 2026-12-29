//! Cross-project queries for a person or agent returning to the tracker:
//! `attention` (what is waiting on someone) and `catch_up` (what happened in
//! a window). Both read only projects the caller can see.

use schemars::JsonSchema;
use serde::Serialize;
use sqlx::{QueryBuilder, Sqlite};

use super::{OPEN_FLAG, Service, push_visible};
use crate::error::Result;
use crate::model::{Actor, ts};
use autobahn_types::markdown::{atx_heading, section};

/// The kinds of attention item, in the order `attention` returns them.
pub const ATTENTION_KINDS: [&str; 10] = [
    "review",
    "failed_attempt",
    "open_questions",
    "lease_expired",
    "blocked",
    "proposed",
    "proposed_memory",
    "owner_rules_over_cap",
    "stale_owner_memories",
    "memory_activated",
];

/// The kinds `attention` leaves out for a project whose `lead.enabled` is
/// true (AB-3790): work an unattended lead handles without the owner. A task
/// in review is lead demand (`lead_demand`'s `review` reason summons a
/// lead). For a task in review, the reviewing lead answers a handoff's open
/// questions, passes them to the next worker or escalates them to the owner;
/// for a task in any other state no lead starts because of the question, and
/// it stays in the latest handoff until someone picks the task up. Every
/// other kind pages in every project: no lead starts for a failed attempt or
/// an expired lease, and an unattended lead dispatches only a task that a
/// handoff names or its own review filed, and does not accept a proposed task
/// that needs an owner.
pub const LEAD_HANDLED_KINDS: [&str; 2] = ["review", "open_questions"];

/// How far back a catch-up with no start time and no earlier catch-up looks.
pub const DEFAULT_CATCH_UP_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

const MAX_DETAIL_CHARS: usize = 2000;

/// Event kinds `catch_up` reports. `progress`, `lease_renewed`,
/// `customer_created`, `training_opt_in_changed`, `training_changed`,
/// `model_changed` and `group_jobs_added` are left out. Progress notes and
/// renewals are frequent and say little about what changed.
/// `group_jobs_added` repeats what `get_group` shows. The other four record
/// account, data-retention and attempt-label changes that no task or doc
/// depends on; `get_project` reports a project's effective training setting.
const CATCH_UP_KINDS: [&str; 32] = [
    "project_created",
    "project_updated",
    "project_renamed",
    "project_merged",
    "workstream_created",
    "workstream_updated",
    "doc_written",
    "journal_synced",
    "task_created",
    "task_claimed",
    "task_released",
    "task_completed",
    "task_updated",
    "task_accepted",
    "handoff_written",
    "attempt_recorded",
    "attempt_reviewed",
    "lease_expired",
    "lease_broken",
    "group_created",
    "group_abandoned",
    "attempt_selected",
    "lead_claimed",
    "lead_released",
    "lead_expired",
    "lead_forced",
    "lead_alert_raised",
    "lead_alert_cleared",
    "owner_question_asked",
    "owner_answered",
    "owner_answer_applied",
    "owner_question_withdrawn",
];

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct AttentionItem {
    /// One of review, failed_attempt, open_questions, lease_expired, blocked,
    /// proposed, proposed_memory, owner_rules_over_cap, stale_owner_memories,
    /// memory_activated.
    pub kind: String,
    /// Empty (omitted in JSON) for memories that belong to no one project.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project: String,
    /// Task reference such as "WEB-12". Empty (omitted in JSON) for the
    /// kinds about memories.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub task: String,
    pub title: String,
    /// Why it is waiting on a person.
    pub why: String,
    /// When it started waiting.
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub since: i64,
    /// For open_questions, the text of the "Open questions" section; for
    /// failed_attempt, the error. Truncated to 2000 characters.
    pub detail: Option<String>,
    /// Ids of the memories the item is about, for `get_memory`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub memories: Vec<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct HandoffSummary {
    /// First non-blank line of the handoff that is not a `#` heading, trimmed;
    /// if every non-blank line is a heading, the text of the first heading that
    /// has text, else empty.
    pub title: String,
    /// The "Left to do" section, if the handoff has one.
    pub left_to_do: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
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
    pub data: serde_json::Value,
    /// For handoff_written, what the handoff says.
    pub handoff: Option<HandoffSummary>,
}

#[derive(sqlx::FromRow)]
struct EventRow {
    id: i64,
    at: i64,
    actor: Option<String>,
    kind: String,
    project: Option<String>,
    task: Option<String>,
    task_title: Option<String>,
    #[sqlx(json)]
    data: serde_json::Value,
    handoff_body: Option<String>,
}

impl From<EventRow> for CatchUpEvent {
    fn from(r: EventRow) -> Self {
        let handoff = r.handoff_body.map(|b| HandoffSummary {
            title: handoff_title(&b),
            left_to_do: section(&b, "Left to do").map(|s| clip(&s)),
        });
        CatchUpEvent {
            id: r.id,
            at: r.at,
            actor: r.actor,
            kind: r.kind,
            project: r.project,
            task: r.task,
            task_title: r.task_title,
            data: r.data,
            handoff,
        }
    }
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
    /// Start of the window as a time. Set for an explicit `since` and for the
    /// default 24-hour window; absent when the window starts at the caller's
    /// last catch-up or at `after_event`, which are positions in the event
    /// log, not times.
    #[serde(serialize_with = "ts::ser_opt")]
    #[schemars(with = "Option<String>")]
    pub since: Option<i64>,
    /// "explicit", "last_catch_up", "default_window" (the last 24 hours,
    /// used when the caller has never caught up) or "after_event" (only
    /// `after_event` was given).
    pub since_source: String,
    /// The newest event id read in this call's transaction, or the last
    /// returned event's id if `truncated`. A call that moves the mark sets
    /// it to this value.
    pub through_event: i64,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub until: i64,
    /// Oldest first.
    pub events: Vec<CatchUpEvent>,
    /// True if the window held more events than `limit`; the rest have
    /// larger ids than the last one returned. A call without `since` or
    /// `after_event` over all projects continues from the mark; any other
    /// call continues by repeating it with `after_event` set to the last id.
    pub truncated: bool,
    /// Live leases in scope as of `until`.
    pub holding: Vec<Holding>,
}

#[derive(Debug, Default, Clone)]
pub struct CatchUpQuery {
    /// Start of the window. None, with `after_event` also None, starts at
    /// the caller's mark.
    pub since: Option<i64>,
    /// Only events with an id above this, such as the last event of a
    /// truncated result. Neither reads nor moves the mark.
    pub after_event: Option<i64>,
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

/// Whether section text says there is nothing in it: every line is empty or
/// starts with "none", "nothing", "n/a", "no questions" or "no open
/// questions", or is "no", followed by the end of the line or a
/// non-alphanumeric character. List markers (`-*+•`, `1.`, `1)`), `_`,
/// parentheses and a trailing '.' are ignored. A line such as "None of the
/// options work; which?" counts as blank (false negative).
pub(crate) fn is_blank_answer(text: &str) -> bool {
    const BLANK: [&str; 5] = [
        "none",
        "nothing",
        "n/a",
        "no questions",
        "no open questions",
    ];
    text.lines().all(|l| {
        let l = l.trim();
        // A numbered list marker: digits followed by '.' or ')'.
        let digits = l.chars().take_while(char::is_ascii_digit).count();
        let l = match l[digits..].chars().next() {
            Some('.' | ')') if digits > 0 => &l[digits + 1..],
            _ => l,
        };
        let l = l
            .trim_matches(|c: char| "-*+•_()".contains(c) || c.is_whitespace())
            .trim_end_matches('.')
            .trim()
            .to_ascii_lowercase();
        l.is_empty()
            || l == "no"
            || BLANK.iter().any(|b| {
                l.strip_prefix(b)
                    .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric()))
            })
    })
}

/// The first non-blank line that is not a heading, trimmed. If every non-blank
/// line is a heading, the text of the first heading that has text; else empty.
fn handoff_title(body: &str) -> String {
    let mut heading = None;
    for line in body.lines().filter(|l| !l.trim().is_empty()) {
        match atx_heading(line) {
            Some((_, text)) => {
                if heading.is_none() && !text.is_empty() {
                    heading = Some(text.to_string());
                }
            }
            None => return line.trim().to_string(),
        }
    }
    heading.unwrap_or_default()
}

const TASK_FROM: &str = " FROM tasks t JOIN projects p ON p.id = t.project_id";

/// SQL over a task's project `p`: lead placement is off, so the kinds in
/// [`LEAD_HANDLED_KINDS`] page the person, who is the only reviewer and
/// triager there.
const LEADS_OFF: &str = "NOT p.lead_enabled";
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

    /// The tasks carrying `label` that are not done, canceled or blocked,
    /// across the projects the caller can see, as (project key, task
    /// reference) pairs. The web overview calls it with `needs-owner` to count
    /// the owner decisions behind its "Needs you" badge; a blocked task waits
    /// on something else, so the owner cannot act on it yet. One query;
    /// `attention` does not use it.
    pub async fn open_tasks_labelled(
        &self,
        actor: &Actor,
        label: &str,
    ) -> Result<Vec<(String, String)>> {
        let sel = "SELECT p.key, p.key || '-' || t.number FROM tasks t \
                   JOIN projects p ON p.id = t.project_id \
                   WHERE t.state NOT IN ('done', 'canceled', 'blocked') \
                   AND EXISTS (SELECT 1 FROM task_labels l \
                   WHERE l.task_id = t.id AND l.label = ";
        let mut qb = QueryBuilder::<Sqlite>::new(sel);
        qb.push_bind(label.to_string()).push(")");
        push_visible(&mut qb, actor, "p.customer_id");
        Ok(qb.build_query_as().fetch_all(&self.pool).await?)
    }

    /// The refs (`KEY-N`) of every proposed task `actor` can see, open or
    /// declined. The web `/activity` page hides their events.
    pub async fn proposed_task_refs(&self, actor: &Actor) -> Result<Vec<String>> {
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT p.key || '-' || t.number FROM tasks t \
             JOIN projects p ON p.id = t.project_id WHERE t.proposed = 1",
        );
        push_visible(&mut qb, actor, "p.customer_id");
        Ok(qb.build_query_scalar().fetch_all(&self.pool).await?)
    }

    /// Everything waiting on a person, across the projects the caller can
    /// see (or just `project`). Ordered by kind in the order of
    /// [`ATTENTION_KINDS`], then oldest `since` first, then task reference.
    ///
    /// For a project whose `lead.enabled` is true (the default) the kinds in
    /// [`LEAD_HANDLED_KINDS`] are left out: the leads service handles them
    /// without the owner. Tasks in review stay in `lead_demand`,
    /// `project_brief` and `search_tasks`; open questions stay in the task's
    /// latest handoff (`get_task`, `list_handoffs`), and for a task not in
    /// review no lead starts because of them. With `lead.enabled`
    /// false every kind is listed.
    ///
    /// - `review`: tasks in state `review`; since is the task's last update.
    /// - `failed_attempt`: the task is open, no claim followed the
    ///   `attempt_recorded` event of its newest failed attempt, and no lease
    ///   is live. The server records attempts only as succeeded or failed,
    ///   so a timed-out or canceled run appears here only if the client
    ///   recorded it as failed.
    /// - `open_questions`: the newest handoff of an open task has a
    ///   non-empty "Open questions" section.
    /// - `lease_expired`: an in_progress task whose lease ran out, either
    ///   not yet swept or swept to ready (the event's `to`, or no `to` in an
    ///   event recorded before it existed) and still ready with no claim
    ///   since. A review claim swept back to review is listed under
    ///   `review`.
    /// - `blocked`: tasks in state `blocked` whose `blocked_on` is `person`
    ///   or unset. A task blocked on `external` (a machine or the clock, such
    ///   as a parked experiment) is left out; `project_brief` and
    ///   `search_tasks` still show it.
    /// - `proposed`: open tasks created by a held actor and not yet accepted;
    ///   since is the task's creation, and `why` names the creator. A
    ///   declined (canceled) proposed task is not listed, nor is a research
    ///   flag (`OPEN_FLAG`: labelled `research-flag`, created by an actor
    ///   with `files_flags` on, and with a title, body, acceptance and labels
    ///   that no other actor has changed).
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
        let cond = format!("t.state = 'review' AND {LEADS_OFF}");
        for r in self.rows(actor, &projects, &sel, &cond).await? {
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
        // The events do not say which run an attempt belongs to, so an
        // attempt uploaded late (after the next claim) is counted from its
        // upload. The live-lease condition keeps a task that someone holds
        // off the list.
        let cond = format!(
            "{open} AND a.outcome = 'failed' \
             AND a.id = (SELECT a2.id FROM attempts a2 WHERE a2.task_id = t.id \
                         AND a2.outcome = 'failed' \
                         ORDER BY a2.rowid DESC LIMIT 1) \
             AND NOT EXISTS (SELECT 1 FROM events c WHERE c.task_id = t.id \
                 AND c.kind = 'task_claimed' \
                 AND c.id > COALESCE((SELECT MAX(r.id) FROM events r WHERE r.task_id = t.id \
                     AND r.kind = 'attempt_recorded' \
                     AND json_extract(r.data, '$.attempt_id') = a.id), 0)) \
             AND NOT (t.lease_actor_id IS NOT NULL AND t.lease_expires_at > {now})"
        );
        for r in self.rows(actor, &projects, &sel, &cond).await? {
            let detail = r.extra.as_deref().filter(|e| !e.is_empty()).map(clip);
            items.push(item(
                "failed_attempt",
                r,
                "Its newest failed attempt was not followed by a claim".into(),
                detail,
            ));
        }

        let sel = format!(
            "{TASK_COLS}, h.created_at AS since, h.body AS extra{TASK_FROM} \
             JOIN handoffs h ON h.task_id = t.id"
        );
        let cond = format!(
            "{open} AND {LEADS_OFF} \
             AND h.id = (SELECT h2.id FROM handoffs h2 WHERE h2.task_id = t.id \
             AND h2.group_id IS NULL ORDER BY h2.created_at DESC, h2.id DESC LIMIT 1)"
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
             AND COALESCE(json_extract(e.data, '$.to'), 'ready') = 'ready' \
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
            .rows(
                actor,
                &projects,
                &sel,
                "t.state = 'blocked' AND COALESCE(t.blocked_on, 'person') <> 'external'",
            )
            .await?
        {
            items.push(item("blocked", r, "Blocked".into(), None));
        }

        let sel = format!(
            "{TASK_COLS}, t.created_at AS since, cn.display AS extra{TASK_FROM} \
             JOIN actor_names cn ON cn.id = t.created_by"
        );
        // Research flags are counted in the brief's inbox and on the Inbox
        // page, not listed one by one: a research run files hundreds.
        let cond = format!("t.proposed = 1 AND {open} AND NOT {OPEN_FLAG}");
        for r in self.rows(actor, &projects, &sel, &cond).await? {
            let who = r.extra.clone().unwrap_or_else(|| "a held actor".into());
            items.push(item(
                "proposed",
                r,
                format!("Proposed by {who}; waiting for a trusted actor to accept or decline it"),
                None,
            ));
        }

        items.extend(self.memory_attention(actor, projects.as_deref()).await?);

        let rank = |k: &str| {
            ATTENTION_KINDS
                .iter()
                .position(|x| *x == k)
                .unwrap_or(usize::MAX)
        };
        items.sort_by(|a, b| {
            let key = |i: &AttentionItem| (rank(&i.kind), i.since);
            key(a)
                .cmp(&key(b))
                .then_with(|| a.task.cmp(&b.task))
                .then_with(|| a.memories.cmp(&b.memories))
        });
        Ok(items)
    }

    /// Events for `q.projects` (all visible projects if empty), oldest
    /// first, plus who holds which task now.
    ///
    /// The window is chosen by `q.since` and `q.after_event`:
    /// - either given: events after the time and above the id, and the
    ///   caller's mark is neither read nor moved;
    /// - neither, with a mark: events with an id above the caller's mark;
    /// - neither, no mark: the last 24 hours.
    ///
    /// A call with neither that covers every visible project (no
    /// `q.projects`) moves the mark: to the last returned event's id if the
    /// result is truncated, otherwise to the newest event id read in the same
    /// transaction as the query. A call naming projects leaves the mark, so a
    /// later all-projects call still sees what the narrower call skipped.
    /// Event ids are assigned in commit order (writes are serialised), so
    /// paging by id repeats nothing and loses nothing, including events in
    /// the same millisecond.
    pub async fn catch_up(&self, actor: &Actor, q: &CatchUpQuery) -> Result<CatchUp> {
        let projects = self.scope_projects(actor, &q.projects).await?;
        let limit = q.limit.unwrap_or(200).clamp(1, 1000);
        let explicit = q.since.is_some() || q.after_event.is_some();
        let moves_mark = !explicit && projects.is_none();

        let mut tx = self.pool.begin().await?;
        let until = self.clock.now();
        let max_id: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM events")
            .fetch_one(&mut *tx)
            .await?;
        let (since, since_source, after_id) = match (q.since, q.after_event) {
            (Some(s), after) => (Some(s), "explicit", after),
            (None, Some(after)) => (None, "after_event", Some(after)),
            (None, None) => {
                let mark: Option<i64> =
                    sqlx::query_scalar("SELECT event_id FROM catchup_marks WHERE actor_id = ?")
                        .bind(&actor.id)
                        .fetch_optional(&mut *tx)
                        .await?;
                match mark {
                    Some(m) => (None, "last_catch_up", Some(m)),
                    None => (
                        Some(until - DEFAULT_CATCH_UP_WINDOW_MS),
                        "default_window",
                        None,
                    ),
                }
            }
        };

        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT e.id, e.at, an.display AS actor, e.kind, p.key AS project, \
             CASE WHEN t.id IS NULL THEN NULL ELSE p.key || '-' || t.number END AS task, \
             t.title AS task_title, e.data, h.body AS handoff_body \
             FROM events e LEFT JOIN actor_names an ON an.id = e.actor_id \
             LEFT JOIN tasks t ON t.id = e.task_id \
             LEFT JOIN projects p ON p.id = COALESCE(t.project_id, e.project_id) \
             LEFT JOIN handoffs h ON e.kind = 'handoff_written' \
                 AND h.id = json_extract(e.data, '$.handoff_id') \
             WHERE e.id <= ",
        );
        qb.push_bind(max_id);
        if let Some(s) = since {
            qb.push(" AND e.at > ").push_bind(s);
        }
        if let Some(id) = after_id {
            qb.push(" AND e.id > ").push_bind(id);
        }
        qb.push(" AND e.kind IN (");
        let mut sep = qb.separated(", ");
        for k in CATCH_UP_KINDS {
            sep.push_bind(k);
        }
        qb.push(")");
        push_visible(&mut qb, actor, "e.customer_id");
        push_projects(&mut qb, &projects, "COALESCE(t.project_id, e.project_id)");
        if projects.is_none() {
            // What is left of a merged project is in no listing, so a
            // catch-up over every project leaves out the events that stay on
            // its row (its own creation, updates, renames and training
            // changes); naming its `_MERGED` key still reads them.
            qb.push(" AND (p.id IS NULL OR p.merged_into IS NULL)");
        }
        qb.push(" ORDER BY e.id ASC LIMIT ").push_bind(limit + 1);
        let mut rows: Vec<EventRow> = qb.build_query_as().fetch_all(&mut *tx).await?;
        let truncated = rows.len() as i64 > limit;
        rows.truncate(limit as usize);
        let events: Vec<CatchUpEvent> = rows.into_iter().map(Into::into).collect();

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
        let holding: Vec<Holding> = qb.build_query_as().fetch_all(&mut *tx).await?;
        tx.commit().await?;

        let through_event = match (truncated, events.last()) {
            (true, Some(last)) => last.id,
            _ => max_id,
        };
        // MAX: a concurrent call by the same actor that read a newer
        // snapshot may already have moved the mark further.
        if moves_mark {
            sqlx::query(
                "INSERT INTO catchup_marks (actor_id, event_id) VALUES (?, ?) \
                 ON CONFLICT (actor_id) DO UPDATE \
                 SET event_id = MAX(event_id, excluded.event_id)",
            )
            .bind(&actor.id)
            .bind(through_event)
            .execute(&self.pool)
            .await?;
        }

        Ok(CatchUp {
            since,
            since_source: since_source.into(),
            through_event,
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
        memories: Vec::new(),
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
        assert!(is_blank_answer("No."));
        assert!(!is_blank_answer("Not yet: which?"));
        assert!(is_blank_answer("- none"));
        assert!(!is_blank_answer("- should we keep X?"));
        for t in [
            "None so far.",
            "_None._",
            "*None*",
            "(none)",
            "None; everything was decided above.",
            "No questions.",
            "Nothing open.",
            "None at this time.",
            "- N/A",
            "None\n\nNothing",
            "1. None",
            "2) n/a",
        ] {
            assert!(is_blank_answer(t), "{t}");
        }
        for t in [
            "Nonetheless, which?",
            "Notable: should we?",
            "None\nShould we keep X?",
            "1. Should we keep X?",
            "2024 plan?",
        ] {
            assert!(!is_blank_answer(t), "{t}");
        }
        // Known false negative: a sentence that starts with "None".
        assert!(is_blank_answer("None of the options work; which?"));
    }

    #[test]
    fn bold_label_starts_a_section() {
        let b = "Done\n\n**Open questions:**\n- keep X?\n\n**How to verify:**\nrun\n";
        assert_eq!(section(b, "Open questions").as_deref(), Some("- keep X?"));
        let b = "**Open questions**:\nnone\n## Next\n";
        assert_eq!(section(b, "open questions").as_deref(), Some("none"));
        let b = "**Open questions:** keep the old API?\n- and Y?\n**Next:** x\n";
        assert_eq!(
            section(b, "Open questions").as_deref(),
            Some("keep the old API?\n- and Y?")
        );
        assert_eq!(section("***\n**\n", "Open questions"), None);
        // A `#` heading wins over an earlier bold mention.
        let b = "## Decisions\n**Open questions** from before were answered.\n\
                 ## Open questions\nNone\n";
        assert_eq!(section(b, "Open questions").as_deref(), Some("None"));
        let b = "## Done\n**Open questions:** resolved.\n## Open questions\n- Ship?\n";
        assert_eq!(section(b, "Open questions").as_deref(), Some("- Ship?"));
        // A heading inside a fenced code block does not count.
        let b = "## Goal\n```\n## Open questions\nfake\n```\n## Open questions\nreal\n";
        assert_eq!(section(b, "Open questions").as_deref(), Some("real"));
        let b = "## Open questions\n```\n# not a heading\n```\n## Next\n";
        assert_eq!(
            section(b, "Open questions").as_deref(),
            Some("```\n# not a heading\n```")
        );
        // A `~~~` line does not close a ``` fence; a four-backtick fence
        // holds a three-backtick one; indented four spaces is not a fence;
        // inline triple backticks do not open one.
        let b = "```\n~~~\n## Open questions\nfake\n```\n## Open questions\nreal\n";
        assert_eq!(section(b, "Open questions").as_deref(), Some("real"));
        let b = "````\n```\n## Open questions\nfake\n```\n````\n## Open questions\nreal\n";
        assert_eq!(section(b, "Open questions").as_deref(), Some("real"));
        let b = "~~~\n## Open questions\nfake\n~~~\n## Open questions\nreal\n";
        assert_eq!(section(b, "Open questions").as_deref(), Some("real"));
        let b = "    ```\n## Open questions\nreal\n";
        assert_eq!(section(b, "Open questions").as_deref(), Some("real"));
        let b = "```cargo test``` passed.\n## Open questions\nreal\n";
        assert_eq!(section(b, "Open questions").as_deref(), Some("real"));
        // A fence line with text after the run does not close the fence.
        let b = "```\n``` x\n## Open questions\nfake\n```\n## Open questions\nreal\n";
        assert_eq!(section(b, "Open questions").as_deref(), Some("real"));
        // A closing `#` sequence and a tab after the hashes are allowed.
        let b = "## Open questions ##\n- q?\n## Next\n";
        assert_eq!(section(b, "Open questions").as_deref(), Some("- q?"));
        let b = "##\tOpen questions\n- q?\n";
        assert_eq!(section(b, "Open questions").as_deref(), Some("- q?"));
        assert_eq!(section("## C# ##\nx\n", "C#").as_deref(), Some("x"));
        assert_eq!(section("## C#\nx\n", "C#").as_deref(), Some("x"));
        let b = "## Open questions\t#\n- q?\n";
        assert_eq!(section(b, "Open questions").as_deref(), Some("- q?"));
        // An indented bold label is not a label.
        assert_eq!(
            section("    **Open questions:** x\n", "Open questions"),
            None
        );
        // An indented heading-like line is code and does not end the section.
        let b = "## Open questions\n    # not a heading\n- q?\n";
        assert_eq!(
            section(b, "Open questions").as_deref(),
            Some("# not a heading\n- q?")
        );
        let b = "## Open questions\n\t# not a heading\n- q?\n";
        assert_eq!(
            section(b, "Open questions").as_deref(),
            Some("# not a heading\n- q?")
        );
        // Without a colon, bold text followed by a sentence is not a label.
        assert_eq!(
            section("**Open questions** were all answered.\n", "Open questions"),
            None
        );
    }

    #[test]
    fn title_is_first_non_heading_line() {
        assert_eq!(
            handoff_title("## Goal\n\nAdd the thing\nmore"),
            "Add the thing"
        );
        assert_eq!(handoff_title("## Goal\n"), "Goal");
        assert_eq!(handoff_title("#42 is fixed\nmore"), "#42 is fixed");
        assert_eq!(handoff_title("# \nGoal text"), "Goal text");
    }

    #[test]
    fn title_skips_empty_headings() {
        assert_eq!(handoff_title("# \n## Goal\n"), "Goal");
        assert_eq!(handoff_title("#\n##\n###\n"), "");
        assert_eq!(handoff_title("# A\n## B\n"), "A");
    }

    #[test]
    fn title_strips_closing_hashes() {
        assert_eq!(handoff_title("## Goal ##\n"), "Goal");
        assert_eq!(handoff_title("## Goal ##  \n"), "Goal");
        assert_eq!(handoff_title("## ##\n# T\n"), "T");
    }

    #[test]
    fn up_to_three_spaces_of_indent_is_a_heading() {
        assert_eq!(handoff_title("    # indented\nx"), "# indented");
        assert_eq!(handoff_title("   # Goal\nx"), "x");
        assert_eq!(section("   ## A\none\n## B\n", "A").as_deref(), Some("one"));
    }

    #[test]
    fn bare_hashes_line_ends_a_section() {
        assert_eq!(
            section("## A\none\n##\ntwo\n## B\n", "A").as_deref(),
            Some("one")
        );
    }
}
