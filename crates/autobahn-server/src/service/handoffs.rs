//! Handoffs: the outgoing actor's summary of a task, with the pushed commit
//! it refers to. Handoffs are append-only; the newest one is current.

use serde_json::json;
use sqlx::{QueryBuilder, Sqlite, SqliteConnection};

use super::groups::{end_job_slot, slot_of_job};
use super::tasks::{extend_job_tokens, fetch_task, job_lease_conflict, other_jobs_lease, scope};
use super::{Service, new_id};
use crate::error::{Error, Result, after_commit};
use crate::model::{Actor, AgentInfo, CodeRef, Handoff, NewHandoff, Task, session_id, ts};
use crate::service::projects::normalize_repo;
use crate::service::tasks::{DEFAULT_LEASE_MINUTES, MINUTE_MS};

const HANDOFF_SELECT: &str = "SELECT h.id, p.key || '-' || t.number AS task, an.display AS author, \
    h.body, h.repo, h.branch, h.commit_sha, h.agent, h.model, h.session_id, h.machine, h.group_id, h.role, h.drops_role, h.created_at \
    FROM handoffs h JOIN tasks t ON t.id = h.task_id JOIN projects p ON p.id = t.project_id \
    JOIN actor_names an ON an.id = h.actor_id WHERE 1=1";

#[derive(sqlx::FromRow)]
struct HandoffRow {
    id: String,
    task: String,
    author: String,
    body: String,
    repo: Option<String>,
    branch: Option<String>,
    commit_sha: Option<String>,
    agent: Option<String>,
    model: Option<String>,
    session_id: Option<String>,
    machine: Option<String>,
    group_id: Option<String>,
    role: Option<String>,
    drops_role: bool,
    created_at: i64,
}

impl From<HandoffRow> for Handoff {
    fn from(r: HandoffRow) -> Self {
        let code = match (r.repo, r.commit_sha) {
            (Some(repo), Some(commit)) => Some(CodeRef {
                repo,
                branch: r.branch,
                commit,
            }),
            _ => None,
        };
        let agent = r.agent.map(|agent| AgentInfo {
            agent,
            model: r.model,
            session_id: r.session_id,
            machine: r.machine,
        });
        Handoff {
            id: r.id,
            task: r.task,
            author: r.author,
            body: r.body,
            code,
            agent,
            group: r.group_id,
            role: r.role,
            drops_role: r.drops_role,
            created_at: ts::fmt(r.created_at),
            review: None,
        }
    }
}

/// Largest handoff body accepted, in bytes. Every claim returns the latest
/// handoff, so an unbounded body would be paid for on every pickup.
pub const MAX_HANDOFF_BYTES: usize = 64 * 1024;
/// Largest agent, model, session id, machine, repo or branch string.
const MAX_FIELD_BYTES: usize = 256;

pub(crate) fn check_len(name: &str, v: &str) -> Result<()> {
    if v.len() > MAX_FIELD_BYTES {
        return Err(Error::Invalid(format!(
            "{name} is longer than {MAX_FIELD_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Validate agent info from a claim, completion or handoff.
pub(crate) fn validate_agent(a: Option<&AgentInfo>) -> Result<()> {
    let Some(a) = a else { return Ok(()) };
    if a.agent.trim().is_empty() {
        return Err(Error::Invalid(
            "agent.agent is required when agent is set".into(),
        ));
    }
    check_len("agent.agent", &a.agent)?;
    for (name, v) in [
        ("agent.model", &a.model),
        ("agent.session_id", &a.session_id),
        ("agent.machine", &a.machine),
    ] {
        if let Some(v) = v {
            check_len(name, v)?;
        }
    }
    Ok(())
}

/// Validate and normalize a handoff before storing it.
fn validate(h: &NewHandoff) -> Result<NewHandoff> {
    if h.body.trim().is_empty() {
        return Err(Error::Invalid("handoff body is required".into()));
    }
    if h.body.len() > MAX_HANDOFF_BYTES {
        return Err(Error::Invalid(format!(
            "handoff body is {} bytes; the limit is {MAX_HANDOFF_BYTES}. Put longer material in a doc and link it",
            h.body.len()
        )));
    }
    let code = h.code.as_ref().map(validate_code).transpose()?;
    validate_agent(h.agent.as_ref())?;
    Ok(NewHandoff {
        body: h.body.clone(),
        code,
        agent: h.agent.clone(),
    })
}

/// Validate and normalize a code reference from a handoff or an attempt.
pub(crate) fn validate_code(c: &CodeRef) -> Result<CodeRef> {
    let repo = normalize_repo(Some(&c.repo))?
        .ok_or_else(|| Error::Invalid("code.repo is required".into()))?;
    check_len("code.repo", &repo)?;
    if autobahn_types::redact_repo_url(&repo) != repo {
        return Err(Error::Invalid(
            "code.repo contains credentials; remove them from the URL".into(),
        ));
    }
    let commit = c.commit.trim().to_ascii_lowercase();
    if !autobahn_types::valid_commit_sha(&commit) {
        return Err(Error::Invalid(format!(
            "code.commit must be 7-64 hex characters: {:?}",
            c.commit
        )));
    }
    let branch = c
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(String::from);
    if let Some(b) = &branch
        && !autobahn_types::valid_branch_name(b)
    {
        return Err(Error::Invalid(format!(
            "code.branch is not a valid branch name: {b:?}"
        )));
    }
    Ok(CodeRef {
        repo,
        branch,
        commit,
    })
}

/// The `agent` value recorded in event data.
pub(crate) fn agent_json(agent: Option<&AgentInfo>) -> serde_json::Value {
    match agent {
        Some(a) => json!(a),
        None => serde_json::Value::Null,
    }
}

async fn fetch_handoff(conn: &mut SqliteConnection, id: &str) -> Result<Handoff> {
    let mut qb = QueryBuilder::<Sqlite>::new(HANDOFF_SELECT);
    qb.push(" AND h.id = ").push_bind(id.to_string());
    let row: HandoffRow = qb.build_query_as().fetch_one(conn).await?;
    Ok(row.into())
}

/// Insert a validated handoff for `task` and record a `handoff_written`
/// event. The caller checks the lease and owns the transaction. A handoff
/// written with a job token is stored with the job's id as its session id,
/// and with the job's role (the actor's) as its `role`. It is stored with
/// `drops_role` set when it has the line `autobahn-role: none` and its actor
/// may say so ([`may_drop_role`]), and `body` is [`Body::Actor`].
///
/// The handoff is a group handoff when its author's job is a job of one of
/// the task's attempt groups: the job is `agent.session_id`, or, when that
/// is missing or fills no slot, `job` (the job the caller's lease belongs
/// to).
pub(crate) async fn insert_handoff(
    svc: &Service,
    conn: &mut SqliteConnection,
    actor: &Actor,
    task: &Task,
    h: &NewHandoff,
    job: Option<&str>,
    body: Body,
) -> Result<Handoff> {
    let mut h = validate(h)?;
    h.agent = actor.recorded_agent(h.agent.as_ref());
    let id = new_id();
    let code = h.code.as_ref();
    let agent = h.agent.as_ref();
    let session = agent.and_then(|a| a.session_id.as_deref());
    let group = slot_job(conn, &task.id, &[session, job])
        .await?
        .map(|(_, g)| g);
    let now = svc.clock.now();
    sqlx::query(
        "INSERT INTO handoffs (id, task_id, actor_id, body, repo, branch, commit_sha, agent, model, \
         session_id, machine, created_at, group_id, role, drops_role) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&task.id)
    .bind(&actor.id)
    .bind(&h.body)
    .bind(code.map(|c| c.repo.as_str()))
    .bind(code.and_then(|c| c.branch.as_deref()))
    .bind(code.map(|c| c.commit.as_str()))
    .bind(agent.map(|a| a.agent.as_str()))
    .bind(agent.and_then(|a| a.model.as_deref()))
    .bind(agent.and_then(|a| a.session_id.as_deref()))
    .bind(agent.and_then(|a| a.machine.as_deref()))
    .bind(now)
    .bind(&group)
    .bind(
        actor
            .job
            .as_ref()
            .and(actor.role)
            .map(|r| r.as_str()),
    )
    .bind(
        body == Body::Actor
            && may_drop_role(actor)
            && autobahn_types::experiment::has_drop_role_line(&h.body),
    )
    .execute(&mut *conn)
    .await?;
    // A group handoff is never a task's current handoff; only non-group
    // handoffs replace the task's indexed handoff sections.
    if group.is_none() {
        super::docs::replace_handoff_sections(conn, &task.id, &id, &h.body, now).await?;
    }
    let mut data = json!({ "handoff_id": id, "code": code, "agent": agent_json(agent) });
    if let Some(g) = &group {
        data["group"] = json!(g);
    }
    svc.record(conn, Some(actor), scope(task), "handoff_written", data)
        .await?;
    fetch_handoff(conn, &id).await
}

/// Who wrote a handoff's body.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Body {
    /// The actor that writes the handoff (`write_handoff`, `release_task`).
    Actor,
    /// The server, from another handoff's body, as a selection handoff is
    /// composed from the chosen attempt's handoff or the group's base
    /// handoff. A line in it may be another actor's, such as a held
    /// worker's, so it never drops a role, whoever the actor is.
    Server,
}

/// Whether `actor`'s handoff may say that a parked task's factory role
/// should go (docs/design.md, "Resuming a parked role job"): a trusted actor
/// that may accept tasks, with no job token. Not a held actor, nor a worker
/// actor (`can_accept` off), which a worker running with no role under its
/// own token is, nor a job of any role.
fn may_drop_role(actor: &Actor) -> bool {
    !actor.is_held() && actor.can_accept && actor.job.is_none()
}

/// The first of `jobs` that fills a slot of one of the task's groups, and
/// its group.
pub(crate) async fn slot_job(
    conn: &mut SqliteConnection,
    task_id: &str,
    jobs: &[Option<&str>],
) -> Result<Option<(String, String)>> {
    for job in jobs {
        if let Some(job) = job
            && let Some((group, _, _)) = slot_of_job(conn, task_id, job).await?
        {
            return Ok(Some((job.to_string(), group)));
        }
    }
    Ok(None)
}

/// The session id of `actor`'s newest `task_claimed` on the task: for a
/// dispatched job, its job id.
pub(crate) async fn newest_claim_session(
    conn: &mut SqliteConnection,
    task_id: &str,
    actor_id: &str,
) -> Result<Option<String>> {
    Ok(sqlx::query_scalar::<_, Option<String>>(
        "SELECT json_extract(data, '$.agent.session_id') FROM events \
         WHERE task_id = ? AND actor_id = ? AND kind = 'task_claimed' \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(task_id)
    .bind(actor_id)
    .fetch_optional(&mut *conn)
    .await?
    .flatten())
}

/// Whether `actor` made the most recent claim on `task` and nobody holds a
/// live lease now. This lets a worker whose lease expired (and was possibly
/// swept) still save its handoff, as long as no one else has claimed the
/// task since. A claim made for a dispatched job counts only for a call with
/// that job's id as its `session`.
async fn last_claimant_without_successor(
    conn: &mut SqliteConnection,
    task: &Task,
    actor: &Actor,
    session: Option<&str>,
    now: i64,
) -> Result<bool> {
    if task.lease_actor_id.is_some() && task.lease_expires_at.is_some_and(|e| e > now) {
        return Ok(false);
    }
    let last: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT actor_id, json_extract(data, '$.agent.session_id') FROM events \
         WHERE task_id = ? AND kind = 'task_claimed' ORDER BY id DESC LIMIT 1",
    )
    .bind(&task.id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((claimant, claimed_for)) = last else {
        return Ok(false);
    };
    let claimed_for = session_id(claimed_for.as_deref());
    let for_a_job = actor.job.is_some() || claimed_for.is_some_and(autobahn_types::is_job_id);
    Ok(claimant.as_deref() == Some(actor.id.as_str()) && (!for_a_job || claimed_for == session))
}

impl Service {
    /// Write a handoff for a task the caller holds the lease on, without
    /// releasing it (a checkpoint). Extends the lease like `log_progress`.
    pub async fn write_handoff(
        &self,
        actor: &Actor,
        reference: &str,
        handoff: &NewHandoff,
    ) -> Result<Handoff> {
        let named = handoff.agent.as_ref().and_then(|a| a.session_id.as_deref());
        actor.refuse_job_worker("write_handoff")?;
        actor.check_job_id(named)?;
        let session = actor.call_session(named);
        let id = self.resolve_task(actor, reference).await?.id;
        let mut tx = self.write_tx().await?;
        let task = fetch_task(&mut tx, &id).await?;
        actor.check_job_task(&task)?;
        if matches!(task.state.as_str(), "done" | "canceled") {
            return Err(Error::Conflict(format!(
                "{} is {}; a closed task takes no handoff. Reopen it with update_task",
                task.reference, task.state
            )));
        }
        let now = self.clock.now();
        let holds = task.lease_actor_id.as_deref() == Some(actor.id.as_str())
            && task.lease_expires_at.is_some_and(|e| e > now);
        if holds && other_jobs_lease(&task, actor, session) {
            return Err(job_lease_conflict(&task, session));
        }
        if holds {
            sqlx::query(
                "UPDATE tasks SET lease_expires_at = MAX(lease_expires_at, ?) WHERE id = ?",
            )
            .bind(now + DEFAULT_LEASE_MINUTES * MINUTE_MS)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
            extend_job_tokens(&mut tx, &id).await?;
            super::token_holders::note_task_lease(&mut tx, actor, &id, now).await?;
        } else if !last_claimant_without_successor(&mut tx, &task, actor, session, now).await? {
            return Err(Error::Conflict(format!(
                "you do not hold the lease on {} and were not its last holder (a dispatched \
                 job's lease needs that job's id as agent.session_id); claim_task first",
                task.reference
            )));
        }
        // The caller holds the lease or last held it. A handoff whose session
        // id fills no slot belongs to the job of the caller's newest claim:
        // it is stored as that job's group handoff, so it does not become
        // the task's current handoff.
        let job = newest_claim_session(&mut tx, &id, &actor.id).await?;
        let h = insert_handoff(
            self,
            &mut tx,
            actor,
            &task,
            handoff,
            job.as_deref(),
            Body::Actor,
        )
        .await?;
        // A handoff naming a group's job ends the job's slot. One that only
        // the claim ties to the job does not: it may be a stray checkpoint
        // made while the job runs.
        if let Some(job) = actor.token_job().or(named) {
            end_job_slot(&mut tx, &task.id, job, now).await?;
        }
        tx.commit().await?;
        Ok(h)
    }

    /// `claim_task`, then the task's newest handoff.
    pub async fn claim_task_with_handoff(
        &self,
        actor: &Actor,
        reference: &str,
        lease_minutes: Option<i64>,
        agent: Option<&AgentInfo>,
    ) -> Result<(Task, Option<Handoff>)> {
        let options = super::tasks::ClaimOptions {
            lease_minutes,
            agent,
            ..Default::default()
        };
        self.claim_task_with_handoff_in(actor, reference, &options)
            .await
    }

    /// [`Service::claim_task_with`], then the task's newest handoff, which is
    /// never a group handoff.
    pub async fn claim_task_with_handoff_in(
        &self,
        actor: &Actor,
        reference: &str,
        options: &super::tasks::ClaimOptions<'_>,
    ) -> Result<(Task, Option<Handoff>)> {
        let task = self.claim_task_with(actor, reference, options).await?;
        // The claim has committed: a BUSY here must not read as "not applied".
        let handoff = after_commit(self.latest_handoff(&task.id).await)?;
        Ok((task, handoff))
    }

    /// Handoffs for a task, newest first.
    pub async fn list_handoffs(
        &self,
        actor: &Actor,
        reference: &str,
        limit: i64,
    ) -> Result<Vec<Handoff>> {
        let task = self.resolve_task(actor, reference).await?;
        let mut qb = QueryBuilder::<Sqlite>::new(HANDOFF_SELECT);
        qb.push(" AND h.task_id = ")
            .push_bind(task.id)
            .push(" ORDER BY h.created_at DESC, h.id DESC LIMIT ")
            .push_bind(limit.clamp(1, 100));
        let rows: Vec<HandoffRow> = qb.build_query_as().fetch_all(&self.pool).await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    /// The newest handoff for a task id that is not a group handoff: the
    /// task's current handoff, with the newest trusted review of the attempt
    /// it belongs to (AB-5332). Visibility is the caller's job.
    pub(crate) async fn latest_handoff(&self, task_id: &str) -> Result<Option<Handoff>> {
        let mut conn = self.pool.acquire().await?;
        let mut qb = QueryBuilder::<Sqlite>::new(HANDOFF_SELECT);
        qb.push(" AND h.task_id = ")
            .push_bind(task_id.to_string())
            .push(" AND h.group_id IS NULL ORDER BY h.created_at DESC, h.id DESC LIMIT 1");
        let row: Option<HandoffRow> = qb.build_query_as().fetch_optional(&mut *conn).await?;
        let Some(mut h) = row.map(Handoff::from) else {
            return Ok(None);
        };
        h.review = super::training::handoff_review(&mut conn, task_id, &h.id).await?;
        Ok(Some(h))
    }
}
