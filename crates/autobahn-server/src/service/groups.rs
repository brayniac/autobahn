//! Attempt groups, stage 1 (docs/design.md, "Attempt groups"): several
//! dispatched jobs of one task, run one after another under the task's
//! ordinary lease, from one base commit and one prompt.
//!
//! The server keeps the group and its slots. A slot is filled by a job's
//! `claim_task` with `group` and `slot`, and ended by the job's handoff, its
//! release or its attempt upload. While a group is `open` or `abandoning`,
//! a claim without the group and a move to `done` are refused. A pending
//! abandon (`abandoning`) is applied by every transaction that clears the
//! task's lease, through [`after_lease_cleared`].

use serde_json::json;
use sqlx::SqliteConnection;

use super::handoffs::{check_len, validate_code};
use super::stored::{listed, stored};
use super::tasks::{fetch_task, scope};
use super::{Service, unique_to_conflict};
use crate::error::{Error, Result};
use crate::model::{Actor, CodeRef, Group, GroupSlot, GroupState, JobOutcome, SlotState, Task, ts};

/// Most slots a group may have, counting replaced ones.
pub const MAX_GROUP_SLOTS: usize = 32;
/// Largest abandon reason, in bytes.
const MAX_REASON_BYTES: usize = 4 * 1024;

/// What `create_group` records.
#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
pub struct NewGroup {
    /// Task reference, e.g. "WEB-12".
    pub task: String,
    /// The group id, chosen by the client: `g` followed by a job id's form.
    pub group: String,
    /// Repository URL every job of the group pushes to.
    pub repo: String,
    /// The commit every job starts from.
    pub base_commit: String,
    /// The handoff the prompt carries; omit for none.
    #[serde(default)]
    pub handoff_id: Option<String>,
    /// sha256 (64 hex) of the rendered prompt.
    pub prompt_sha256: String,
    /// sha256 (64 hex) of the task's title, body and acceptance criteria at
    /// creation.
    pub task_text_sha256: String,
    /// The planned workers, one slot each, in slot order.
    pub workers: Vec<String>,
}

/// What `add_group_jobs` returns: the group and the slots the request added.
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct GroupJobsAdded {
    pub group: Group,
    /// The slot numbers this request added.
    pub slots: Vec<i64>,
}

#[derive(sqlx::FromRow)]
pub(crate) struct GroupRow {
    pub id: String,
    pub task_id: String,
    pub created_by: String,
    pub repo: String,
    pub base_commit: String,
    pub handoff_id: Option<String>,
    pub prompt_sha256: String,
    pub task_text_sha256: String,
    pub workers: String,
    pub state: String,
    pub abandon_reason: Option<String>,
    pub abandoned_by: Option<String>,
}

impl GroupRow {
    /// The group's state; an unknown one is an error (`super::stored`).
    pub fn state(&self) -> Result<GroupState> {
        stored(|| format!("group {}", self.id), &self.state)
    }
}

macro_rules! group_row_sql {
    ($where:literal) => {
        concat!(
            "SELECT id, task_id, created_by, repo, base_commit, handoff_id, prompt_sha256, \
             task_text_sha256, workers, state, abandon_reason, abandoned_by FROM attempt_groups ",
            $where
        )
    };
}

#[derive(sqlx::FromRow)]
struct SlotRow {
    slot: i64,
    worker: String,
    state: String,
    job_id: Option<String>,
    claimed_at: Option<i64>,
    replaces_job_id: Option<String>,
    start_failures: i64,
}

/// A slot's state; an unknown one is an error (`super::stored`).
fn slot_state(group: &str, s: &str) -> Result<SlotState> {
    stored(|| format!("a slot of group {group}"), s)
}

pub(crate) async fn group_row(conn: &mut SqliteConnection, id: &str) -> Result<Option<GroupRow>> {
    Ok(sqlx::query_as(group_row_sql!("WHERE id = ?"))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?)
}

/// The task's `open` or `abandoning` group, if any.
pub(crate) async fn live_group(
    conn: &mut SqliteConnection,
    task_id: &str,
) -> Result<Option<GroupRow>> {
    Ok(sqlx::query_as(group_row_sql!(
        "WHERE task_id = ? AND state IN ('open', 'abandoning')"
    ))
    .bind(task_id)
    .fetch_optional(&mut *conn)
    .await?)
}

/// A newer group on the same task that keeps an older group from being
/// selected or reopened.
pub(crate) struct NewerGroup {
    pub id: String,
    pub state: GroupState,
    pub has_attempt: bool,
}

/// The task's newest group created after `group_id` that counts against it,
/// if any. A newer group that never ran (`abandoned`, with no attempt, and
/// whose every remaining slot is `canceled`) is ignored. The row id orders
/// them: group ids are the caller's, and the clock can step back.
pub(crate) async fn newer_group(
    conn: &mut SqliteConnection,
    task_id: &str,
    group_id: &str,
) -> Result<Option<NewerGroup>> {
    let row: Option<(String, String, bool)> = sqlx::query_as(
        "SELECT g.id, g.state, \
         EXISTS (SELECT 1 FROM attempts a WHERE a.group_id = g.id) \
         FROM attempt_groups g \
         WHERE g.task_id = ?1 \
         AND g.rowid > (SELECT rowid FROM attempt_groups WHERE id = ?2) \
         AND (g.state != 'abandoned' \
              OR EXISTS (SELECT 1 FROM attempts a WHERE a.group_id = g.id) \
              OR EXISTS (SELECT 1 FROM group_jobs j WHERE j.group_id = g.id AND j.state != 'canceled')) \
         ORDER BY g.rowid DESC LIMIT 1",
    )
    .bind(task_id)
    .bind(group_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((id, state, has_attempt)) = row else {
        return Ok(None);
    };
    Ok(Some(NewerGroup {
        state: stored(|| format!("group {id}"), &state)?,
        id,
        has_attempt,
    }))
}

/// An earlier group on the same task that actually takes a selection: the
/// newest earlier group (by `rowid`) that is `finished`, or `abandoned` with
/// an attempt, provided no newer counting group (`newer_group`) blocks it.
/// Used only to point at a selectable group when the one asked about was
/// abandoned with no attempt.
pub(crate) async fn earlier_selectable_group(
    conn: &mut SqliteConnection,
    task_id: &str,
    group_id: &str,
) -> Result<Option<(String, GroupState)>> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT g.id, g.state FROM attempt_groups g \
         WHERE g.task_id = ?1 \
         AND g.rowid < (SELECT rowid FROM attempt_groups WHERE id = ?2) \
         AND (g.state = 'finished' \
              OR (g.state = 'abandoned' AND EXISTS (SELECT 1 FROM attempts a WHERE a.group_id = g.id))) \
         ORDER BY g.rowid DESC LIMIT 1",
    )
    .bind(task_id)
    .bind(group_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((id, state)) = row else {
        return Ok(None);
    };
    if newer_group(&mut *conn, task_id, &id).await?.is_some() {
        return Ok(None);
    }
    let state = stored(|| format!("group {id}"), &state)?;
    Ok(Some((id, state)))
}

/// What to do next when a newer group keeps this one from being selected or
/// reopened (docs/design.md, "Attempt groups", section 4).
pub(crate) fn next_step_after_newer_group(newer: &NewerGroup) -> String {
    match newer.state {
        GroupState::Finished => format!("select on {}", newer.id),
        GroupState::Open | GroupState::Abandoning => {
            format!("select on {} once it ends", newer.id)
        }
        GroupState::Abandoned if newer.has_attempt => format!("select on {}", newer.id),
        GroupState::Abandoned => {
            format!(
                "select on {} once its attempt arrives, or start a new group",
                newer.id
            )
        }
    }
}

async fn has_selection(conn: &mut SqliteConnection, group_id: &str) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM group_selections WHERE group_id = ?)")
            .bind(group_id)
            .fetch_one(&mut *conn)
            .await?,
    )
}

/// The view of a group.
pub(crate) async fn fetch_group(conn: &mut SqliteConnection, id: &str) -> Result<Group> {
    let row: (String, String, String, i64) = sqlx::query_as(
        "SELECT p.key || '-' || t.number, an.display, g.state, g.created_at \
         FROM attempt_groups g JOIN tasks t ON t.id = g.task_id JOIN projects p ON p.id = t.project_id \
         JOIN actor_names an ON an.id = g.created_by WHERE g.id = ?",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    let g = group_row(conn, id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("group {id:?}")))?;
    let slots: Vec<SlotRow> = sqlx::query_as(
        "SELECT slot, worker, state, job_id, claimed_at, replaces_job_id, start_failures \
         FROM group_jobs WHERE group_id = ? ORDER BY slot",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    let selected = has_selection(conn, id).await?;
    let slots = slots
        .into_iter()
        .map(|s| {
            Ok(GroupSlot {
                slot: s.slot,
                worker: s.worker,
                state: slot_state(id, &s.state)?,
                job_id: s.job_id,
                claimed_at: s.claimed_at.map(ts::fmt),
                replaces_job_id: s.replaces_job_id,
                start_failures: s.start_failures,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Group {
        id: g.id.clone(),
        task: row.0,
        state: g.state()?,
        created_by: row.1,
        created_at: ts::fmt(row.3),
        repo: g.repo,
        base_commit: g.base_commit,
        handoff_id: g.handoff_id,
        prompt_sha256: g.prompt_sha256,
        task_text_sha256: g.task_text_sha256,
        abandon_reason: g.abandon_reason,
        selected,
        slots,
    })
}

/// The group a job id belongs to, among `task_id`'s groups: (group id,
/// slot, slot state).
pub(crate) async fn slot_of_job(
    conn: &mut SqliteConnection,
    task_id: &str,
    job_id: &str,
) -> Result<Option<(String, i64, SlotState)>> {
    let row: Option<(String, i64, String)> = sqlx::query_as(
        "SELECT j.group_id, j.slot, j.state FROM group_jobs j \
         JOIN attempt_groups g ON g.id = j.group_id WHERE g.task_id = ? AND j.job_id = ?",
    )
    .bind(task_id)
    .bind(job_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((g, s, st)) = row else {
        return Ok(None);
    };
    let st = slot_state(&g, &st)?;
    Ok(Some((g, s, st)))
}

/// An `open` group moves to `finished` when no slot is planned or claimed. Only an `open` group finishes; an `abandoning` one becomes
/// `abandoned` when the lease ends. Records no task event: it can happen
/// while a job holds the lease (an attempt upload before the release), and
/// the client's lease check treats an unexpected event as a lost lease.
async fn maybe_finish(conn: &mut SqliteConnection, group_id: &str, now: i64) -> Result<()> {
    sqlx::query(
        "UPDATE attempt_groups SET state = 'finished', updated_at = ?1 \
         WHERE id = ?2 AND state = 'open' AND NOT EXISTS (SELECT 1 FROM group_jobs \
         WHERE group_id = ?2 AND state IN ('planned', 'claimed'))",
    )
    .bind(now)
    .bind(group_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// End the job's slot if it is `claimed`: its handoff or its attempt
/// arrived.
pub(crate) async fn end_job_slot(
    conn: &mut SqliteConnection,
    task_id: &str,
    job_id: &str,
    now: i64,
) -> Result<()> {
    if let Some((g, slot, SlotState::Claimed)) = slot_of_job(conn, task_id, job_id).await? {
        set_slot(conn, &g, slot, SlotState::Ended, now).await?;
        maybe_finish(conn, &g, now).await?;
    }
    Ok(())
}

/// Move a slot to `state`, one of `ended`, `canceled` or `replaced`, at
/// `now`. `ended_at` is set on the first such move only, so a slot that was
/// `ended` or `canceled` keeps its end time when it is `replaced`.
async fn set_slot(
    conn: &mut SqliteConnection,
    group_id: &str,
    slot: i64,
    state: SlotState,
    now: i64,
) -> Result<()> {
    debug_assert!(matches!(
        state,
        SlotState::Ended | SlotState::Canceled | SlotState::Replaced
    ));
    sqlx::query(
        "UPDATE group_jobs SET state = ?, ended_at = COALESCE(ended_at, ?) \
         WHERE group_id = ? AND slot = ?",
    )
    .bind(state.as_str())
    .bind(now)
    .bind(group_id)
    .bind(slot)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The slot transition for a release by the lease holder whose job is
/// `job_id` (docs/design.md, "Slot transitions"): `job_outcome` first, else
/// a handoff ends the slot, else the release is taken as `not_started`.
pub(crate) async fn release_slot(
    conn: &mut SqliteConnection,
    task_id: &str,
    job_id: &str,
    outcome: Option<JobOutcome>,
    with_handoff: bool,
    now: i64,
) -> Result<()> {
    let Some((g, slot, SlotState::Claimed)) = slot_of_job(conn, task_id, job_id).await? else {
        return Ok(());
    };
    match (outcome, with_handoff) {
        (Some(JobOutcome::Canceled), _) => {
            set_slot(conn, &g, slot, SlotState::Canceled, now).await?
        }
        (Some(JobOutcome::NotStarted), _) | (None, false) => {
            sqlx::query(
                "UPDATE group_jobs SET state = 'planned', job_id = NULL, claimed_at = NULL, \
                 start_failures = start_failures + 1 WHERE group_id = ? AND slot = ?",
            )
            .bind(&g)
            .bind(slot)
            .execute(&mut *conn)
            .await?;
            return Ok(());
        }
        (None, true) => set_slot(conn, &g, slot, SlotState::Ended, now).await?,
    }
    maybe_finish(conn, &g, now).await
}

/// Move a group to `abandoned`: drop its planned slots and record
/// `group_abandoned` as `actor_id`.
async fn abandon_now(
    svc: &Service,
    conn: &mut SqliteConnection,
    task: &Task,
    group_id: &str,
    actor_id: Option<&str>,
    reason: &str,
) -> Result<()> {
    let now = svc.clock.now();
    let dropped: Vec<i64> = sqlx::query_scalar(
        "DELETE FROM group_jobs WHERE group_id = ? AND state = 'planned' RETURNING slot",
    )
    .bind(group_id)
    .fetch_all(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE attempt_groups SET state = 'abandoned', abandon_reason = ?, \
         abandoned_by = COALESCE(abandoned_by, ?), updated_at = ? WHERE id = ?",
    )
    .bind(reason)
    .bind(actor_id)
    .bind(now)
    .bind(group_id)
    .execute(&mut *conn)
    .await?;
    let mut dropped = dropped;
    dropped.sort_unstable();
    svc.record_by(
        conn,
        actor_id,
        scope(task),
        "group_abandoned",
        json!({ "group": group_id, "reason": reason, "dropped_slots": dropped }),
    )
    .await
}

/// Run by every transaction that clears the task's lease, after the event
/// that records it. A move to `canceled` abandons the task's live group;
/// otherwise a pending abandon (`abandoning`) is applied.
pub(crate) async fn after_lease_cleared(
    svc: &Service,
    conn: &mut SqliteConnection,
    task_id: &str,
    canceled_by: Option<&Actor>,
) -> Result<()> {
    let Some(g) = live_group(conn, task_id).await? else {
        return Ok(());
    };
    let task = fetch_task(conn, task_id).await?;
    match (canceled_by, g.state()?) {
        (Some(actor), _) => {
            let reason = g
                .abandon_reason
                .clone()
                .unwrap_or_else(|| "task canceled".to_string());
            abandon_now(svc, conn, &task, &g.id, Some(&actor.id), &reason).await
        }
        (None, GroupState::Abandoning) => {
            let reason = g.abandon_reason.clone().unwrap_or_default();
            abandon_now(svc, conn, &task, &g.id, g.abandoned_by.as_deref(), &reason).await
        }
        _ => Ok(()),
    }
}

/// Refuse a move to `done` while the task has an open or abandoning group.
pub(crate) async fn refuse_done(conn: &mut SqliteConnection, task: &Task) -> Result<()> {
    if let Some(g) = live_group(conn, &task.id).await? {
        return Err(Error::Conflict(format!(
            "{} has attempt group {} ({}); it cannot move to done until the group is finished \
             or abandoned (abandon_group)",
            task.reference, g.id, g.state
        )));
    }
    Ok(())
}

/// The error for a claim without `group` while the task has a live group.
pub(crate) fn group_claim_conflict(task: &Task, g: &GroupRow) -> Error {
    Error::Conflict(format!(
        "{} has attempt group {} ({}); only its jobs claim the task (claim_task with group and \
         slot) until it is finished or abandoned (abandon_group)",
        task.reference, g.id, g.state
    ))
}

/// What a claim with `group` and `slot` is.
pub(crate) enum SlotClaim {
    /// A planned slot's first claim.
    First,
    /// The slot's own job re-claiming its lease.
    Reclaim,
}

/// Check a claim of `slot` of `group` by job `session` on `task`, read in
/// the claim's transaction (docs/design.md, "Leases").
pub(crate) async fn check_slot_claim(
    conn: &mut SqliteConnection,
    task: &Task,
    group: &str,
    slot: i64,
    session: &str,
) -> Result<SlotClaim> {
    let g = group_row(conn, group)
        .await?
        .filter(|g| g.task_id == task.id)
        .ok_or_else(|| Error::NotFound(format!("group {group:?} of {}", task.reference)))?;
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT state, job_id FROM group_jobs WHERE group_id = ? AND slot = ?")
            .bind(group)
            .bind(slot)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((state, job)) = row else {
        // An abandoned group's planned slots are dropped.
        if g.state()? != GroupState::Open {
            return Err(Error::Conflict(format!(
                "group {group} is {}; no slot of it is started",
                g.state
            )));
        }
        return Err(Error::NotFound(format!("slot {slot} of group {group}")));
    };
    let group_state = g.state()?;
    match slot_state(group, &state)? {
        SlotState::Claimed if job.as_deref() == Some(session) && group_state.is_live() => {
            Ok(SlotClaim::Reclaim)
        }
        SlotState::Planned => {
            if group_state != GroupState::Open {
                return Err(Error::Conflict(format!(
                    "group {group} is {}; no slot of it is started",
                    g.state
                )));
            }
            if task.lease_actor_id.is_some() {
                return Err(Error::Conflict(format!(
                    "{} has a lease (held by {}); a group slot is first claimed only while the \
                     task has none",
                    task.reference,
                    task.lease_holder.as_deref().unwrap_or("?")
                )));
            }
            let running: Option<i64> = sqlx::query_scalar(
                "SELECT slot FROM group_jobs WHERE group_id = ? AND state = 'claimed' LIMIT 1",
            )
            .bind(group)
            .fetch_optional(&mut *conn)
            .await?;
            if let Some(other) = running {
                return Err(Error::Conflict(format!(
                    "slot {other} of group {group} is claimed; the next slot starts after it ends"
                )));
            }
            Ok(SlotClaim::First)
        }
        // Reached by the slot's own job after a pending abandon was applied
        // when its lease was cleared.
        SlotState::Claimed if job.as_deref() == Some(session) => Err(Error::Conflict(format!(
            "group {group} is {}; slot {slot} is not re-claimed",
            g.state
        ))),
        s => Err(Error::Conflict(format!(
            "slot {slot} of group {group} is {} by another job",
            s.as_str()
        ))),
    }
}

/// Fill a planned slot with `job` in the claim's transaction.
pub(crate) async fn fill_slot(
    conn: &mut SqliteConnection,
    group: &str,
    slot: i64,
    job: &str,
    now: i64,
) -> Result<()> {
    sqlx::query(
        "UPDATE group_jobs SET state = 'claimed', job_id = ?, claimed_at = ? \
         WHERE group_id = ? AND slot = ? AND state = 'planned'",
    )
    .bind(job)
    .bind(now)
    .bind(group)
    .bind(slot)
    .execute(&mut *conn)
    .await
    .map_err(|e| unique_to_conflict(e, || format!("job {job} already fills a slot of a group")))?;
    Ok(())
}

fn check_sha256(name: &str, v: &str) -> Result<String> {
    let v = v.trim().to_ascii_lowercase();
    if v.len() != 64 || !v.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Invalid(format!("{name} must be 64 hex characters")));
    }
    Ok(v)
}

fn check_workers(workers: &[String]) -> Result<Vec<String>> {
    if workers.is_empty() {
        return Err(Error::Invalid(
            "workers must list at least one worker".into(),
        ));
    }
    if workers.len() > MAX_GROUP_SLOTS {
        return Err(Error::Invalid(format!(
            "a group has at most {MAX_GROUP_SLOTS} slots"
        )));
    }
    workers
        .iter()
        .map(|w| {
            let w = w.trim();
            if w.is_empty() {
                return Err(Error::Invalid("a worker name is empty".into()));
            }
            check_len("worker", w)?;
            Ok(w.to_string())
        })
        .collect()
}

/// A group id visible to `actor`: the row and its task.
pub(crate) async fn visible_group(
    svc: &Service,
    actor: &Actor,
    id: &str,
) -> Result<(GroupRow, Task)> {
    let not_found = || Error::NotFound(format!("group {id:?}"));
    let reference: Option<String> = sqlx::query_scalar(
        "SELECT p.key || '-' || t.number FROM attempt_groups g JOIN tasks t ON t.id = g.task_id \
         JOIN projects p ON p.id = t.project_id WHERE g.id = ?",
    )
    .bind(id)
    .fetch_optional(&svc.pool)
    .await?;
    let reference = reference.ok_or_else(not_found)?;
    // Visibility: a caller who cannot see the task cannot see its group.
    let task = svc
        .resolve_task(actor, &reference)
        .await
        .map_err(|_| not_found())?;
    let mut conn = svc.pool.acquire().await?;
    let g = group_row(&mut conn, id).await?.ok_or_else(not_found)?;
    Ok((g, task))
}

/// Whether `actor` may change `g`, a group of `task`. A job token may only
/// for a group of its own task, whoever created it.
fn may_manage(actor: &Actor, g: &GroupRow, task: &Task) -> Result<()> {
    actor.check_job_task(task)?;
    if actor.id == g.created_by || !actor.is_held() {
        return Ok(());
    }
    Err(Error::Forbidden(format!(
        "{} cannot change group {}: only its creator or a trusted actor can",
        actor.display, g.id
    )))
}

impl Service {
    /// Create an attempt group and one planned slot per worker. Idempotent
    /// on the group id: a repeat with the same arguments returns the group
    /// and records no event, before any other check.
    pub async fn create_group(&self, actor: &Actor, new: &NewGroup) -> Result<Group> {
        let group = new.group.trim();
        check_len("group", group)?;
        if !autobahn_types::is_group_id(group) {
            return Err(Error::Invalid(format!(
                "group must be `g` followed by a job id, e.g. g19a2b3c4-123-1-0a1b2c3d: {group:?}"
            )));
        }
        let code = validate_code(&CodeRef {
            repo: new.repo.clone(),
            branch: None,
            commit: new.base_commit.clone(),
        })?;
        let prompt = check_sha256("prompt_sha256", &new.prompt_sha256)?;
        let text = check_sha256("task_text_sha256", &new.task_text_sha256)?;
        let workers = check_workers(&new.workers)?;
        let workers_json = serde_json::to_string(&workers).map_err(anyhow::Error::from)?;
        let handoff_id = new
            .handoff_id
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(String::from);
        if let Some(h) = &handoff_id {
            check_len("handoff_id", h)?;
        }
        if !actor.can_claim || actor.is_held() {
            return Err(Error::Forbidden(format!(
                "{} cannot create attempt groups: it takes a trusted actor whose can_claim is on",
                actor.display
            )));
        }
        let task = self.resolve_task(actor, &new.task).await?;
        let mut tx = self.write_tx().await?;
        if let Some(g) = group_row(&mut tx, group).await? {
            let same = g.task_id == task.id
                && g.repo == code.repo
                && g.base_commit == code.commit
                && g.handoff_id == handoff_id
                && g.prompt_sha256 == prompt
                && g.task_text_sha256 == text
                && g.workers == workers_json;
            if !same {
                return Err(Error::Conflict(format!(
                    "group {group} exists with other arguments"
                )));
            }
            return fetch_group(&mut tx, group).await;
        }
        let task = fetch_task(&mut tx, &task.id).await?;
        if task.proposed {
            return Err(Error::Conflict(format!(
                "{} is proposed; a trusted actor accepts it first",
                task.reference
            )));
        }
        if autobahn_types::task_state_closed(&task.state) {
            return Err(Error::Conflict(format!(
                "{} is {}; a closed task takes no attempt group",
                task.reference, task.state
            )));
        }
        if task.labels.iter().any(|l| l == "experiment") {
            return Err(Error::Invalid(format!(
                "{} is an experiment task; experiment tasks are dispatched one job at a time",
                task.reference
            )));
        }
        if task.lease_actor_id.is_some() {
            return Err(Error::Conflict(format!(
                "{} has a lease (held by {}); create the group once the task has none",
                task.reference,
                task.lease_holder.as_deref().unwrap_or("?")
            )));
        }
        if let Some(g) = live_group(&mut tx, &task.id).await? {
            return Err(Error::Conflict(format!(
                "{} already has attempt group {} ({})",
                task.reference, g.id, g.state
            )));
        }
        if let Some(h) = &handoff_id {
            let ok: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM handoffs WHERE id = ? AND task_id = ? AND group_id IS NULL",
            )
            .bind(h)
            .bind(&task.id)
            .fetch_optional(&mut *tx)
            .await?;
            if ok.is_none() {
                return Err(Error::Invalid(format!(
                    "handoff {h} is not a task handoff of {}",
                    task.reference
                )));
            }
        }
        let now = self.clock.now();
        sqlx::query(
            "INSERT INTO attempt_groups (id, task_id, created_by, created_at, repo, base_commit, \
             handoff_id, prompt_sha256, task_text_sha256, workers, state, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'open', ?)",
        )
        .bind(group)
        .bind(&task.id)
        .bind(&actor.id)
        .bind(now)
        .bind(&code.repo)
        .bind(&code.commit)
        .bind(&handoff_id)
        .bind(&prompt)
        .bind(&text)
        .bind(&workers_json)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        for (slot, w) in workers.iter().enumerate() {
            sqlx::query(
                "INSERT INTO group_jobs (group_id, slot, worker, state) VALUES (?, ?, ?, 'planned')",
            )
            .bind(group)
            .bind(slot as i64)
            .bind(w)
            .execute(&mut *tx)
            .await?;
        }
        self.record(
            &mut tx,
            Some(actor),
            scope(&task),
            "group_created",
            json!({
                "group": group,
                "workers": workers,
                "repo": code.repo,
                "base_commit": code.commit,
                "handoff_id": handoff_id,
            }),
        )
        .await?;
        let view = fetch_group(&mut tx, group).await?;
        tx.commit().await?;
        Ok(view)
    }

    /// Add planned slots to a group, or re-run one job (`replaces`).
    /// Idempotent on `request`: a repeat with the same arguments returns the
    /// slots it added and records no event, before any other check.
    pub async fn add_group_jobs(
        &self,
        actor: &Actor,
        group: &str,
        request: &str,
        workers: &[String],
        replaces: Option<&str>,
    ) -> Result<GroupJobsAdded> {
        let request = request.trim();
        if request.is_empty() {
            return Err(Error::Invalid("request is required".into()));
        }
        check_len("request", request)?;
        let workers = check_workers(workers)?;
        let replaces = replaces.map(str::trim).filter(|r| !r.is_empty());
        if let Some(r) = replaces {
            check_len("replaces", r)?;
            if workers.len() != 1 {
                return Err(Error::Invalid(
                    "replaces re-runs one job: give exactly one worker".into(),
                ));
            }
        }
        let args = json!({ "workers": workers, "replaces": replaces }).to_string();
        let (g, task) = visible_group(self, actor, group).await?;
        may_manage(actor, &g, &task)?;
        let mut tx = self.write_tx().await?;
        let prior: Option<(String, String)> = sqlx::query_as(
            "SELECT args, slots FROM group_requests WHERE group_id = ? AND request = ?",
        )
        .bind(group)
        .bind(request)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((prior_args, slots)) = prior {
            if prior_args != args {
                return Err(Error::Conflict(format!(
                    "request {request} of group {group} was sent with other arguments: {prior_args}"
                )));
            }
            let slots: Vec<i64> = serde_json::from_str(&slots).unwrap_or_default();
            let group = fetch_group(&mut tx, group).await?;
            return Ok(GroupJobsAdded { group, slots });
        }
        let task = fetch_task(&mut tx, &task.id).await?;
        let g = group_row(&mut tx, group)
            .await?
            .ok_or_else(|| Error::NotFound(format!("group {group:?}")))?;
        if has_selection(&mut tx, group).await? {
            return Err(Error::Conflict(format!(
                "group {group} has a selection; it takes no more slots"
            )));
        }
        match g.state()? {
            GroupState::Abandoning | GroupState::Abandoned => {
                return Err(Error::Conflict(format!(
                    "group {group} is {}; it takes no more slots",
                    g.state
                )));
            }
            GroupState::Finished => {
                if let Some(other) = live_group(&mut tx, &task.id).await? {
                    return Err(Error::Conflict(format!(
                        "{} has another attempt group, {} ({}); group {group} cannot reopen; \
                         select on {} once it ends",
                        task.reference, other.id, other.state, other.id
                    )));
                }
                if let Some(newer) = newer_group(&mut tx, &task.id, &g.id).await? {
                    let next = next_step_after_newer_group(&newer);
                    return Err(Error::Conflict(format!(
                        "{} has a newer attempt group {} ({}); group {group} cannot reopen \
                         because its attempts could not be selected; {next}",
                        task.reference,
                        newer.id,
                        newer.state.as_str()
                    )));
                }
            }
            GroupState::Open => {}
        }
        if autobahn_types::task_state_closed(&task.state) {
            return Err(Error::Conflict(format!(
                "{} is {}; a closed task takes no more group jobs",
                task.reference, task.state
            )));
        }
        if task.lease_actor_id.is_some() {
            return Err(Error::Conflict(format!(
                "{} has a lease (held by {}); add group jobs once the task has none",
                task.reference,
                task.lease_holder.as_deref().unwrap_or("?")
            )));
        }
        if let Some(r) = replaces {
            let row: Option<(i64, String)> = sqlx::query_as(
                "SELECT slot, state FROM group_jobs WHERE group_id = ? AND job_id = ?",
            )
            .bind(group)
            .bind(r)
            .fetch_optional(&mut *tx)
            .await?;
            let (slot, state) =
                row.ok_or_else(|| Error::NotFound(format!("job {r} in group {group}")))?;
            match slot_state(group, &state)? {
                SlotState::Canceled | SlotState::Claimed => {}
                SlotState::Ended => {
                    let succeeded: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM attempts WHERE group_id = ? AND job_id = ? \
                         AND outcome = 'succeeded')",
                    )
                    .bind(group)
                    .bind(r)
                    .fetch_one(&mut *tx)
                    .await?;
                    if succeeded {
                        return Err(Error::Conflict(format!(
                            "job {r} ended with a succeeded attempt; only a failed or missing \
                             attempt is re-run"
                        )));
                    }
                }
                s => {
                    return Err(Error::Conflict(format!(
                        "job {r}'s slot is {}; it cannot be replaced",
                        s.as_str()
                    )));
                }
            }
            set_slot(&mut tx, group, slot, SlotState::Replaced, self.clock.now()).await?;
        }
        let (count, next): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(MAX(slot) + 1, 0) FROM group_jobs WHERE group_id = ?",
        )
        .bind(group)
        .fetch_one(&mut *tx)
        .await?;
        if count as usize + workers.len() > MAX_GROUP_SLOTS {
            return Err(Error::Invalid(format!(
                "a group has at most {MAX_GROUP_SLOTS} slots; group {group} has {count}"
            )));
        }
        let mut slots = Vec::new();
        for (i, w) in workers.iter().enumerate() {
            let slot = next + i as i64;
            sqlx::query(
                "INSERT INTO group_jobs (group_id, slot, worker, state, replaces_job_id, request) \
                 VALUES (?, ?, ?, 'planned', ?, ?)",
            )
            .bind(group)
            .bind(slot)
            .bind(w)
            .bind(replaces)
            .bind(request)
            .execute(&mut *tx)
            .await?;
            slots.push(slot);
        }
        let now = self.clock.now();
        sqlx::query(
            "UPDATE attempt_groups SET state = 'open', updated_at = ? WHERE id = ? AND state = 'finished'",
        )
        .bind(now)
        .bind(group)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO group_requests (group_id, request, actor_id, args, slots, created_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(group)
        .bind(request)
        .bind(&actor.id)
        .bind(&args)
        .bind(serde_json::to_string(&slots).map_err(anyhow::Error::from)?)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        self.record(
            &mut tx,
            Some(actor),
            scope(&task),
            "group_jobs_added",
            json!({ "group": group, "request": request, "workers": workers, "replaces": replaces, "slots": slots }),
        )
        .await?;
        let view = fetch_group(&mut tx, group).await?;
        tx.commit().await?;
        Ok(GroupJobsAdded { group: view, slots })
    }

    /// Abandon a group (docs/design.md, "Canceling a group"). With the
    /// task's lease set, an open group becomes `abandoning` and the abandon
    /// is applied when the lease ends.
    pub async fn abandon_group(&self, actor: &Actor, group: &str, reason: &str) -> Result<Group> {
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(Error::Invalid("reason is required".into()));
        }
        if reason.len() > MAX_REASON_BYTES {
            return Err(Error::Invalid(format!(
                "reason is longer than {MAX_REASON_BYTES} bytes"
            )));
        }
        let (g, task) = visible_group(self, actor, group).await?;
        may_manage(actor, &g, &task)?;
        let mut tx = self.write_tx().await?;
        let task = fetch_task(&mut tx, &task.id).await?;
        let g = group_row(&mut tx, group)
            .await?
            .ok_or_else(|| Error::NotFound(format!("group {group:?}")))?;
        if has_selection(&mut tx, group).await? {
            return Err(Error::Conflict(format!(
                "group {group} has a selection; there is nothing to abandon"
            )));
        }
        let leased = task.lease_actor_id.is_some();
        match (g.state()?, leased) {
            (GroupState::Abandoned, _) | (GroupState::Abandoning, true) => {}
            (GroupState::Abandoning, false) => {
                let stored = g
                    .abandon_reason
                    .clone()
                    .unwrap_or_else(|| reason.to_string());
                let by = g.abandoned_by.clone().unwrap_or_else(|| actor.id.clone());
                abandon_now(self, &mut tx, &task, group, Some(&by), &stored).await?;
            }
            (GroupState::Open | GroupState::Finished, false) => {
                abandon_now(self, &mut tx, &task, group, Some(&actor.id), reason).await?;
            }
            (GroupState::Open, true) => {
                // No task event while the lease is held: the job's lease
                // check would take it for a lost lease.
                sqlx::query(
                    "UPDATE attempt_groups SET state = 'abandoning', abandon_reason = ?, \
                     abandoned_by = ?, updated_at = ? WHERE id = ?",
                )
                .bind(reason)
                .bind(&actor.id)
                .bind(self.clock.now())
                .bind(group)
                .execute(&mut *tx)
                .await?;
            }
            (GroupState::Finished, true) => {
                return Err(Error::Conflict(format!(
                    "{} has a lease (held by {}); a finished group is abandoned once the task \
                     has none",
                    task.reference,
                    task.lease_holder.as_deref().unwrap_or("?")
                )));
            }
        }
        let view = fetch_group(&mut tx, group).await?;
        tx.commit().await?;
        Ok(view)
    }

    /// The group `get_task` shows: the task's open or abandoning group,
    /// else its newest (by insertion order, matching [`newer_group`]).
    pub(crate) async fn task_group(&self, task_id: &str) -> Result<Option<Group>> {
        let mut conn = self.pool.acquire().await?;
        let id: Option<String> = sqlx::query_scalar(
            "SELECT id FROM attempt_groups WHERE task_id = ? \
             ORDER BY state IN ('open', 'abandoning') DESC, rowid DESC LIMIT 1",
        )
        .bind(task_id)
        .fetch_optional(&mut *conn)
        .await?;
        match id {
            // An unknown group or slot state leaves the group out of the
            // task's view, with a warning, rather than fail it (AB-5331).
            Some(id) => listed(fetch_group(&mut conn, &id).await),
            None => Ok(None),
        }
    }
}
