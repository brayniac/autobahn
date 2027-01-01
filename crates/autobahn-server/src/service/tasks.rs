//! Tasks and task leases.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::json;
use sqlx::{QueryBuilder, Sqlite, SqliteConnection};

use super::groups::{
    SlotClaim, after_lease_cleared, check_slot_claim, fill_slot, group_claim_conflict, live_group,
    refuse_done, release_slot,
};
use super::handoffs::{
    Body, agent_json, insert_handoff, newest_claim_session, slot_job, validate_agent,
};
use super::memories;
use super::projects::{ProjectRef, push_key_match, refuse_merged};
use super::workstreams::{normalize_labels, normalize_slug, set_labels};
use super::{EventScope, OPEN_PROPOSED, Service, fts_query, new_id, push_visible};
use crate::error::{Error, Result};
use crate::model::{
    Actor, AgentInfo, JobOutcome, NewHandoff, Task, TaskDetail, TaskState, session_id, ts,
};

/// The select of every task read, with `$text` for the `body` and
/// `acceptance` columns.
macro_rules! task_select {
    ($text:literal) => {
        concat!(
            "SELECT p.key || '-' || t.number AS ref, t.id, t.project_id, p.customer_id, \
    p.key AS project, t.title, ",
            $text,
            ", t.state, t.priority, \
    an.display AS assignee, w.slug AS workstream, \
    (SELECT json_group_array(label) FROM (SELECT label FROM task_labels l WHERE l.task_id = t.id ORDER BY label)) AS labels, \
    ln.display AS lease_holder, t.lease_actor_id, t.lease_expires_at, t.lease_session_id, \
    CASE WHEN t.state = 'in_progress' THEN t.in_progress_from END AS in_progress_from, t.blocked_on, \
    cn.display AS created_by, t.proposed, t.created_at, t.updated_at \
    FROM tasks t JOIN projects p ON p.id = t.project_id \
    LEFT JOIN actor_names an ON an.id = t.assignee_actor_id \
    LEFT JOIN workstreams w ON w.id = t.workstream_id \
    LEFT JOIN actor_names ln ON ln.id = t.lease_actor_id \
    JOIN actor_names cn ON cn.id = t.created_by \
    WHERE 1=1"
        )
    };
}

const TASK_SELECT: &str = task_select!("t.body, t.acceptance");
/// [`TASK_SELECT`] with `body` and `acceptance` read as empty strings, for
/// reads that list many tasks and show neither.
const TASK_SELECT_NO_TEXT: &str = task_select!("'' AS body, '' AS acceptance");

pub const DEFAULT_LEASE_MINUTES: i64 = 30;
const MAX_LEASE_MINUTES: i64 = 8 * 60;
pub(crate) const MINUTE_MS: i64 = 60_000;

/// Assignments that end a lease, after another one in an `UPDATE tasks`.
const LEASE_CLEARED: &str = ", lease_actor_id = NULL, lease_expires_at = NULL, lease_session_id = NULL, lease_suppress_memories = 0";

#[derive(Debug, Default, Clone)]
pub struct NewTask {
    pub project: String,
    pub title: String,
    pub body: String,
    pub acceptance: String,
    pub priority: Option<i64>,
    pub state: Option<TaskState>,
    /// Workstream slug in the task's project. None or empty for none.
    pub workstream: Option<String>,
    pub labels: Vec<String>,
}

#[derive(Debug, Default, Clone)]
pub struct TaskPatch {
    pub title: Option<String>,
    pub body: Option<String>,
    pub acceptance: Option<String>,
    pub priority: Option<i64>,
    pub state: Option<TaskState>,
    /// Actor display name ("alice" or "alice/claude-code"); empty string unassigns.
    pub assignee: Option<String>,
    /// Workstream slug in the task's project; empty string clears it.
    pub workstream: Option<String>,
    /// Replaces the task's labels; an empty list removes them all.
    pub labels: Option<Vec<String>>,
    /// What a blocked task waits on: `person` or `external`; an empty string
    /// clears it. Allowed only on a blocked task, or with `state` blocked.
    pub blocked_on: Option<String>,
    /// Override a lease held by another actor.
    pub force: bool,
    /// Set by [`TaskPatch::decline`]: a decline from the web UI's inbox or
    /// task page (AB-5906). `update_task` refuses it unless the task is
    /// proposed and unchanged since it was read, and records the reason as
    /// a `progress` note in the same transaction, just before the
    /// `task_updated` event, as a `log_progress` before the decline does.
    pub decline: Option<Decline>,
}

/// The checks and the reason of a decline made with [`TaskPatch::decline`].
#[derive(Debug, Clone)]
pub struct Decline {
    /// The task's `updated_at` as the decliner read it (RFC 3339).
    pub updated_at: String,
    /// One line on why; recorded as a progress note.
    pub reason: String,
    /// The web UI's own checks ([`WebIntake`]).
    pub web: WebIntake,
}

/// The most characters a decline's reason from the web UI may have; the
/// form's field has the same `maxlength`.
pub const DECLINE_REASON_MAX: usize = 500;

/// The web UI's own checks on an accept or a decline (AB-5906), on top of
/// the tool's. A task in a project the UI hides is answered exactly as a
/// missing one, at the point where the task is looked up, so the order of
/// the other checks stays that of a missing task. A research flag (the
/// label [`super::RESEARCH_FLAG_LABEL`]) is refused: a lead answers it with
/// the `research` skill. So is a task already done or canceled; reopening a
/// declined task stays with `accept_task` over MCP.
#[derive(Debug, Clone, Default)]
pub struct WebIntake {
    /// The keys and aliases of the projects the UI hides, upper-case.
    pub hidden: HashSet<String>,
}

impl WebIntake {
    /// The same error as [`find_task`]'s for a task that does not exist,
    /// if `t` is in a hidden project.
    fn check_visible(&self, t: &Task, reference: &str) -> Result<()> {
        if self.hidden.contains(&t.project.to_ascii_uppercase()) {
            return Err(Error::NotFound(format!("task {reference:?}")));
        }
        Ok(())
    }

    /// Refuse a research flag and a task that is done or canceled.
    fn check_open(&self, t: &Task) -> Result<()> {
        if t.labels.iter().any(|l| l == super::RESEARCH_FLAG_LABEL) {
            return Err(Error::Conflict(format!(
                "{} is a research flag; a lead answers it with the research skill",
                t.reference
            )));
        }
        if matches!(t.state.as_str(), "done" | "canceled") {
            return Err(Error::Conflict(format!(
                "{} is already {}; nothing to accept or decline here",
                t.reference, t.state
            )));
        }
        Ok(())
    }
}

impl TaskPatch {
    /// Decline a proposed task: state `canceled`, refused if the task is not
    /// proposed or changed since `updated_at`, with `reason` recorded as a
    /// progress note, and with the web UI's checks `web`. Every other check
    /// of `update_task` applies as for any decline (can_accept, a held
    /// actor, a lease).
    pub fn decline(updated_at: &str, reason: &str, web: WebIntake) -> Self {
        TaskPatch {
            state: Some(TaskState::Canceled),
            decline: Some(Decline {
                updated_at: updated_at.to_string(),
                reason: reason.to_string(),
                web,
            }),
            ..TaskPatch::default()
        }
    }
}

/// The optional arguments of a claim.
#[derive(Debug, Default, Clone)]
pub struct ClaimOptions<'a> {
    /// Default [`DEFAULT_LEASE_MINUTES`].
    pub lease_minutes: Option<i64>,
    /// Which agent and model does the work.
    pub agent: Option<&'a AgentInfo>,
    pub group: Option<&'a GroupClaim>,
    /// Hide shared memories from the caller while it holds this lease
    /// (docs/memory.md Section 9). It stays on until the lease is released:
    /// a later claim by the same actor cannot turn it off.
    pub suppress_memories: bool,
    /// Break the live lease of this dispatched job before claiming: its
    /// supervisor has recorded a failed attempt at the task, so the lease
    /// protects nothing (AB-3995). Verified inside the claim's transaction;
    /// when the named job does not hold the lease, or its newest attempt at
    /// the task by the lease's actor is not `failed`, nothing is broken and
    /// the claim proceeds as if the option were not given, so the normal
    /// refusal stands.
    pub over_failed_job: Option<&'a str>,
}

/// The group slot a dispatched job claims (docs/design.md, "Attempt
/// groups"). The claim's `agent.session_id` is the job id.
#[derive(Debug, Clone)]
pub struct GroupClaim {
    pub group: String,
    pub slot: i64,
}

/// Maximum number of task references resolved per SQLite batch in
/// [`Service::task_states_by_refs`].
pub const TASK_STATES_CHUNK_SIZE: usize = 200;

/// Derived live triage state of a task referenced from the research portal
/// (`docs/research-portal.md` Section 3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveTaskTriage {
    Proposed,
    Accepted,
    Declined,
    Open,
    Closed,
}

impl LiveTaskTriage {
    pub fn as_str(self) -> &'static str {
        match self {
            LiveTaskTriage::Proposed => "proposed",
            LiveTaskTriage::Accepted => "accepted",
            LiveTaskTriage::Declined => "declined",
            LiveTaskTriage::Open => "open",
            LiveTaskTriage::Closed => "closed",
        }
    }
}

/// Live task status joined from `autobahn.db` by [`Service::task_states_by_refs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTaskStatus {
    pub canonical_ref: String,
    pub project: String,
    pub project_status: String,
    pub state: TaskState,
    pub proposed: bool,
    pub priority: i64,
    pub updated_at: i64,
    pub triage: LiveTaskTriage,
}

fn parse_task_state_db(raw: &str) -> Result<TaskState> {
    match raw {
        "backlog" => Ok(TaskState::Backlog),
        "ready" => Ok(TaskState::Ready),
        "in_progress" => Ok(TaskState::InProgress),
        "review" => Ok(TaskState::Review),
        "blocked" => Ok(TaskState::Blocked),
        "done" => Ok(TaskState::Done),
        "canceled" => Ok(TaskState::Canceled),
        other => Err(Error::Other(anyhow::anyhow!(
            "unknown task state in database: {other:?}"
        ))),
    }
}

fn derive_live_triage(
    state: TaskState,
    proposed: bool,
    decision_event: Option<&str>,
    has_relevant: bool,
    has_not_relevant: bool,
) -> LiveTaskTriage {
    let closed = matches!(state, TaskState::Done | TaskState::Canceled);
    if proposed && !closed {
        return LiveTaskTriage::Proposed;
    }
    match decision_event {
        Some("accepted") => return LiveTaskTriage::Accepted,
        Some("declined") => return LiveTaskTriage::Declined,
        _ => {}
    }
    if proposed && state == TaskState::Canceled {
        return LiveTaskTriage::Declined;
    }
    if !proposed && has_relevant && !has_not_relevant {
        return LiveTaskTriage::Accepted;
    }
    if state == TaskState::Done && has_not_relevant && !has_relevant {
        return LiveTaskTriage::Declined;
    }
    if closed {
        LiveTaskTriage::Closed
    } else {
        LiveTaskTriage::Open
    }
}

#[derive(Debug, Default, Clone)]
pub struct TaskFilter {
    pub query: Option<String>,
    pub customer: Option<String>,
    pub project: Option<String>,
    pub states: Vec<TaskState>,
    pub open_only: bool,
    /// Tasks assigned to or leased by any actor of the caller's user.
    pub mine: bool,
    /// Tasks in the workstream with this slug (in any visible project unless
    /// `project` is set). Empty string: tasks with no workstream.
    pub workstream: Option<String>,
    /// Tasks carrying this label.
    pub label: Option<String>,
    /// `Some(true)`: only proposed tasks (open or declined); `Some(false)`:
    /// only tasks that are not proposed; `None`: both.
    pub proposed: Option<bool>,
    pub limit: Option<i64>,
}

impl TaskFilter {
    fn page_size(&self) -> i64 {
        self.limit.unwrap_or(50).clamp(1, 500)
    }
}

/// A task skipped by [`Service::propose_tasks`] because it holds a live lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedLeasedTask {
    pub reference: String,
    pub lease_holder: Option<String>,
    pub lease_expires_at: i64,
}

/// Per-project result of [`Service::propose_tasks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposeProjectReport {
    pub project: String,
    /// Task refs proposed (or that would be proposed under `dry_run`), in task
    /// number order.
    pub proposed: Vec<String>,
    /// Matching tasks skipped because they hold a live lease, in task number
    /// order.
    pub skipped_leased: Vec<SkippedLeasedTask>,
}

/// Result of [`Service::propose_tasks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposeTasksReport {
    pub label: String,
    pub dry_run: bool,
    pub projects: Vec<ProposeProjectReport>,
}

impl ProposeTasksReport {
    pub fn proposed_count(&self) -> usize {
        self.projects.iter().map(|p| p.proposed.len()).sum()
    }

    pub fn skipped_leased_count(&self) -> usize {
        self.projects.iter().map(|p| p.skipped_leased.len()).sum()
    }
}

#[derive(sqlx::FromRow)]
struct ProposeCandidate {
    id: String,
    reference: String,
    state: String,
    updated_at: i64,
    lease_actor_id: Option<String>,
    lease_holder: Option<String>,
    lease_expires_at: Option<i64>,
}

/// Next `updated_at` timestamp for a write to a proposed task or an edit that
/// makes a task proposed: never moves backwards, and always advances into at
/// least the next whole second so `accept_task` (which compares at second
/// precision) rejects a caller who read an older version.
fn next_proposed_updated_at(before_updated_at: i64, now: i64) -> i64 {
    now.max((before_updated_at.div_euclid(1000) + 1) * 1000)
}

async fn select_propose_candidates(
    conn: &mut SqliteConnection,
    project_id: &str,
    label: &str,
) -> Result<Vec<ProposeCandidate>> {
    Ok(sqlx::query_as(
        "SELECT t.id, p.key || '-' || t.number AS reference, t.state, t.updated_at, \
                t.lease_actor_id, ln.display AS lease_holder, t.lease_expires_at \
         FROM tasks t \
         JOIN projects p ON p.id = t.project_id \
         JOIN actors a ON a.id = t.created_by \
         LEFT JOIN actor_names ln ON ln.id = t.lease_actor_id \
         WHERE t.project_id = ?1 \
           AND t.state IN ('backlog', 'ready') \
           AND t.proposed = 0 \
           AND a.files_flags = 1 \
           AND EXISTS ( \
               SELECT 1 FROM task_labels l \
               WHERE l.task_id = t.id AND l.label = ?2 \
           ) \
           AND NOT EXISTS ( \
               SELECT 1 FROM task_labels l \
               WHERE l.task_id = t.id AND l.label IN ('relevant', 'not-relevant') \
           ) \
           AND NOT EXISTS ( \
               SELECT 1 FROM events e \
               WHERE e.task_id = t.id AND e.kind = 'task_accepted' \
           ) \
         ORDER BY t.number ASC",
    )
    .bind(project_id)
    .bind(label)
    .fetch_all(conn)
    .await?)
}

/// The `updated_at` a caller read, in milliseconds.
fn read_updated_at(updated_at: &str) -> Result<i64> {
    Ok(chrono::DateTime::parse_from_rfc3339(updated_at)
        .map_err(|e| {
            Error::Invalid(format!(
                "updated_at must be the task's updated_at as you read it (RFC 3339): {e}"
            ))
        })?
        .timestamp_millis())
}

/// Refuse an accept or a decline of a task that changed since the caller
/// read it at `read`. The comparison is at the second precision updated_at
/// is shown with; see the comment on the stamp in `update_task`.
fn check_read(before: &Task, read: i64, verb: &str) -> Result<()> {
    if before.updated_at.div_euclid(1000) == read.div_euclid(1000) {
        return Ok(());
    }
    Err(Error::Conflict(format!(
        "{} changed since you read it (updated_at is {}, you read {}); \
         read it again and {verb} what it says now",
        before.reference,
        ts::fmt(before.updated_at),
        ts::fmt(read)
    )))
}

fn check_priority(p: Option<i64>) -> Result<()> {
    match p {
        Some(p) if !(0..=3).contains(&p) => {
            Err(Error::Invalid(format!("priority must be 0-3, got {p}")))
        }
        _ => Ok(()),
    }
}

/// If a live lease held by someone other than `actor` covers `task`, return
/// a description of it.
fn foreign_lease(task: &Task, actor: &Actor, now: i64) -> Option<String> {
    match (&task.lease_actor_id, task.lease_expires_at) {
        (Some(holder), Some(exp)) if holder != &actor.id && exp > now => Some(format!(
            "{} is leased by {} until {}",
            task.reference,
            task.lease_holder.as_deref().unwrap_or("?"),
            ts::fmt(exp)
        )),
        _ => None,
    }
}

/// Move the expiry of the unrevoked tokens of the job that holds `task_id`'s
/// lease to the lease's, if that is later. Run in every transaction that sets
/// or extends a lease, whoever made the call, so a job's worker token stays
/// valid while only its supervisor renews.
pub(crate) async fn extend_job_tokens(conn: &mut SqliteConnection, task_id: &str) -> Result<()> {
    sqlx::query(
        "UPDATE tokens SET expires_at = MAX(tokens.expires_at, t.lease_expires_at) \
         FROM tasks t WHERE t.id = ?1 AND tokens.task_id = t.id \
         AND tokens.job_id = t.lease_session_id AND tokens.actor_id = t.lease_actor_id \
         AND tokens.revoked_at IS NULL AND t.lease_expires_at IS NOT NULL",
    )
    .bind(task_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// The error for a call on a job's lease by the lease's actor with another
/// job's or session's id, or with none.
pub(crate) fn job_lease_conflict(task: &Task, session: Option<&str>) -> Error {
    Error::Conflict(format!(
        "the lease on {} is held for {}, and this call is from {}",
        task.reference,
        match &task.lease_session_id {
            Some(s) if autobahn_types::is_job_id(s) => format!("job {s}"),
            Some(s) => format!("session {s}"),
            None => "no session".into(),
        },
        match session {
            Some(s) => format!("session {s}"),
            None => "a caller that gave no session id".into(),
        }
    ))
}

/// Whether a call by the lease's own actor with `session` is for another job
/// than the lease. A lease that is no job's is any session's of its actor,
/// except for a job token, which acts only on its own job's lease.
pub(crate) fn other_jobs_lease(task: &Task, actor: &Actor, session: Option<&str>) -> bool {
    (actor.job.is_some() || task.lease_job().is_some())
        && task.lease_session_id.as_deref() != session
}

/// Whether a claim by `actor` continues a lease of theirs that hides memories.
/// The sweeper clears an expired lease's holder and keeps its flag, so then
/// the holder is the actor of the newest claim.
///
/// For a job token the lease must also be the job's: every job of a role has
/// the role's one actor.
async fn memories_stay_suppressed(
    conn: &mut SqliteConnection,
    task_id: &str,
    actor: &Actor,
) -> Result<bool> {
    if let Some(job) = actor.token_job() {
        return Ok(sqlx::query_scalar(
            "SELECT t.lease_suppress_memories = 1 AND CASE \
             WHEN t.lease_actor_id IS NOT NULL \
             THEN t.lease_actor_id = ?2 AND t.lease_session_id IS ?3 \
             ELSE COALESCE((SELECT e.actor_id = ?2 \
              AND json_extract(e.data, '$.agent.session_id') IS ?3 FROM events e \
              WHERE e.task_id = t.id AND e.kind = 'task_claimed' \
              ORDER BY e.id DESC LIMIT 1), 0) END FROM tasks t WHERE t.id = ?1",
        )
        .bind(task_id)
        .bind(&actor.id)
        .bind(job)
        .fetch_one(conn)
        .await?);
    }
    Ok(sqlx::query_scalar(
        "SELECT t.lease_suppress_memories = 1 AND ?2 IS COALESCE(t.lease_actor_id, \
         (SELECT e.actor_id FROM events e WHERE e.task_id = t.id AND e.kind = 'task_claimed' \
          ORDER BY e.id DESC LIMIT 1)) FROM tasks t WHERE t.id = ?1",
    )
    .bind(task_id)
    .bind(&actor.id)
    .fetch_one(conn)
    .await?)
}

/// The error for a lease or completion on a proposed task.
fn proposed_conflict(task: &Task) -> Error {
    Error::Conflict(format!(
        "{} was proposed by {} and is waiting for acceptance; a trusted actor accepts it with accept_task",
        task.reference, task.created_by
    ))
}

pub(crate) async fn fetch_task(conn: &mut SqliteConnection, id: &str) -> Result<Task> {
    let mut qb = QueryBuilder::<Sqlite>::new(TASK_SELECT);
    qb.push(" AND t.id = ").push_bind(id.to_string());
    Ok(qb.build_query_as().fetch_one(conn).await?)
}

async fn refresh_fts(conn: &mut SqliteConnection, task_id: &str) -> Result<()> {
    sqlx::query("DELETE FROM tasks_fts WHERE task_id = ?")
        .bind(task_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("INSERT INTO tasks_fts (task_id, title, body, acceptance) SELECT id, title, body, acceptance FROM tasks WHERE id = ?")
        .bind(task_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

pub(crate) fn scope(t: &Task) -> EventScope<'_> {
    EventScope {
        customer_id: &t.customer_id,
        project_id: Some(&t.project_id),
        task_id: Some(&t.id),
        doc_id: None,
    }
}

/// [`Service::resolve_task`] on a connection the caller holds, such as an
/// open transaction.
pub(super) async fn find_task(
    conn: &mut SqliteConnection,
    actor: &Actor,
    reference: &str,
) -> Result<Task> {
    let not_found = || Error::NotFound(format!("task {reference:?}"));
    let (key, number) = reference.rsplit_once('-').ok_or_else(not_found)?;
    let number: i64 = number.parse().map_err(|_| not_found())?;
    let mut qb = QueryBuilder::<Sqlite>::new(TASK_SELECT);
    let key = key.to_ascii_uppercase();
    qb.push(" AND t.id = COALESCE((SELECT task_id FROM task_ref_aliases WHERE key = ")
        .push_bind(key.clone())
        .push(" AND number = ")
        .push_bind(number)
        .push(
            "), (SELECT id FROM tasks WHERE project_id = \
             (SELECT id FROM projects WHERE key = ",
        )
        .push_bind(key.clone())
        .push(" UNION ALL SELECT project_id FROM project_key_aliases WHERE merged = 0 AND key = ")
        .push_bind(key)
        .push(") AND number = ")
        .push_bind(number)
        .push("))");
    push_visible(&mut qb, actor, "p.customer_id");
    qb.build_query_as()
        .fetch_optional(conn)
        .await?
        .ok_or_else(not_found)
}

impl Service {
    /// Look up a task by reference ("WEB-12"), checking visibility. The key
    /// may be the project's current key or a former one; the returned task's
    /// `reference` always uses the current key. A ref under a key that was
    /// merged into another project is looked up in `task_ref_aliases` only:
    /// the number is not the task's number in the project the key names now.
    pub async fn resolve_task(&self, actor: &Actor, reference: &str) -> Result<Task> {
        find_task(&mut *self.pool.acquire().await?, actor, reference).await
    }

    pub async fn get_task(&self, actor: &Actor, reference: &str) -> Result<TaskDetail> {
        let mut task = self.resolve_task(actor, reference).await?;
        self.fill_stages(std::slice::from_mut(&mut task)).await?;
        let history = self.task_history(&task.id).await?;
        let latest_handoff = self.latest_handoff(&task.id).await?;
        let group = self.task_group(&task.id).await?;
        let questions = self.task_questions(&task.id).await?;
        Ok(TaskDetail {
            questions,
            task,
            latest_handoff,
            history,
            group,
        })
    }

    pub async fn create_task(&self, actor: &Actor, new: NewTask) -> Result<Task> {
        if new.title.trim().is_empty() {
            return Err(Error::Invalid("title is required".into()));
        }
        check_priority(new.priority)?;
        let labels = normalize_labels(&new.labels)?;
        let requested = new.state.unwrap_or(TaskState::Backlog);
        if requested == TaskState::InProgress {
            return Err(Error::Invalid(
                "create the task, then use claim_task to start it".into(),
            ));
        }
        // A held actor's task waits in backlog for a trusted actor to
        // accept it, whatever state was asked for.
        let proposed = actor.is_held();
        let state = if proposed {
            TaskState::Backlog
        } else {
            requested
        };
        let p = self.resolve_project(actor, &new.project).await?;
        let mut tx = self.write_tx().await?;
        refuse_merged(&mut tx, &p.id).await?;
        let workstream_id = match new.workstream.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(slug) => Some(
                self.workstream_for_task(&mut tx, actor, &p.id, &p.key, &new.project, slug)
                    .await?,
            ),
        };
        let number: i64 = sqlx::query_scalar(
            "UPDATE projects SET next_number = next_number + 1, updated_at = ? WHERE id = ? RETURNING next_number - 1",
        )
        .bind(self.clock.now())
        .bind(&p.id)
        .fetch_one(&mut *tx)
        .await?;
        let id = new_id();
        let now = self.clock.now();
        sqlx::query(
            "INSERT INTO tasks (id, project_id, number, title, body, acceptance, state, priority, workstream_id, created_by, proposed, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&p.id)
        .bind(number)
        .bind(new.title.trim())
        .bind(&new.body)
        .bind(&new.acceptance)
        .bind(state.as_str())
        .bind(new.priority.unwrap_or(2))
        .bind(&workstream_id)
        .bind(&actor.id)
        .bind(proposed)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        set_labels(&mut tx, &id, &labels).await?;
        refresh_fts(&mut tx, &id).await?;
        let task = fetch_task(&mut tx, &id).await?;
        let mut data = json!({ "title": task.title, "state": task.state, "workstream": task.workstream, "labels": task.labels });
        if proposed {
            data["proposed"] = json!(true);
            data["requested_state"] = json!(requested.as_str());
        }
        self.record(&mut tx, Some(actor), scope(&task), "task_created", data)
            .await?;
        tx.commit().await?;
        Ok(task)
    }

    pub async fn update_task(
        &self,
        actor: &Actor,
        reference: &str,
        patch: TaskPatch,
    ) -> Result<Task> {
        check_priority(patch.priority)?;
        if patch.state == Some(TaskState::InProgress) {
            return Err(Error::Invalid(
                "use claim_task to move a task to in_progress".into(),
            ));
        }
        if let Some(t) = &patch.title
            && t.trim().is_empty()
        {
            return Err(Error::Invalid("title cannot be empty".into()));
        }
        let labels = patch.labels.as_deref().map(normalize_labels).transpose()?;
        let decline = match &patch.decline {
            None => None,
            Some(d) => {
                if patch.state != Some(TaskState::Canceled) {
                    return Err(Error::Invalid("a decline sets state canceled".into()));
                }
                let reason = d.reason.trim();
                if reason.is_empty() {
                    return Err(Error::Invalid("say in one line why it is declined".into()));
                }
                if reason.contains(['\n', '\r']) {
                    return Err(Error::Invalid(
                        "the reason for a decline is one line".into(),
                    ));
                }
                if reason.chars().count() > DECLINE_REASON_MAX {
                    return Err(Error::Invalid(format!(
                        "the reason for a decline is at most {DECLINE_REASON_MAX} characters"
                    )));
                }
                if reason
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
                {
                    return Err(Error::Invalid(
                        "the reason for a decline has no control characters or line \
                         separators"
                            .into(),
                    ));
                }
                Some((read_updated_at(&d.updated_at)?, reason.to_string()))
            }
        };
        let blocked_on = match patch.blocked_on.as_deref().map(str::trim) {
            None => None,
            Some("") => Some(None),
            Some(v @ ("person" | "external")) => Some(Some(v)),
            Some(v) => {
                return Err(Error::Invalid(format!(
                    "blocked_on {v:?} is not person or external; an empty string clears it"
                )));
            }
        };
        let found = self.resolve_task(actor, reference).await?;
        if let Some(d) = &patch.decline {
            d.web.check_visible(&found, reference)?;
        }
        let id = found.id;
        let mut tx = self.write_tx().await?;
        let before = fetch_task(&mut tx, &id).await?;
        // `external` takes a task out of the attention feed, so a held actor
        // cannot set it; nor clear it, which would only add noise.
        if blocked_on.is_some() && actor.is_held() {
            return Err(Error::Forbidden(format!(
                "a held actor cannot change blocked_on ({})",
                before.reference
            )));
        }
        if let Some(Some(_)) = blocked_on {
            let ends_blocked = match patch.state {
                Some(s) => s == TaskState::Blocked,
                None => before.state == "blocked",
            };
            if !ends_blocked {
                return Err(Error::Invalid(format!(
                    "blocked_on applies to a blocked task; {} is {}",
                    before.reference,
                    patch.state.map_or(before.state.as_str(), |s| s.as_str())
                )));
            }
        }
        actor.check_job_task(&before)?;
        let now = self.clock.now();
        let overridden = foreign_lease(&before, actor, now);
        let held = actor.is_held();
        // A held actor cannot move any task between states: not its own
        // proposed task (that is accept_task's job) and not anyone else's.
        if held && patch.state.is_some() {
            return Err(Error::Forbidden(format!(
                "a held actor cannot change a task's state ({}); a trusted actor does",
                before.reference
            )));
        }
        // Declining a proposed task (state canceled) needs can_accept, for
        // every actor: it is the counterpart of accept_task.
        let declining = before.proposed && patch.state == Some(TaskState::Canceled);
        if declining && !actor.can_accept {
            return Err(Error::Forbidden(format!(
                "{} cannot decline a proposed task ({}): declining requires can_accept",
                actor.display, before.reference
            )));
        }
        // An actor with can_claim off does no task work, so it does not
        // move tasks between states either. Two exceptions: a state equal to
        // the current one changes nothing, and declining a proposed task
        // (the check above already required can_accept).
        if !actor.can_claim && patch.state.is_some_and(|s| s.as_str() != before.state) && !declining
        {
            return Err(Error::Forbidden(format!(
                "{} cannot change a task's state ({}): its can_claim setting is off",
                actor.display, before.reference
            )));
        }
        if held && overridden.is_some() && patch.force {
            return Err(Error::Forbidden(format!(
                "{}; a held actor cannot override a lease with force",
                overridden.as_deref().unwrap_or_default()
            )));
        }
        if let (Some((read, _)), Some(d)) = (&decline, &patch.decline) {
            d.web.check_open(&before)?;
            if !before.proposed {
                return Err(Error::Conflict(format!(
                    "{} is not proposed; nothing to decline",
                    before.reference
                )));
            }
            check_read(&before, *read, "decline")?;
        }
        if let Some(s) = patch.state
            && before.proposed
            && s != TaskState::Canceled
        {
            return Err(Error::Invalid(format!(
                "{} is proposed; accept it with accept_task, or decline it with state canceled",
                before.reference
            )));
        }
        let declined = before.proposed && patch.state.is_some();
        // A held actor's change to the text or labels of a task makes it
        // proposed again, in backlog, so nobody works on text no trusted
        // actor has accepted. Labels count because they steer workers (an
        // `experiment` label changes the prompt a dispatch uses).
        let text_changed = patch
            .title
            .as_deref()
            .is_some_and(|t| t.trim() != before.title)
            || patch.body.as_deref().is_some_and(|b| b != before.body)
            || patch
                .acceptance
                .as_deref()
                .is_some_and(|a| a != before.acceptance)
            || labels.as_ref().is_some_and(|l| l != &before.labels);
        let reproposes = held && text_changed && !before.proposed;
        if held && text_changed {
            if matches!(before.state.as_str(), "done" | "canceled") {
                return Err(Error::Forbidden(format!(
                    "{} is {}; a held actor cannot edit its title, body, acceptance or labels",
                    before.reference, before.state
                )));
            }
            // Re-proposing moves the task to backlog, and accept_task puts it
            // back only in backlog or ready: work in review would drop out of
            // attention and a parked experiment out of `resume`.
            if matches!(before.state.as_str(), "review" | "blocked") {
                return Err(Error::Conflict(format!(
                    "{} is {}; a held actor's edit of its title, body, acceptance or labels \
                     makes it proposed again in backlog, so it is refused in {}",
                    before.reference, before.state, before.state
                )));
            }
            // Refuse rather than end someone's lease: the edit would move the
            // task they are working on back to backlog under them.
            if let (Some(_), Some(exp)) = (&before.lease_actor_id, before.lease_expires_at)
                && exp > now
            {
                return Err(Error::Conflict(format!(
                    "{} is leased by {} until {}; a held actor's edit of its title, body, \
                     acceptance or labels makes it proposed again, so it waits until the lease ends",
                    before.reference,
                    before.lease_holder.as_deref().unwrap_or("?"),
                    ts::fmt(exp)
                )));
            }
        }
        if let Some(msg) = &overridden
            && !patch.force
        {
            return Err(Error::Conflict(format!(
                "{msg}; pass force=true to override"
            )));
        }
        if patch.state == Some(TaskState::Done) {
            refuse_done(&mut tx, &before).await?;
        }
        // accept_task compares the updated_at its caller read, at the
        // second precision it is shown with. No write to a task moves
        // updated_at back (every UPDATE takes the MAX), and every write to a
        // proposed task, or that makes one proposed, moves it into a later
        // second, so two proposed versions never show the same second and
        // an accepter who read an older version is refused.
        let stamp = if before.proposed || reproposes {
            next_proposed_updated_at(before.updated_at, now)
        } else {
            now.max(before.updated_at)
        };

        let assignee_id = match patch.assignee.as_deref() {
            None => None,
            Some("") => Some(None),
            Some(name) => Some(Some(
                self.assignable_actor(&mut tx, &before.customer_id, name)
                    .await?,
            )),
        };

        let ref_key = reference
            .rsplit_once('-')
            .map_or(before.project.as_str(), |(k, _)| k);
        let workstream_id = match patch.workstream.as_deref().map(str::trim) {
            None => None,
            Some("") => Some(None),
            Some(slug) => Some(Some(
                self.workstream_for_task(
                    &mut tx,
                    actor,
                    &before.project_id,
                    &before.project,
                    ref_key,
                    slug,
                )
                .await?,
            )),
        };

        let mut qb = QueryBuilder::<Sqlite>::new("UPDATE tasks SET updated_at = ");
        qb.push_bind(stamp);
        let mut changed = serde_json::Map::new();
        // The title, body and acceptance go in the event only when they
        // change, as labels and workstream do: the client's job supervisor
        // reads any of these keys as a re-scope of the task, and so as a lost
        // lease (AB-3909).
        if let Some(v) = &patch.title
            && v.trim() != before.title
        {
            qb.push(", title = ").push_bind(v.trim().to_string());
            changed.insert("title".into(), json!(v.trim()));
        }
        if let Some(v) = &patch.body
            && *v != before.body
        {
            qb.push(", body = ").push_bind(v.clone());
            changed.insert("body".into(), json!(true));
        }
        if let Some(v) = &patch.acceptance
            && *v != before.acceptance
        {
            qb.push(", acceptance = ").push_bind(v.clone());
            changed.insert("acceptance".into(), json!(true));
        }
        if let Some(v) = patch.priority {
            qb.push(", priority = ").push_bind(v);
            changed.insert(
                "priority".into(),
                json!({ "from": before.priority, "to": v }),
            );
        }
        if let Some(s) = patch.state {
            // Leaving in_progress (or any explicit state change) ends the lease.
            qb.push(", state = ")
                .push_bind(s.as_str())
                .push(LEASE_CLEARED);
            changed.insert(
                "state".into(),
                json!({ "from": before.state, "to": s.as_str() }),
            );
        }
        if let Some(b) = blocked_on {
            qb.push(", blocked_on = ").push_bind(b);
            changed.insert(
                "blocked_on".into(),
                json!({ "from": before.blocked_on, "to": b }),
            );
        }
        if reproposes {
            qb.push(", proposed = 1, state = 'backlog'")
                .push(LEASE_CLEARED);
            changed.insert("reproposed".into(), json!(true));
            if before.state != TaskState::Backlog.as_str() {
                changed.insert(
                    "state".into(),
                    json!({ "from": before.state, "to": TaskState::Backlog.as_str() }),
                );
            }
        }
        if let Some(a) = &assignee_id {
            qb.push(", assignee_actor_id = ").push_bind(a.clone());
            changed.insert("assignee".into(), json!(patch.assignee));
        }
        if let Some(w) = &workstream_id {
            qb.push(", workstream_id = ").push_bind(w.clone());
        }
        if overridden.is_some() {
            changed.insert("forced_over_lease".into(), json!(before.lease_holder));
        }
        if declined {
            // A trusted actor declining a proposed task. The task stays
            // proposed, so reopening it takes accept_task.
            changed.insert("declined".into(), json!(true));
        }
        qb.push(" WHERE id = ").push_bind(id.clone());
        // The reason goes in first, as the note a lead writes with
        // log_progress before declining: the research tool reads the newest
        // progress note at or before the decline.
        if let Some((_, reason)) = &decline {
            self.record(
                &mut tx,
                Some(actor),
                scope(&before),
                "progress",
                json!({ "note": reason }),
            )
            .await?;
        }
        qb.build().execute(&mut *tx).await?;
        if let Some(l) = &labels {
            set_labels(&mut tx, &id, l).await?;
        }
        refresh_fts(&mut tx, &id).await?;
        let task = fetch_task(&mut tx, &id).await?;
        if workstream_id.is_some() && before.workstream != task.workstream {
            changed.insert(
                "workstream".into(),
                json!({ "from": before.workstream, "to": task.workstream }),
            );
        }
        if labels.is_some() && before.labels != task.labels {
            changed.insert(
                "labels".into(),
                json!({ "from": before.labels, "to": task.labels }),
            );
        }
        self.record(
            &mut tx,
            Some(actor),
            scope(&task),
            "task_updated",
            changed.into(),
        )
        .await?;
        memories::source_task_closed(&mut tx, actor, &before.state, &task, now).await?;
        // A state change or a re-proposal clears the lease.
        if patch.state.is_some() || reproposes {
            let canceled = (patch.state == Some(TaskState::Canceled)).then_some(actor);
            after_lease_cleared(self, &mut tx, &id, canceled).await?;
        }
        tx.commit().await?;
        Ok(task)
    }

    /// Accept a proposed task: clear the marker so it can be claimed, and
    /// move it to `state` (`backlog`, the default, or `ready`), optionally
    /// setting its priority. Only a trusted actor that may accept
    /// (`can_accept`, false for worker actors) may. `updated_at` is the
    /// task's updated_at as the caller read it (RFC 3339); if the task
    /// changed since, the call is refused, so the caller accepts the text it
    /// read. A declined (canceled) proposed task can be accepted too, which
    /// reopens it.
    pub async fn accept_task(
        &self,
        actor: &Actor,
        reference: &str,
        updated_at: &str,
        state: Option<TaskState>,
        priority: Option<i64>,
    ) -> Result<Task> {
        self.accept_task_checked(actor, reference, updated_at, state, priority, None)
            .await
    }

    /// [`Service::accept_task`] with the web UI's own checks, `web`
    /// ([`WebIntake`]), when it is `Some` (AB-5906). Everything else,
    /// including the event, is the tool's.
    pub async fn accept_task_checked(
        &self,
        actor: &Actor,
        reference: &str,
        updated_at: &str,
        state: Option<TaskState>,
        priority: Option<i64>,
        web: Option<&WebIntake>,
    ) -> Result<Task> {
        let read = read_updated_at(updated_at)?;
        check_priority(priority)?;
        let state = state.unwrap_or(TaskState::Backlog);
        if !matches!(state, TaskState::Backlog | TaskState::Ready) {
            return Err(Error::Invalid(
                "accept_task moves a task to backlog or ready".into(),
            ));
        }
        if actor.is_held() {
            return Err(Error::Forbidden(
                "a held actor cannot accept tasks; a trusted actor must".into(),
            ));
        }
        if !actor.can_accept {
            return Err(Error::Forbidden(format!(
                "{} cannot accept tasks (it is a worker actor); a lead or person accepts them",
                actor.display
            )));
        }
        let found = self.resolve_task(actor, reference).await?;
        if let Some(w) = web {
            w.check_visible(&found, reference)?;
        }
        let id = found.id;
        let mut tx = self.write_tx().await?;
        let before = fetch_task(&mut tx, &id).await?;
        if let Some(w) = web {
            w.check_open(&before)?;
        }
        if !before.proposed {
            return Err(Error::Conflict(format!(
                "{} is not proposed; nothing to accept",
                before.reference
            )));
        }
        check_read(&before, read, "accept")?;
        sqlx::query(
            "UPDATE tasks SET proposed = 0, state = ?, priority = COALESCE(?, priority), \
             updated_at = MAX(updated_at, ?) WHERE id = ?",
        )
        .bind(state.as_str())
        .bind(priority)
        .bind(self.clock.now())
        .bind(&id)
        .execute(&mut *tx)
        .await?;
        let task = fetch_task(&mut tx, &id).await?;
        self.record(
            &mut tx,
            Some(actor),
            scope(&task),
            "task_accepted",
            json!({
                "proposed_by": before.created_by,
                "state": { "from": before.state, "to": task.state },
                "priority": { "from": before.priority, "to": task.priority },
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(task)
    }

    /// Resolve an actor display name to an id, checking that its user can
    /// see the task's customer.
    async fn assignable_actor(
        &self,
        conn: &mut SqliteConnection,
        customer_id: &str,
        display: &str,
    ) -> Result<String> {
        let row: Option<(String, bool, bool)> = sqlx::query_as(
            "SELECT an.id, u.is_admin, EXISTS (SELECT 1 FROM customer_members m WHERE m.user_id = u.id AND m.customer_id = ?) \
             FROM actor_names an JOIN actors a ON a.id = an.id JOIN users u ON u.id = a.user_id WHERE an.display = ?",
        )
        .bind(customer_id)
        .bind(display)
        .fetch_optional(&mut *conn)
        .await?;
        match row {
            None => Err(Error::NotFound(format!("actor {display:?}"))),
            Some((_, false, false)) => Err(Error::Invalid(format!(
                "{display} has no access to this customer"
            ))),
            Some((id, _, _)) => Ok(id),
        }
    }

    /// Take or renew the lease on a task. Moves `backlog`, `ready` and
    /// `review` tasks to `in_progress`, remembering which of those it came
    /// from, and assigns the task to the caller. Fails if another
    /// actor holds a live lease or the task is closed. `agent` says which
    /// agent and model is doing the work; it is recorded in the event.
    pub async fn claim_task(
        &self,
        actor: &Actor,
        reference: &str,
        lease_minutes: Option<i64>,
        agent: Option<&AgentInfo>,
    ) -> Result<Task> {
        self.claim_task_in(actor, reference, lease_minutes, agent, None)
            .await
    }

    /// [`Service::claim_task`] with the group slot a dispatched job fills.
    /// Without `group`, the claim is refused while the task has an open or
    /// abandoning attempt group.
    pub async fn claim_task_in(
        &self,
        actor: &Actor,
        reference: &str,
        lease_minutes: Option<i64>,
        agent: Option<&AgentInfo>,
        group: Option<&GroupClaim>,
    ) -> Result<Task> {
        let options = ClaimOptions {
            lease_minutes,
            agent,
            group,
            suppress_memories: false,
            over_failed_job: None,
        };
        self.claim_task_with(actor, reference, &options).await
    }

    /// [`Service::claim_task`] with every option.
    pub async fn claim_task_with(
        &self,
        actor: &Actor,
        reference: &str,
        options: &ClaimOptions<'_>,
    ) -> Result<Task> {
        let ClaimOptions {
            lease_minutes,
            agent,
            group,
            suppress_memories,
            over_failed_job,
        } = *options;
        actor.refuse_job_worker("claim_task")?;
        actor.check_job_id(agent.and_then(|a| a.session_id.as_deref()))?;
        let agent = actor.recorded_agent(agent);
        let agent = agent.as_ref();
        let lease_session = session_id(agent.and_then(|a| a.session_id.as_deref()));
        let session = match group {
            None => None,
            Some(_) => {
                let s = agent
                    .and_then(|a| a.session_id.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        Error::Invalid(
                            "a claim with group and slot needs agent.session_id, the job id".into(),
                        )
                    })?;
                if !autobahn_types::is_job_id(s) {
                    return Err(Error::Invalid(format!(
                        "agent.session_id must be the job id with group and slot: {s:?}"
                    )));
                }
                Some(s)
            }
        };
        let minutes = lease_minutes
            .unwrap_or(DEFAULT_LEASE_MINUTES)
            .clamp(1, MAX_LEASE_MINUTES);
        validate_agent(agent)?;
        if !actor.can_claim {
            return Err(Error::Forbidden(format!(
                "{} cannot claim tasks (its can_claim setting is off); \
                 an admin changes it with actor-claim",
                actor.display
            )));
        }
        let id = self.resolve_task(actor, reference).await?.id;
        let mut tx = self.write_tx().await?;
        let mut before = fetch_task(&mut tx, &id).await?;
        actor.check_job_task(&before)?;
        if before.proposed {
            return Err(proposed_conflict(&before));
        }
        let now = self.clock.now();
        // A live lease whose holding job has recorded a failed attempt at
        // this task protects nothing: the job is over, and only its skipped
        // release kept the lease (AB-3995). A claim that names that job
        // breaks the lease and goes on. The evidence must come from the
        // lease's own holder: the attempt is the holding job's and was
        // recorded by the lease's actor, since `record_attempt` lets any
        // actor that once claimed the task name any job. Who may then break
        // it is anyone who may claim the task.
        //
        // The check, the break and the claim share one write transaction:
        // a claim refused below (a group check, the lease update) rolls the
        // break back, and of two racing dispatches the loser's claim sees
        // the winner's lease and is refused. The attempt needs no "after
        // the claim" comparison: a job id names one dispatch, which records
        // its one attempt only after its claim. A canceled worker's attempt
        // is `failed` too.
        let broken = match (over_failed_job, &before.lease_actor_id) {
            (Some(job), Some(holder))
                if before.lease_job() == Some(job)
                    && before.lease_expires_at.is_some_and(|e| e > now) =>
            {
                let newest: Option<(String, String)> = sqlx::query_as(
                    "SELECT id, outcome FROM attempts WHERE task_id = ? AND job_id = ? \
                     AND actor_id = ? ORDER BY created_at DESC, rowid DESC LIMIT 1",
                )
                .bind(&id)
                .bind(job)
                .bind(holder)
                .fetch_optional(&mut *tx)
                .await?;
                newest
                    .filter(|(_, outcome)| outcome == "failed")
                    .map(|(attempt, _)| attempt)
            }
            _ => None,
        };
        if let Some(attempt_id) = &broken {
            // As the sweeper ends an expired lease: a task claimed from
            // `review` goes back to `review` with its assignee, any other
            // task in progress to `ready`, unassigned. The claim below then
            // records the right origin, and a failure of the new job sends
            // the task where the expiry would have.
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE tasks SET \
                 assignee_actor_id = CASE WHEN state = 'in_progress' AND in_progress_from IS NOT 'review' \
                 THEN NULL ELSE assignee_actor_id END, \
                 state = CASE WHEN state != 'in_progress' THEN state \
                 WHEN in_progress_from = 'review' THEN 'review' ELSE 'ready' END, \
                 updated_at = MAX(updated_at, ?1){LEASE_CLEARED} WHERE id = ?2"
            )))
            .bind(now)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
            let to: String = sqlx::query_scalar("SELECT state FROM tasks WHERE id = ?")
                .bind(&id)
                .fetch_one(&mut *tx)
                .await?;
            self.record(
                &mut tx,
                Some(actor),
                scope(&before),
                "lease_broken",
                json!({
                    "holder": before.lease_holder,
                    "job": over_failed_job,
                    "attempt_id": attempt_id,
                    "state": before.state,
                    "to": to,
                    "agent": agent_json(agent),
                }),
            )
            .await?;
            // Every transaction that clears a lease runs it: a pending
            // abandon of the task's group is applied here.
            after_lease_cleared(self, &mut tx, &id, None).await?;
            before = fetch_task(&mut tx, &id).await?;
        }
        let slot_claim = match (group, session) {
            (Some(gc), Some(job)) => {
                Some(check_slot_claim(&mut tx, &before, &gc.group, gc.slot, job).await?)
            }
            _ => {
                if let Some(g) = live_group(&mut tx, &id).await? {
                    return Err(group_claim_conflict(&before, &g));
                }
                None
            }
        };
        if before.lease_actor_id.as_deref() == Some(actor.id.as_str())
            && before.lease_expires_at.is_some_and(|e| e > now)
            && before.lease_job().is_some_and(|j| lease_session != Some(j))
        {
            return Err(job_lease_conflict(&before, lease_session));
        }
        let suppress = suppress_memories || memories_stay_suppressed(&mut tx, &id, actor).await?;
        let n = sqlx::query(
            "UPDATE tasks SET lease_actor_id = ?1, lease_expires_at = ?2, assignee_actor_id = ?1, \
             in_progress_from = CASE WHEN state IN ('backlog', 'ready', 'review') THEN state ELSE in_progress_from END, \
             state = CASE WHEN state IN ('backlog', 'ready', 'review') THEN 'in_progress' ELSE state END, \
             updated_at = MAX(updated_at, ?3), lease_suppress_memories = ?5, \
             lease_session_id = ?6 \
             WHERE id = ?4 AND state NOT IN ('done', 'canceled') \
             AND (lease_actor_id IS NULL OR lease_expires_at <= ?3 OR lease_actor_id = ?1)",
        )
        .bind(&actor.id)
        .bind(now + minutes * MINUTE_MS)
        .bind(now)
        .bind(&id)
        .bind(suppress)
        .bind(lease_session)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if n == 0 {
            let reason = foreign_lease(&before, actor, now)
                .unwrap_or_else(|| format!("{} is {}", before.reference, before.state));
            return Err(Error::Conflict(reason));
        }
        extend_job_tokens(&mut tx, &id).await?;
        super::token_holders::note_task_lease(&mut tx, actor, &id, now).await?;
        if let (Some(SlotClaim::First), Some(gc), Some(job)) = (&slot_claim, group, session) {
            fill_slot(&mut tx, &gc.group, gc.slot, job, now).await?;
        }
        let task = fetch_task(&mut tx, &id).await?;
        // Reclaiming your own lease after it expired is a new claim, not a
        // renewal: work after the gap is a separate stretch. A claim over a
        // broken lease is a new claim even for the lease's own actor: the
        // break cleared it from `before`.
        let renewed = before.lease_actor_id.as_deref() == Some(actor.id.as_str())
            && before.lease_expires_at.is_some_and(|e| e > now);
        let mut data = json!({ "lease_minutes": minutes, "from_state": before.state, "agent": agent_json(agent) });
        if let Some(gc) = group {
            data["group"] = json!(gc.group);
            data["slot"] = json!(gc.slot);
        }
        self.record(
            &mut tx,
            Some(actor),
            scope(&task),
            if renewed {
                "lease_renewed"
            } else {
                "task_claimed"
            },
            data,
        )
        .await?;
        tx.commit().await?;
        Ok(task)
    }

    /// Record a progress note. If the caller holds a live lease, extend it to
    /// at least the default lease length from now. A holder whose lease has
    /// expired but not yet been swept is refused (claim_task again); after
    /// the sweep the call only records the note.
    pub async fn log_progress(&self, actor: &Actor, reference: &str, note: &str) -> Result<Task> {
        if note.trim().is_empty() {
            return Err(Error::Invalid("note is required".into()));
        }
        let id = self.resolve_task(actor, reference).await?.id;
        let mut tx = self.write_tx().await?;
        let now = self.clock.now();
        // A holder whose lease has expired takes the task back with
        // claim_task, which records the claim; progress does not revive it,
        // whether or not the sweeper has run yet.
        let before = fetch_task(&mut tx, &id).await?;
        actor.check_job_task(&before)?;
        if actor.job.is_some() && other_jobs_lease(&before, actor, actor.token_job()) {
            return Err(match before.lease_actor_id {
                Some(_) => job_lease_conflict(&before, actor.token_job()),
                None => Error::Conflict(format!(
                    "job {} holds no lease on {}",
                    actor.token_job().unwrap_or("?"),
                    before.reference
                )),
            });
        }
        if before.lease_actor_id.as_deref() == Some(actor.id.as_str())
            && before.lease_expires_at.is_some_and(|e| e <= now)
        {
            return Err(Error::Conflict(format!(
                "your lease on {} expired; claim_task again",
                before.reference
            )));
        }
        sqlx::query("UPDATE tasks SET lease_expires_at = MAX(lease_expires_at, ?) WHERE id = ? AND lease_actor_id = ?")
            .bind(now + DEFAULT_LEASE_MINUTES * MINUTE_MS)
            .bind(&id)
            .bind(&actor.id)
            .execute(&mut *tx)
            .await?;
        extend_job_tokens(&mut tx, &id).await?;
        super::token_holders::note_task_lease(&mut tx, actor, &id, now).await?;
        let task = fetch_task(&mut tx, &id).await?;
        self.record(
            &mut tx,
            Some(actor),
            scope(&task),
            "progress",
            json!({ "note": note }),
        )
        .await?;
        tx.commit().await?;
        Ok(task)
    }

    /// Give up the lease without finishing. The task moves to `state`
    /// (default `ready`); moving to `ready` or `backlog` also unassigns it.
    /// A `handoff`, if given, is stored in the same transaction.
    pub async fn release_task(
        &self,
        actor: &Actor,
        reference: &str,
        state: Option<TaskState>,
        note: Option<&str>,
        handoff: Option<&NewHandoff>,
        force: bool,
    ) -> Result<Task> {
        self.release_task_job(actor, reference, state, note, handoff, force, None, None)
            .await
    }

    /// [`Service::release_task`] with the releasing job's id and, for a
    /// release made before the worker ran, how the job ended. Only a release
    /// by the lease holder moves the job's group slot.
    #[allow(clippy::too_many_arguments)]
    pub async fn release_task_job(
        &self,
        actor: &Actor,
        reference: &str,
        state: Option<TaskState>,
        note: Option<&str>,
        handoff: Option<&NewHandoff>,
        force: bool,
        job: Option<&str>,
        job_outcome: Option<JobOutcome>,
    ) -> Result<Task> {
        let job = job.map(str::trim).filter(|j| !j.is_empty());
        if let Some(j) = job {
            super::handoffs::check_len("job", j)?;
        }
        let session = handoff.and_then(|h| h.agent.as_ref()?.session_id.as_deref());
        actor.refuse_job_worker("release_task")?;
        actor.check_job_id(job)?;
        actor.check_job_id(session)?;
        let state = state.unwrap_or(TaskState::Ready);
        if state == TaskState::InProgress {
            return Err(Error::Invalid(
                "release to a state other than in_progress".into(),
            ));
        }
        let id = self.resolve_task(actor, reference).await?.id;
        let mut tx = self.write_tx().await?;
        let before = fetch_task(&mut tx, &id).await?;
        actor.check_job_task(&before)?;
        if before.proposed {
            return Err(proposed_conflict(&before));
        }
        if matches!(before.state.as_str(), "done" | "canceled") {
            return Err(Error::Conflict(format!(
                "{} is {}; use update_task to reopen it",
                before.reference, before.state
            )));
        }
        // Releasing to done or canceled finishes the task. A held actor, or
        // one with can_claim off, finishes a task only through complete_task
        // on a live lease; release to ready, review or blocked stays open.
        if matches!(state, TaskState::Done | TaskState::Canceled)
            && (actor.is_held() || !actor.can_claim)
        {
            return Err(Error::Forbidden(format!(
                "{} cannot release {} to {}: a held actor, or one with can_claim off, \
                 finishes a task only with complete_task on a live lease",
                actor.display,
                before.reference,
                state.as_str()
            )));
        }
        let mine = before.lease_actor_id.as_deref() == Some(actor.id.as_str());
        if !mine && force && actor.is_held() {
            return Err(Error::Forbidden(format!(
                "a held actor cannot release a task with force ({} is not leased by you)",
                before.reference
            )));
        }
        if !mine && !force {
            let msg = match &before.lease_holder {
                Some(h) => format!(
                    "{} is leased by {h}, not you; pass force=true to override",
                    before.reference
                ),
                None => format!("{} has no lease to release", before.reference),
            };
            return Err(Error::Conflict(msg));
        }
        // A job's lease is released for that job. `force` by a trusted actor
        // overrides this, as it does another actor's lease.
        let caller = actor.call_session(job.or(session));
        if mine && other_jobs_lease(&before, actor, caller) && (!force || actor.is_held()) {
            return Err(job_lease_conflict(&before, caller));
        }
        if state == TaskState::Done {
            refuse_done(&mut tx, &before).await?;
        }
        // The releasing job: the first of the `job` field, the handoff's
        // session id and, for the holder, the session of its newest claim
        // that fills a slot of the task's groups.
        let claimed = if mine {
            newest_claim_session(&mut tx, &id, &actor.id).await?
        } else {
            None
        };
        let job_id = slot_job(&mut tx, &id, &[job, session, claimed.as_deref()])
            .await?
            .map(|(j, _)| j);
        let handoff_id = match handoff {
            Some(h) => Some(
                insert_handoff(
                    self,
                    &mut tx,
                    actor,
                    &before,
                    h,
                    job_id.as_deref(),
                    Body::Actor,
                )
                .await?
                .id,
            ),
            None => None,
        };
        if mine && let Some(j) = &job_id {
            release_slot(
                &mut tx,
                &id,
                j,
                job_outcome,
                handoff.is_some(),
                self.clock.now(),
            )
            .await?;
        }
        // A parked experiment task waits on a machine: releasing it to
        // blocked with a handoff that parks on experiments marks the wait
        // external, so the attention feed does not page a person. Any other
        // release to blocked leaves the wait unset, as an explicit
        // update_task can refine it. Leaving blocked clears the mark (the
        // tasks_blocked_on_cleared trigger).
        let parks = state == TaskState::Blocked
            && before.labels.iter().any(|l| l == "experiment")
            && handoff.is_some_and(|h| {
                !autobahn_types::experiment::parked_experiments(&h.body).is_empty()
            });
        sqlx::query(
            "UPDATE tasks SET lease_actor_id = NULL, lease_expires_at = NULL, \
             lease_session_id = NULL, lease_suppress_memories = 0, state = ?1, \
             assignee_actor_id = CASE WHEN ?1 IN ('ready', 'backlog') THEN NULL ELSE assignee_actor_id END, \
             blocked_on = CASE WHEN ?4 THEN 'external' ELSE NULL END, \
             updated_at = MAX(updated_at, ?2) WHERE id = ?3",
        )
        .bind(state.as_str())
        .bind(self.clock.now())
        .bind(&id)
        .bind(parks)
        .execute(&mut *tx)
        .await?;
        let task = fetch_task(&mut tx, &id).await?;
        self.record(
            &mut tx,
            Some(actor),
            scope(&task),
            "task_released",
            json!({ "state": state.as_str(), "note": note, "handoff_id": handoff_id, "forced_over": if mine { None } else { before.lease_holder }, "blocked_on": task.blocked_on }),
        )
        .await?;
        memories::source_task_closed(&mut tx, actor, &before.state, &task, self.clock.now())
            .await?;
        let canceled = (state == TaskState::Canceled).then_some(actor);
        after_lease_cleared(self, &mut tx, &id, canceled).await?;
        tx.commit().await?;
        Ok(task)
    }

    /// Finish a task: move it to `done` (or `review`), clear the lease and
    /// record the summary.
    pub async fn complete_task(
        &self,
        actor: &Actor,
        reference: &str,
        summary: &str,
        state: Option<TaskState>,
        agent: Option<&AgentInfo>,
    ) -> Result<Task> {
        let state = state.unwrap_or(TaskState::Done);
        if !matches!(state, TaskState::Done | TaskState::Review) {
            return Err(Error::Invalid(
                "complete_task moves a task to done or review".into(),
            ));
        }
        if summary.trim().is_empty() {
            return Err(Error::Invalid("summary is required".into()));
        }
        validate_agent(agent)?;
        if let Some(role) = actor.role
            && !role.policy().can_complete
        {
            return Err(Error::Forbidden(format!(
                "{} cannot complete tasks: its role {} may not, even on a task it holds the \
                 lease of",
                actor.display,
                role.as_str()
            )));
        }
        actor.check_job_id(agent.and_then(|a| a.session_id.as_deref()))?;
        let id = self.resolve_task(actor, reference).await?.id;
        let mut tx = self.write_tx().await?;
        let before = fetch_task(&mut tx, &id).await?;
        actor.check_job_task(&before)?;
        if before.proposed {
            return Err(proposed_conflict(&before));
        }
        // A held actor cannot change a task's state, and an actor with
        // can_claim off does no task work. Either may complete only a task
        // whose lease it holds (a held actor with can_claim on, such as the
        // maintainer's triage worker, takes one with claim_task).
        let now = self.clock.now();
        if (actor.is_held() || !actor.can_claim)
            && !(before.lease_actor_id.as_deref() == Some(actor.id.as_str())
                && before.lease_expires_at.is_some_and(|e| e > now))
        {
            return Err(Error::Forbidden(format!(
                "{} can complete only a task it holds the lease on ({} is not leased by it, or its lease has expired)",
                actor.display, before.reference
            )));
        }
        if let Some(msg) = foreign_lease(&before, actor, now) {
            return Err(Error::Conflict(msg));
        }
        if matches!(before.state.as_str(), "done" | "canceled") {
            return Err(Error::Conflict(format!(
                "{} is already {}",
                before.reference, before.state
            )));
        }
        if state == TaskState::Done {
            refuse_done(&mut tx, &before).await?;
        }
        sqlx::query(
            "UPDATE tasks SET lease_actor_id = NULL, lease_expires_at = NULL, \
             lease_session_id = NULL, lease_suppress_memories = 0, state = ?, \
             assignee_actor_id = COALESCE(assignee_actor_id, ?), updated_at = MAX(updated_at, ?) \
             WHERE id = ?",
        )
        .bind(state.as_str())
        .bind(&actor.id)
        .bind(now)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
        let task = fetch_task(&mut tx, &id).await?;
        self.record(
            &mut tx,
            Some(actor),
            scope(&task),
            "task_completed",
            json!({ "state": state.as_str(), "summary": summary, "agent": agent_json(agent) }),
        )
        .await?;
        memories::source_task_closed(&mut tx, actor, &before.state, &task, now).await?;
        after_lease_cleared(self, &mut tx, &id, None).await?;
        tx.commit().await?;
        Ok(task)
    }

    /// Clear expired leases. An `in_progress` task claimed from `review` goes
    /// back to `review` and keeps its assignee; other `in_progress` tasks go
    /// back to `ready` and are unassigned; tasks in other states keep their
    /// state. Returns the number of leases cleared.
    pub async fn sweep_expired_leases(&self) -> Result<u64> {
        let mut tx = self.write_tx().await?;
        let now = self.clock.now();
        let expired: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM tasks WHERE lease_actor_id IS NOT NULL AND lease_expires_at <= ?",
        )
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        for id in &expired {
            let before = fetch_task(&mut tx, id).await?;
            // Whether the holder left a handoff after their claim. If not,
            // whoever picks the task up next starts without one, and any
            // unpushed work is only on the holder's machine. Event ids are
            // compared rather than timestamps, which can tie within a
            // millisecond.
            let handoff_since_claim: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM events WHERE task_id = ?1 AND actor_id = ?2 \
                 AND kind = 'handoff_written' AND id > \
                 COALESCE((SELECT MAX(id) FROM events WHERE task_id = ?1 AND kind = 'task_claimed'), 0))",
            )
            .bind(id)
            .bind(&before.lease_actor_id)
            .fetch_one(&mut *tx)
            .await?;
            // `lease_suppress_memories` is kept for the holder's re-claim; see
            // `memories_stay_suppressed`.
            sqlx::query(
                "UPDATE tasks SET lease_actor_id = NULL, lease_expires_at = NULL, \
                 lease_session_id = NULL, \
                 assignee_actor_id = CASE WHEN state = 'in_progress' AND in_progress_from IS NOT 'review' \
                 THEN NULL ELSE assignee_actor_id END, \
                 state = CASE WHEN state != 'in_progress' THEN state \
                 WHEN in_progress_from = 'review' THEN 'review' ELSE 'ready' END, \
                 updated_at = MAX(updated_at, ?) WHERE id = ?",
            )
            .bind(now)
            .bind(id)
            .execute(&mut *tx)
            .await?;
            let to: String = sqlx::query_scalar("SELECT state FROM tasks WHERE id = ?")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
            // `state` is the state before the sweep and `to` the state after.
            self.record(
                &mut tx,
                None,
                scope(&before),
                "lease_expired",
                json!({ "holder": before.lease_holder, "state": before.state, "to": to, "handoff_since_claim": handoff_since_claim }),
            )
            .await?;
            // After lease_expired, so a job that wakes sees the abandon as a
            // lost lease and does not re-claim.
            after_lease_cleared(self, &mut tx, id, None).await?;
        }
        tx.commit().await?;
        Ok(expired.len() as u64)
    }

    /// The first `f.limit` matching tasks: in_progress, review, blocked,
    /// ready, backlog, then done and canceled; by priority, then newest change
    /// first. [`Service::search_tasks_page`] reads past the limit.
    pub async fn search_tasks(&self, actor: &Actor, f: &TaskFilter) -> Result<Vec<Task>> {
        let mut qb = self.task_query(actor, f).await?;
        qb.push(
            " ORDER BY CASE t.state WHEN 'in_progress' THEN 0 WHEN 'review' THEN 1 WHEN 'blocked' THEN 2 \
             WHEN 'ready' THEN 3 WHEN 'backlog' THEN 4 ELSE 5 END, t.priority, t.updated_at DESC LIMIT ",
        )
        .push_bind(f.page_size());
        let mut tasks: Vec<Task> = qb.build_query_as().fetch_all(&self.pool).await?;
        self.fill_stages(&mut tasks).await?;
        Ok(tasks)
    }

    /// One page of at most `f.limit` matching tasks, and the cursor for the
    /// next page, empty when this is the last one. An empty `cursor` reads the
    /// first page.
    ///
    /// Pages are in task id order, not in [`Service::search_tasks`]' order:
    /// an id never changes, and state, priority and `updated_at` do, which
    /// would move a task across a page boundary between two calls. A task that
    /// matches the filter for the whole read is returned exactly once. One
    /// created, or starting or ceasing to match, during the read may or may
    /// not be returned.
    pub async fn search_tasks_page(
        &self,
        actor: &Actor,
        f: &TaskFilter,
        cursor: &str,
    ) -> Result<(Vec<Task>, String)> {
        // The comparison with ids is on text, so only the form ids are stored
        // in is accepted. Any other string, another spelling of a UUID
        // included, compares as some other position and would repeat or skip
        // tasks without an error.
        let canonical =
            uuid::Uuid::try_parse(cursor).is_ok_and(|u| u.hyphenated().to_string() == cursor);
        if !cursor.is_empty() && !canonical {
            return Err(Error::Invalid(format!(
                "unknown cursor {cursor:?}: pass \"\" for the first page, then each result's next_cursor"
            )));
        }
        let limit = f.page_size();
        let mut qb = self.task_query(actor, f).await?;
        // Every id sorts after "". One row past the page tells whether another
        // page follows.
        qb.push(" AND t.id > ")
            .push_bind(cursor.to_string())
            .push(" ORDER BY t.id LIMIT ")
            .push_bind(limit + 1);
        let mut tasks: Vec<Task> = qb.build_query_as().fetch_all(&self.pool).await?;
        let limit = limit as usize;
        let next = if tasks.len() > limit {
            tasks.truncate(limit);
            tasks[limit - 1].id.clone()
        } else {
            String::new()
        };
        self.fill_stages(&mut tasks).await?;
        Ok((tasks, next))
    }

    /// The task rows `actor` can see that match `f`, without order or limit.
    async fn task_query(&self, actor: &Actor, f: &TaskFilter) -> Result<QueryBuilder<Sqlite>> {
        let mut qb = QueryBuilder::<Sqlite>::new(TASK_SELECT);
        push_visible(&mut qb, actor, "p.customer_id");
        let project = if let Some(key) = &f.project {
            let p = self.resolve_project(actor, key).await?;
            qb.push(" AND t.project_id = ").push_bind(p.id.clone());
            Some((key.as_str(), p.id))
        } else {
            if let Some(slug) = &f.customer {
                let c = self.resolve_customer(actor, slug).await?;
                qb.push(" AND p.customer_id = ").push_bind(c.id);
            }
            None
        };
        if let Some(q) = f.query.as_deref().and_then(fts_query) {
            qb.push(" AND t.id IN (SELECT task_id FROM tasks_fts WHERE tasks_fts MATCH ")
                .push_bind(q)
                .push(")");
        }
        if !f.states.is_empty() {
            qb.push(" AND t.state IN (");
            let mut sep = qb.separated(", ");
            for s in &f.states {
                sep.push_bind(s.as_str());
            }
            qb.push(")");
        } else if f.open_only {
            qb.push(" AND t.state NOT IN ('done', 'canceled')");
        }
        match f.workstream.as_deref().map(str::trim) {
            None => {}
            Some("") => {
                qb.push(" AND t.workstream_id IS NULL");
            }
            Some(slug) => {
                let slug = normalize_slug(slug)?;
                let aliased = match &project {
                    Some((key, project_id)) => {
                        let mut conn = self.pool.acquire().await?;
                        super::workstreams::workstream_alias(&mut conn, project_id, key, &slug)
                            .await?
                    }
                    None => None,
                };
                match aliased {
                    Some(id) => {
                        qb.push(" AND t.workstream_id = ").push_bind(id);
                    }
                    None => {
                        qb.push(" AND w.slug = ").push_bind(slug);
                    }
                }
            }
        }
        if let Some(label) = &f.label {
            qb.push(
                " AND EXISTS (SELECT 1 FROM task_labels l WHERE l.task_id = t.id AND l.label = ",
            )
            .push_bind(label.trim().to_lowercase())
            .push(")");
        }
        if let Some(p) = f.proposed {
            qb.push(" AND t.proposed = ").push_bind(p);
        }
        if f.mine {
            qb.push(" AND (t.assignee_actor_id IN (SELECT id FROM actors WHERE user_id = ")
                .push_bind(actor.user_id.clone())
                .push(") OR t.lease_actor_id IN (SELECT id FROM actors WHERE user_id = ")
                .push_bind(actor.user_id.clone())
                .push("))");
        }
        Ok(qb)
    }

    /// Task counts by state for one workstream of a project. An empty
    /// `workstream` counts the tasks with none, as in [`TaskFilter`]. Open
    /// proposed tasks are left out, as in the brief's `counts`.
    pub async fn workstream_state_counts(
        &self,
        actor: &Actor,
        project: &str,
        workstream: &str,
    ) -> Result<BTreeMap<String, i64>> {
        let p = self.resolve_project(actor, project).await?;
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT t.state, COUNT(*) FROM tasks t \
             LEFT JOIN workstreams w ON w.id = t.workstream_id WHERE t.project_id = ",
        );
        qb.push_bind(p.id.clone());
        if workstream.is_empty() {
            qb.push(" AND t.workstream_id IS NULL");
        } else {
            let slug = normalize_slug(workstream)?;
            let mut conn = self.pool.acquire().await?;
            let aliased =
                super::workstreams::workstream_alias(&mut conn, &p.id, project, &slug).await?;
            drop(conn);
            match aliased {
                Some(id) => {
                    qb.push(" AND t.workstream_id = ").push_bind(id);
                }
                None => {
                    qb.push(" AND w.slug = ").push_bind(slug);
                }
            }
        }
        qb.push(" AND NOT ")
            .push(OPEN_PROPOSED)
            .push(" GROUP BY t.state");
        let counts: Vec<(String, i64)> = qb.build_query_as().fetch_all(&self.pool).await?;
        Ok(counts.into_iter().collect())
    }

    /// The tasks of the fleet pipeline (docs/pipeline.md section 4): every
    /// open task of the projects `project_ids`, and every closed one with an
    /// open owner question, with their stages filled. One query, with no row
    /// limit, that reads `body` and `acceptance` as empty strings.
    pub async fn pipeline_tasks(&self, actor: &Actor, project_ids: &[String]) -> Result<Vec<Task>> {
        if project_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = serde_json::to_string(project_ids).map_err(anyhow::Error::from)?;
        let mut qb = QueryBuilder::<Sqlite>::new(TASK_SELECT_NO_TEXT);
        push_visible(&mut qb, actor, "p.customer_id");
        qb.push(" AND t.project_id IN (SELECT value FROM json_each(")
            .push_bind(ids)
            .push(
                ")) AND (t.state NOT IN ('done', 'canceled') OR EXISTS (SELECT 1 \
                 FROM owner_questions q WHERE q.task_id = t.id AND q.state = 'open'))",
            );
        let mut tasks: Vec<Task> = qb.build_query_as().fetch_all(&self.pool).await?;
        self.fill_stages(&mut tasks).await?;
        Ok(tasks)
    }

    /// Tasks in `done` whose last change is at or after `since`, per project
    /// id, for the fleet pipeline's done counts: one query for every project.
    /// A project with none is absent.
    pub async fn done_since_by_project(
        &self,
        actor: &Actor,
        since: i64,
    ) -> Result<HashMap<String, i64>> {
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT t.project_id, COUNT(*) FROM tasks t JOIN projects p ON p.id = t.project_id \
             WHERE t.state = 'done' AND t.updated_at >= ",
        );
        qb.push_bind(since);
        push_visible(&mut qb, actor, "p.customer_id");
        qb.push(" GROUP BY t.project_id");
        let rows: Vec<(String, i64)> = qb.build_query_as().fetch_all(&self.pool).await?;
        Ok(rows.into_iter().collect())
    }

    /// Tasks of `project` in `done` whose last change is at or after `since`,
    /// for the pipeline view's done count. `workstream` narrows it as in
    /// [`Service::workstream_state_counts`]; `None` counts the whole project.
    pub async fn done_since(
        &self,
        actor: &Actor,
        project: &str,
        workstream: Option<&str>,
        since: i64,
    ) -> Result<i64> {
        let p = self.resolve_project(actor, project).await?;
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT COUNT(*) FROM tasks t \
             LEFT JOIN workstreams w ON w.id = t.workstream_id \
             WHERE t.state = 'done' AND t.project_id = ",
        );
        qb.push_bind(p.id.clone());
        qb.push(" AND t.updated_at >= ").push_bind(since);
        match workstream {
            None => {}
            Some("") => {
                qb.push(" AND t.workstream_id IS NULL");
            }
            Some(ws) => {
                let slug = normalize_slug(ws)?;
                let mut conn = self.pool.acquire().await?;
                let aliased =
                    super::workstreams::workstream_alias(&mut conn, &p.id, project, &slug).await?;
                drop(conn);
                match aliased {
                    Some(id) => {
                        qb.push(" AND t.workstream_id = ").push_bind(id);
                    }
                    None => {
                        qb.push(" AND w.slug = ").push_bind(slug);
                    }
                }
            }
        }
        Ok(qb.build_query_scalar().fetch_one(&self.pool).await?)
    }

    /// Resolve a batch of task references (`KEY-N`, including pre-rename and
    /// pre-merge aliases) to their canonical references, live workflow states,
    /// and derived triage status in at most 2 SQLite queries per chunk of
    /// [`TASK_STATES_CHUNK_SIZE`] (200) references (`docs/research-portal.md`
    /// Section 3.2).
    ///
    /// Malformed, missing, or invisible references are omitted from the
    /// returned map. Keys in the returned map are the input strings from
    /// `refs`.
    pub async fn task_states_by_refs(
        &self,
        actor: &Actor,
        refs: &[String],
    ) -> Result<HashMap<String, LiveTaskStatus>> {
        let mut seen: HashSet<&str> = HashSet::with_capacity(refs.len());
        let mut parsed: Vec<(&str, String, i64)> = Vec::new();
        for raw in refs {
            if !seen.insert(raw.as_str()) {
                continue;
            }
            let Some((key, num_str)) = raw.rsplit_once('-') else {
                continue;
            };
            if key.is_empty() {
                continue;
            }
            let Ok(number) = num_str.parse::<i64>() else {
                continue;
            };
            parsed.push((raw.as_str(), key.to_ascii_uppercase(), number));
        }
        if parsed.is_empty() {
            return Ok(HashMap::new());
        }

        let mut out: HashMap<String, LiveTaskStatus> = HashMap::with_capacity(parsed.len());
        for chunk in parsed.chunks(TASK_STATES_CHUNK_SIZE) {
            let wanted_json = serde_json::to_string(chunk).map_err(anyhow::Error::from)?;
            let mut qb = QueryBuilder::<Sqlite>::new(
                "WITH wanted AS ( \
                   SELECT json_extract(value, '$[0]') AS input_ref, \
                          json_extract(value, '$[1]') AS key, \
                          CAST(json_extract(value, '$[2]') AS INTEGER) AS number \
                   FROM json_each(",
            );
            qb.push_bind(wanted_json);
            qb.push(
                ") \
                 ), resolved AS ( \
                   SELECT w.input_ref, \
                     COALESCE( \
                       (SELECT tra.task_id FROM task_ref_aliases tra \
                        WHERE tra.key = w.key AND tra.number = w.number), \
                       (SELECT t.id FROM tasks t \
                        WHERE t.number = w.number AND t.project_id = ( \
                          SELECT p.id FROM projects p WHERE p.key = w.key \
                          UNION ALL \
                          SELECT a.project_id FROM project_key_aliases a \
                          WHERE a.merged = 0 AND a.key = w.key \
                        )) \
                     ) AS task_id \
                   FROM wanted w \
                 ) \
                 SELECT r.input_ref, t.id, p.key || '-' || t.number, p.key, p.status, \
                        t.state, t.proposed, t.priority, t.updated_at \
                 FROM resolved r \
                 JOIN tasks t ON t.id = r.task_id \
                 JOIN projects p ON p.id = t.project_id \
                 WHERE 1=1",
            );
            push_visible(&mut qb, actor, "p.customer_id");

            #[allow(clippy::type_complexity)]
            let rows: Vec<(
                String,
                String,
                String,
                String,
                String,
                String,
                bool,
                i64,
                i64,
            )> = qb.build_query_as().fetch_all(&self.pool).await?;

            if rows.is_empty() {
                continue;
            }

            let mut task_ids: Vec<&str> = rows.iter().map(|r| r.1.as_str()).collect();
            task_ids.sort_unstable();
            task_ids.dedup();
            let ids_json = serde_json::to_string(&task_ids).map_err(anyhow::Error::from)?;

            let meta_rows: Vec<(String, Option<String>, bool, bool)> = sqlx::query_as(
                "SELECT \
                   ids.value AS task_id, \
                   ( \
                     SELECT CASE WHEN e.kind = 'task_accepted' THEN 'accepted' ELSE 'declined' END \
                     FROM events e \
                     WHERE e.task_id = ids.value \
                       AND ( \
                         e.kind = 'task_accepted' \
                         OR (e.kind = 'task_updated' AND json_extract(e.data, '$.declined') = 1) \
                       ) \
                     ORDER BY e.id DESC \
                     LIMIT 1 \
                   ) AS decision_event, \
                   EXISTS( \
                     SELECT 1 FROM task_labels l \
                     WHERE l.task_id = ids.value AND l.label = 'relevant' \
                   ) AS has_relevant, \
                   EXISTS( \
                     SELECT 1 FROM task_labels l \
                     WHERE l.task_id = ids.value AND l.label = 'not-relevant' \
                   ) AS has_not_relevant \
                 FROM json_each(?1) AS ids",
            )
            .bind(ids_json)
            .fetch_all(&self.pool)
            .await?;

            let meta_by_id: HashMap<String, (Option<String>, bool, bool)> = meta_rows
                .into_iter()
                .map(|(id, ev, rel, not_rel)| (id, (ev, rel, not_rel)))
                .collect();

            for (
                input_ref,
                task_id,
                canonical_ref,
                project,
                project_status,
                state_raw,
                proposed,
                priority,
                updated_at,
            ) in rows
            {
                let state = parse_task_state_db(&state_raw)?;
                let (decision_event, has_relevant, has_not_relevant) = meta_by_id
                    .get(&task_id)
                    .map(|(ev, rel, not_rel)| (ev.as_deref(), *rel, *not_rel))
                    .unwrap_or((None, false, false));
                let triage = derive_live_triage(
                    state,
                    proposed,
                    decision_event,
                    has_relevant,
                    has_not_relevant,
                );
                out.insert(
                    input_ref,
                    LiveTaskStatus {
                        canonical_ref,
                        project,
                        project_status,
                        state,
                        proposed,
                        priority,
                        updated_at,
                        triage,
                    },
                );
            }
        }
        Ok(out)
    }

    /// Mark existing open tasks matching `label` proposed in `backlog`, one
    /// write transaction per project (docs/design.md, "Research flags" ->
    /// "Existing flags"). Admin CLI only, so it takes no actor.
    ///
    /// Selects tasks carrying `label` (normalized), created by an actor with
    /// `files_flags = 1`, in `backlog` or `ready`, with `proposed = 0`, no
    /// `task_accepted` event, and neither `relevant` nor `not-relevant`.
    /// Matching tasks that hold a live lease (`lease_expires_at > now`) are
    /// skipped and reported; expired leases are not treated as live and are
    /// cleared when the task is proposed.
    ///
    /// When `project` is `Some`, it resolves by current key or alias
    /// (`project_key_aliases`) and refuses a `<KEY>_MERGED` shell. When
    /// `dry_run` is `true`, reports what would change and writes nothing.
    pub async fn propose_tasks(
        &self,
        label: &str,
        project: Option<&str>,
        dry_run: bool,
    ) -> Result<ProposeTasksReport> {
        let mut normalized = normalize_labels(&[label.to_string()])?;
        let label = normalized.pop().expect("single normalized label");

        let projects: Vec<ProjectRef> = match project {
            Some(raw) => {
                let key = raw.trim().to_ascii_uppercase();
                let mut conn = self.pool.acquire().await?;
                let mut qb = QueryBuilder::<Sqlite>::new(
                    "SELECT p.id, p.customer_id, p.key FROM projects p WHERE ",
                );
                push_key_match(&mut qb, &key);
                let row: Option<(String, String, String)> =
                    qb.build_query_as().fetch_optional(&mut *conn).await?;
                let (id, customer_id, canonical_key) =
                    row.ok_or_else(|| Error::NotFound(format!("project {key:?}")))?;
                refuse_merged(&mut conn, &id).await?;
                vec![ProjectRef {
                    id,
                    customer_id,
                    key: canonical_key,
                }]
            }
            None => {
                let rows: Vec<(String, String, String)> = sqlx::query_as(
                    "SELECT id, customer_id, key FROM projects \
                     WHERE merged_into IS NULL ORDER BY key ASC",
                )
                .fetch_all(&self.pool)
                .await?;
                rows.into_iter()
                    .map(|(id, customer_id, key)| ProjectRef {
                        id,
                        customer_id,
                        key,
                    })
                    .collect()
            }
        };

        let mut report_projects = Vec::new();
        for p in projects {
            if dry_run {
                let mut conn = self.pool.acquire().await?;
                let now = self.clock.now();
                let candidates = select_propose_candidates(&mut conn, &p.id, &label).await?;
                let mut proposed = Vec::new();
                let mut skipped_leased = Vec::new();
                for c in candidates {
                    if c.lease_actor_id.is_some()
                        && let Some(exp) = c.lease_expires_at
                        && exp > now
                    {
                        skipped_leased.push(SkippedLeasedTask {
                            reference: c.reference,
                            lease_holder: c.lease_holder,
                            lease_expires_at: exp,
                        });
                    } else {
                        proposed.push(c.reference);
                    }
                }
                if !proposed.is_empty() || !skipped_leased.is_empty() {
                    report_projects.push(ProposeProjectReport {
                        project: p.key,
                        proposed,
                        skipped_leased,
                    });
                }
            } else {
                let mut tx = self.write_tx().await?;
                let now = self.clock.now();
                let candidates = select_propose_candidates(&mut tx, &p.id, &label).await?;
                let mut proposed = Vec::new();
                let mut skipped_leased = Vec::new();
                for c in candidates {
                    if c.lease_actor_id.is_some()
                        && let Some(exp) = c.lease_expires_at
                        && exp > now
                    {
                        skipped_leased.push(SkippedLeasedTask {
                            reference: c.reference,
                            lease_holder: c.lease_holder,
                            lease_expires_at: exp,
                        });
                        continue;
                    }
                    let stamp = next_proposed_updated_at(c.updated_at, now);
                    sqlx::query(concat!(
                        "UPDATE tasks SET proposed = 1, state = 'backlog', updated_at = ?1",
                        ", lease_actor_id = NULL, lease_expires_at = NULL, lease_session_id = NULL, lease_suppress_memories = 0",
                        " WHERE id = ?2"
                    ))
                    .bind(stamp)
                    .bind(&c.id)
                    .execute(&mut *tx)
                    .await?;
                    let mut data = serde_json::Map::new();
                    data.insert("reproposed".into(), json!(true));
                    if c.state != TaskState::Backlog.as_str() {
                        data.insert(
                            "state".into(),
                            json!({ "from": c.state, "to": TaskState::Backlog.as_str() }),
                        );
                    }
                    self.record(
                        &mut tx,
                        None,
                        EventScope {
                            customer_id: &p.customer_id,
                            project_id: Some(&p.id),
                            task_id: Some(&c.id),
                            doc_id: None,
                        },
                        "task_updated",
                        data.into(),
                    )
                    .await?;
                    after_lease_cleared(self, &mut tx, &c.id, None).await?;
                    proposed.push(c.reference);
                }
                if !proposed.is_empty() {
                    tx.commit().await?;
                }
                if !proposed.is_empty() || !skipped_leased.is_empty() {
                    report_projects.push(ProposeProjectReport {
                        project: p.key,
                        proposed,
                        skipped_leased,
                    });
                }
            }
        }

        Ok(ProposeTasksReport {
            label,
            dry_run,
            projects: report_projects,
        })
    }
}
