//! Attempts and reviews: the record of each headless worker run and of the
//! reviewer's judgement of it. Together they are the training data that
//! `training-export` writes out.
//!
//! An attempt's prompt, trajectory and diff are stored only when its
//! project is opted in to training at the time it is recorded: the
//! project's `projects.training` if set, else its customer's
//! `training_opt_in`. The rest (agent, model, outcome, commits) is kept for
//! every project, so outcomes can be compared across models without holding
//! anyone's code.

use autobahn_types::memory::{DeliveredMemory, MemoryArm, MemoryFetchStatus};
use autobahn_types::{REVIEW_MAX_ITEMS, cut_review_text};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{QueryBuilder, Sqlite, SqliteConnection};

use super::handoffs::{MAX_HANDOFF_BYTES, check_len, validate_agent, validate_code};
use super::stored::{listed, stored, stored_or_warn};
use super::tasks::scope;
use super::{Service, content, new_id};
use crate::error::{Error, Result, after_commit};
use crate::model::{
    Actor, AgentInfo, Attempt, AttemptOutcome, ClaimCheck, CodeRef, Customer, GroupState,
    HandoffReview, NewAttempt, NewReview, Project, Review, Selection, SiblingRef, SlotState,
    TextSource, Verdict, session_id, ts,
};
use crate::usage::Usage;

/// Largest prompt kept, in bytes.
pub const MAX_PROMPT_BYTES: usize = 256 * 1024;
/// Largest trajectory kept, in bytes of text before compression: the size
/// a reader gets back, not the size stored (see `content`).
pub const MAX_TRAJECTORY_BYTES: usize = 16 * 1024 * 1024;
/// Largest diff kept, in bytes of text before compression.
pub const MAX_DIFF_BYTES: usize = 2 * 1024 * 1024;
/// Largest error message, finding, claim or evidence string, in bytes.
const MAX_TEXT_BYTES: usize = 4 * 1024;
const MAX_FINDINGS: usize = 100;
/// Memories recorded for one attempt: the most one selection can hold.
const MAX_DELIVERED_MEMORIES: usize = 40;
pub(super) const MAX_PROMPT_SOURCES: usize = 64;
/// Attempt ids bound per review query, under SQLite's variable limit.
const IDS_PER_QUERY: usize = 500;
const MAX_CLAIMS: usize = 200;

const ATTEMPT_SELECT: &str = "SELECT a.id, p.key || '-' || t.number AS task, an.display AS recorded_by, \
    a.agent, a.model, a.machine, a.worker, a.outcome, a.error, a.base_commit, a.repo, a.branch, \
    a.commit_sha, a.handoff_id, a.duration_ms, a.prompt_template, a.prompt_template_version, (a.prompt IS NOT NULL OR a.trajectory IS NOT NULL OR a.diff IS NOT NULL) AS content_stored, \
    a.content_notes, a.job_id, a.served_models, a.agent_session_id, a.group_id, a.created_at, \
    (SELECT json_group_array(memory_id) FROM (SELECT am.memory_id FROM attempt_memories am \
     WHERE am.attempt_id = a.id AND am.delivered = 1 ORDER BY am.position, am.memory_id)) \
    AS delivered_memories, a.memory_arm, a.memory_fetch_status \
    FROM attempts a JOIN tasks t ON t.id = a.task_id JOIN projects p ON p.id = t.project_id \
    JOIN actor_names an ON an.id = a.actor_id WHERE 1=1";

const REVIEW_SELECT: &str = "SELECT r.id, r.attempt_id, an.display AS reviewer, r.agent, r.model, \
    r.verdict, r.findings, r.claims, r.corrected_handoff, r.corrected_by_agent, r.corrected_by_model, \
    r.prompt_template, r.prompt_template_version, r.input_tokens, r.output_tokens, \
    r.cache_read_tokens, r.cache_write_tokens, r.turns, r.api_ms, r.cost_usd, \
    r.created_at FROM reviews r JOIN actor_names an ON an.id = r.actor_id WHERE 1=1";

#[derive(sqlx::FromRow)]
struct AttemptRow {
    id: String,
    task: String,
    recorded_by: String,
    agent: String,
    model: Option<String>,
    machine: Option<String>,
    worker: Option<String>,
    outcome: String,
    error: Option<String>,
    base_commit: String,
    repo: Option<String>,
    branch: Option<String>,
    commit_sha: Option<String>,
    handoff_id: Option<String>,
    duration_ms: Option<i64>,
    prompt_template: Option<String>,
    prompt_template_version: Option<String>,
    content_stored: bool,
    content_notes: String,
    job_id: Option<String>,
    served_models: Option<String>,
    agent_session_id: Option<String>,
    group_id: Option<String>,
    created_at: i64,
    delivered_memories: String,
    memory_arm: Option<String>,
    memory_fetch_status: Option<String>,
}

impl AttemptRow {
    /// The attempt; an unknown outcome is an error (`super::stored`).
    fn into_attempt(self, reviews: Vec<Review>) -> Result<Attempt> {
        let outcome = stored(|| format!("attempt {}", self.id), &self.outcome)?;
        let code = match (self.repo, self.commit_sha) {
            (Some(repo), Some(commit)) => Some(CodeRef {
                repo,
                branch: self.branch,
                commit,
            }),
            _ => None,
        };
        Ok(Attempt {
            id: self.id,
            task: self.task,
            recorded_by: self.recorded_by,
            agent: AgentInfo {
                agent: self.agent,
                model: self.model,
                session_id: None,
                machine: self.machine,
            },
            worker: self.worker,
            outcome,
            error: self.error,
            base_commit: self.base_commit,
            code,
            handoff_id: self.handoff_id,
            duration_ms: self.duration_ms.map(|d| d.max(0) as u64),
            prompt_template: self.prompt_template,
            prompt_template_version: self.prompt_template_version,
            content_stored: self.content_stored,
            content_notes: serde_json::from_str(&self.content_notes).unwrap_or_default(),
            job_id: self.job_id,
            agent_session_id: self.agent_session_id,
            served_models: self
                .served_models
                .map(|s| serde_json::from_str(&s).unwrap_or_default()),
            group: self.group_id,
            delivered_memories: serde_json::from_str(&self.delivered_memories).unwrap_or_default(),
            memory_arm: self.memory_arm.as_deref().and_then(MemoryArm::parse),
            memory_fetch_status: self
                .memory_fetch_status
                .as_deref()
                .and_then(MemoryFetchStatus::parse),
            created_at: ts::fmt(self.created_at),
            reviews,
        })
    }
}

#[derive(sqlx::FromRow)]
struct ReviewRow {
    id: String,
    attempt_id: String,
    reviewer: String,
    agent: Option<String>,
    model: Option<String>,
    verdict: String,
    findings: String,
    claims: String,
    corrected_handoff: Option<String>,
    corrected_by_agent: Option<String>,
    corrected_by_model: Option<String>,
    prompt_template: Option<String>,
    prompt_template_version: Option<String>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
    turns: Option<i64>,
    api_ms: Option<i64>,
    cost_usd: Option<f64>,
    created_at: i64,
}

impl ReviewRow {
    /// The review; an unknown verdict is an error (`super::stored`).
    fn into_review(self) -> Result<Review> {
        let r = self;
        let verdict = stored(|| format!("review {}", r.id), &r.verdict)?;
        let usage = Usage {
            input_tokens: r.input_tokens,
            output_tokens: r.output_tokens,
            cache_read_tokens: r.cache_read_tokens,
            cache_write_tokens: r.cache_write_tokens,
            turns: r.turns,
            api_ms: r.api_ms,
            cost_usd: r.cost_usd,
        };
        Ok(Review {
            usage: (usage != Usage::default()).then_some(usage),
            id: r.id,
            attempt: r.attempt_id,
            reviewer: r.reviewer,
            agent: r.agent.map(|agent| AgentInfo {
                agent,
                model: r.model,
                ..Default::default()
            }),
            verdict,
            findings: serde_json::from_str(&r.findings).unwrap_or_default(),
            claims: serde_json::from_str(&r.claims).unwrap_or_default(),
            corrected_handoff: r.corrected_handoff,
            corrected_by: r.corrected_by_agent.map(|agent| AgentInfo {
                agent,
                model: r.corrected_by_model,
                ..Default::default()
            }),
            prompt_template: r.prompt_template,
            prompt_template_version: r.prompt_template_version,
            created_at: ts::fmt(r.created_at),
        })
    }
}

/// How many handoffs [`handoff_review`] walks back through before it gives
/// up. A task has a handful; the cap only bounds a pathological history.
const HANDOFF_REVIEW_WALK: usize = 64;

/// SQL condition on a review `r`: the actor that recorded it is trusted and
/// has `can_accept` on, as both are now. Only such a review decides what the
/// next worker is told and what a search hit says (AB-5332; docs/design.md,
/// "Intake gate"). A role's settings are in the same columns
/// (`super::roles`), so of the role actors only a `lead`'s reviews count.
const TRUSTED_REVIEW: &str = "EXISTS (SELECT 1 FROM actors ra WHERE ra.id = r.actor_id \
     AND ra.intake = 'trusted' AND ra.can_accept = 1)";

/// What one handoff says about the review the task's current handoff
/// carries ([`handoff_step`]).
enum HandoffStep {
    /// The handoff is tied to an attempt with a trusted review: its newest.
    Review(Box<HandoffReview>),
    /// Nothing before this handoff is about the current code.
    Stop,
    /// It says nothing. The walk goes on with the handoff before this one,
    /// which for a selection of none is the base handoff it copies.
    Before(String),
}

/// The newest trusted review of the attempt the handoff `handoff_id` of
/// task `task_id` belongs to (AB-5332), or None when it belongs to no
/// attempt or that attempt has no trusted review.
///
/// The handoff belongs to the newest attempt tied to it under the
/// attempt-to-handoff tie rule of [`super::docs::index_review_in_tx`]
/// (the attempt's `handoff_id`, its job's session, a selection of it, or
/// the base handoff a selection of none copies), without that rule's
/// review-age condition: a verdict is the attempt's, whenever it was
/// given. Otherwise the walk goes back through the task's non-group
/// handoffs, and the result has `own` false. It goes past:
///
/// - a handoff tied to no attempt, such as a lead's send-back handoff;
/// - an attempt with no trusted review that failed, or that parked its task
///   on experiments: neither is waiting for a review, and the work still
///   answers the reject before it.
///
/// It ends with None at:
///
/// - any other attempt with no trusted review: that work is not judged yet;
/// - a job's handoff while no attempt of that job is recorded: the client
///   records the attempt after it, and until then this is not told from
///   unreviewed work;
/// - a selection of none in a group with no base handoff: the code went
///   back to the group's base, from before any attempt of the group.
pub(crate) async fn handoff_review(
    conn: &mut SqliteConnection,
    task_id: &str,
    handoff_id: &str,
) -> Result<Option<Box<HandoffReview>>> {
    let mut current = handoff_id.to_string();
    for n in 0..HANDOFF_REVIEW_WALK {
        let before = match handoff_step(conn, task_id, &current).await? {
            HandoffStep::Review(mut r) => {
                r.own = n == 0;
                return Ok(Some(r));
            }
            HandoffStep::Stop => return Ok(None),
            HandoffStep::Before(h) => h,
        };
        let previous: Option<String> = sqlx::query_scalar(
            "SELECT p.id FROM handoffs p JOIN handoffs c ON c.id = ?2 \
             WHERE p.task_id = ?1 AND p.group_id IS NULL \
               AND (p.created_at < c.created_at \
                    OR (p.created_at = c.created_at AND p.id < c.id)) \
             ORDER BY p.created_at DESC, p.id DESC LIMIT 1",
        )
        .bind(task_id)
        .bind(&before)
        .fetch_optional(&mut *conn)
        .await?;
        match previous {
            Some(p) => current = p,
            None => return Ok(None),
        }
    }
    Ok(None)
}

/// The verdict of the attempt whose own handoff `handoff_id` is, by the
/// same rule as [`handoff_review`] with no walk: None for a handoff
/// written after the attempt by someone else, whose text the verdict is
/// not about.
pub(crate) async fn own_handoff_verdict(
    conn: &mut SqliteConnection,
    task_id: &str,
    handoff_id: &str,
) -> Result<Option<Verdict>> {
    Ok(match handoff_step(conn, task_id, handoff_id).await? {
        HandoffStep::Review(r) => Some(r.verdict),
        HandoffStep::Stop | HandoffStep::Before(_) => None,
    })
}

/// One step of [`handoff_review`]: the handoff `handoff_id` alone.
async fn handoff_step(
    conn: &mut SqliteConnection,
    task_id: &str,
    handoff_id: &str,
) -> Result<HandoffStep> {
    let mut id = handoff_id.to_string();
    // A selection of none copies the group's base handoff, if there is one.
    while let Some(base) = sqlx::query_scalar::<_, Option<String>>(
        "SELECT g.handoff_id FROM group_selections gs \
         JOIN attempt_groups g ON g.id = gs.group_id \
         WHERE gs.handoff_id = ? AND gs.chosen_attempt_id IS NULL",
    )
    .bind(&id)
    .fetch_optional(&mut *conn)
    .await?
    {
        match base {
            Some(b) => id = b,
            None => return Ok(HandoffStep::Stop),
        }
    }
    let (session_id, actor_id, body): (Option<String>, String, String) =
        sqlx::query_as("SELECT session_id, actor_id, body FROM handoffs WHERE id = ?")
            .bind(&id)
            .fetch_one(&mut *conn)
            .await?;
    let attempt: Option<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT a.id, a.commit_sha, a.outcome FROM attempts a \
         WHERE a.task_id = ?1 \
           AND ( \
               a.handoff_id = ?2 \
               OR ( \
                   a.handoff_id IS NULL \
                   AND a.job_id IS NOT NULL \
                   AND ?3 IS NOT NULL \
                   AND a.job_id = ?3 \
                   AND a.actor_id = ?4 \
               ) \
               OR EXISTS ( \
                   SELECT 1 FROM group_selections gs \
                   WHERE gs.handoff_id = ?2 AND gs.chosen_attempt_id = a.id \
               ) \
           ) \
         ORDER BY a.created_at DESC, a.id DESC LIMIT 1",
    )
    .bind(task_id)
    .bind(&id)
    .bind(&session_id)
    .bind(&actor_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((attempt, attempt_commit, outcome)) = attempt else {
        // A job's handoff is recorded before its attempt.
        if let Some(job) = session_id.as_deref()
            && autobahn_types::is_job_id(job)
        {
            let recorded: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM attempts \
                 WHERE task_id = ? AND actor_id = ? AND job_id = ?)",
            )
            .bind(task_id)
            .bind(&actor_id)
            .bind(job)
            .fetch_one(&mut *conn)
            .await?;
            if !recorded {
                return Ok(HandoffStep::Stop);
            }
        }
        return Ok(HandoffStep::Before(id));
    };
    let mut qb = QueryBuilder::<Sqlite>::new(REVIEW_SELECT);
    qb.push(" AND r.attempt_id = ")
        .push_bind(attempt.clone())
        .push(" AND ")
        .push(TRUSTED_REVIEW)
        .push(" ORDER BY r.created_at DESC, r.rowid DESC LIMIT 1");
    let row: Option<ReviewRow> = qb.build_query_as().fetch_optional(&mut *conn).await?;
    // An unknown verdict or outcome stops the walk with no review: the
    // handoff is shown without one, with a warning (AB-5331).
    if let Some(r) = row {
        return Ok(match listed(r.into_review())? {
            Some(r) => HandoffStep::Review(Box::new(bounded_review(attempt, attempt_commit, r))),
            None => HandoffStep::Stop,
        });
    }
    let Some(outcome) = stored_or_warn::<AttemptOutcome>(|| format!("attempt {id}"), &outcome)
    else {
        return Ok(HandoffStep::Stop);
    };
    let unjudged =
        outcome == AttemptOutcome::Succeeded && !parked(conn, task_id, &id, &body).await?;
    Ok(if unjudged {
        HandoffStep::Stop
    } else {
        HandoffStep::Before(id)
    })
}

/// Whether the release that wrote the handoff `handoff_id` parked its task
/// on experiments: it went to `blocked` with park lines in the body
/// (docs/design.md, "Experiments").
async fn parked(
    conn: &mut SqliteConnection,
    task_id: &str,
    handoff_id: &str,
    body: &str,
) -> Result<bool> {
    if autobahn_types::experiment::parked_experiments(body).is_empty() {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM events WHERE task_id = ? AND kind = 'task_released' \
         AND json_extract(data, '$.handoff_id') = ? \
         AND json_extract(data, '$.state') = 'blocked')",
    )
    .bind(task_id)
    .bind(handoff_id)
    .fetch_one(&mut *conn)
    .await?)
}

/// The review `r` as a handoff carries it: the findings and the claims it
/// found unsupported, at most [`REVIEW_MAX_ITEMS`] of each and each text cut
/// by [`cut_review_text`], with the number left out. `own` is the caller's
/// to set.
fn bounded_review(attempt: String, attempt_commit: Option<String>, r: Review) -> HandoffReview {
    let mut findings: Vec<String> = r
        .findings
        .iter()
        .filter(|f| !f.trim().is_empty())
        .map(|f| cut_review_text(f))
        .collect();
    let mut claims: Vec<ClaimCheck> = r
        .claims
        .iter()
        .filter(|c| !c.supported)
        .map(|c| ClaimCheck {
            claim: cut_review_text(&c.claim),
            supported: false,
            evidence: c.evidence.as_deref().map(cut_review_text),
        })
        .collect();
    let findings_omitted = findings.len().saturating_sub(REVIEW_MAX_ITEMS);
    let claims_omitted = claims.len().saturating_sub(REVIEW_MAX_ITEMS);
    findings.truncate(REVIEW_MAX_ITEMS);
    claims.truncate(REVIEW_MAX_ITEMS);
    HandoffReview {
        attempt,
        attempt_commit,
        own: false,
        review: r.id,
        reviewer: r.reviewer,
        reviewer_model: r.agent.and_then(|a| a.model),
        verdict: r.verdict,
        findings,
        findings_omitted,
        claims,
        claims_omitted,
        created_at: r.created_at,
    }
}

/// The verdict of the attempt the review `review_id` is of: the verdict of
/// that attempt's newest trusted review, which may be another one (AB-5332).
pub(crate) async fn review_attempt_verdict(
    conn: &mut SqliteConnection,
    review_id: &str,
) -> Result<Option<Verdict>> {
    let mut qb = QueryBuilder::<Sqlite>::new(
        "SELECT r.verdict FROM reviews r \
         WHERE r.attempt_id = (SELECT attempt_id FROM reviews WHERE id = ",
    );
    qb.push_bind(review_id.to_string())
        .push(") AND ")
        .push(TRUSTED_REVIEW)
        .push(" ORDER BY r.created_at DESC, r.rowid DESC LIMIT 1");
    let v: Option<String> = qb.build_query_scalar().fetch_optional(&mut *conn).await?;
    // An unknown verdict leaves the hit without one, with a warning
    // (AB-5331).
    Ok(v.and_then(|v| stored_or_warn(|| format!("a review of the attempt of {review_id}"), &v)))
}

fn check_size(name: &str, v: &str, max: usize) -> Result<()> {
    if v.len() > max {
        return Err(Error::Invalid(format!(
            "{name} is {} bytes; the limit is {max}",
            v.len()
        )));
    }
    Ok(())
}

pub(super) fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// An attempt with everything `training-export` needs: its text, the
/// worker's handoff, and its reviews.
pub struct TrainingAttempt {
    pub id: String,
    pub task: String,
    pub customer: String,
    pub agent: String,
    pub model: Option<String>,
    pub outcome: AttemptOutcome,
    pub prompt: String,
    pub prompt_sha256: String,
    pub prompt_template: Option<String>,
    pub prompt_template_version: Option<String>,
    /// The distinct `responseModel` values of the attempt's trajectory, as
    /// the endpoint returned them; None when the client did not record them.
    pub served_models: Option<Vec<String>>,
    pub prompt_sources: Vec<TextSource>,
    pub base_commit: String,
    pub trajectory: Option<String>,
    pub trajectory_format: Option<String>,
    pub diff: Option<String>,
    pub handoff: Option<String>,
    pub reviews: Vec<Review>,
    /// Set for an attempt of an attempt group.
    pub group: Option<TrainingGroupLink>,
}

/// What an attempt of a group adds to the export: where it ran in the group.
#[derive(Debug, Clone)]
pub struct TrainingGroupLink {
    pub group: String,
    pub job: Option<String>,
    pub worker: Option<String>,
    pub error: Option<String>,
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub slot: Option<i64>,
    /// The state of its slot; `replaced` when a later slot re-runs the job.
    pub slot_state: Option<String>,
    /// The job id of the slot that replaces this one.
    pub replaced_by: Option<String>,
    /// When its job claimed the slot (RFC 3339).
    pub started_at: Option<String>,
    pub sibling_refs: Option<Vec<SiblingRef>>,
    pub default_branch_commit: Option<String>,
}

/// A group of an opted-in task, with its newest selection.
#[derive(Debug, Clone)]
pub struct TrainingGroup {
    pub id: String,
    pub project: String,
    pub task: String,
    pub state: GroupState,
    pub repo: String,
    pub base_commit: String,
    pub prompt_sha256: String,
    pub selection: Option<Selection>,
}

/// The entries of `refs` whose job has a job id's form, at most
/// [`super::groups::MAX_GROUP_SLOTS`], each with the source names the client
/// defines.
fn clamp_sibling_refs(refs: Vec<SiblingRef>) -> Vec<SiblingRef> {
    const SOURCES: [&str; 4] = ["input", "server", "other", "unclassified"];
    refs.into_iter()
        .filter(|r| autobahn_types::is_job_id(&r.job))
        .map(|r| SiblingRef {
            sources: SOURCES
                .iter()
                .filter(|s| r.sources.iter().any(|x| x == *s))
                .map(|s| s.to_string())
                .collect(),
            job: r.job,
        })
        .take(super::groups::MAX_GROUP_SLOTS)
        .collect()
}

/// Those of `reported` that `actor` can see, once each, with who wrote them.
/// The rest are named in `notes`: a 4xx would lose the whole attempt.
async fn known_memories(
    conn: &mut SqliteConnection,
    actor: &Actor,
    reported: &[DeliveredMemory],
    notes: &mut Vec<String>,
) -> Result<Vec<(DeliveredMemory, TextSource)>> {
    let mut known: Vec<(DeliveredMemory, TextSource)> = Vec::new();
    let mut unknown = Vec::new();
    for m in reported.iter().take(MAX_DELIVERED_MEMORIES) {
        if known.iter().any(|(k, _)| k.id == m.id) {
            continue;
        }
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT an.display, m.author_model FROM memories m \
             JOIN actor_names an ON an.id = m.author_actor_id WHERE m.id = ",
        );
        qb.push_bind(m.id.clone());
        super::memories::push_memory_visible(&mut qb, actor);
        match qb.build_query_as().fetch_optional(&mut *conn).await? {
            Some((author, model)) => known.push((m.clone(), TextSource { author, model })),
            None => unknown.push(m.id.chars().take(40).collect::<String>()),
        }
    }
    if !unknown.is_empty() {
        notes.push(format!(
            "delivered_memories not recorded, unknown or hidden from {}: {}",
            actor.display,
            unknown.join(", ")
        ));
    }
    if reported.len() > MAX_DELIVERED_MEMORIES {
        notes.push(format!(
            "delivered_memories: only the first {MAX_DELIVERED_MEMORIES} of {} recorded",
            reported.len()
        ));
    }
    Ok(known)
}

impl Service {
    /// Record a headless worker's run. The caller must be able to see the
    /// task; autobahn-client records it as the worker's actor.
    pub async fn record_attempt(&self, actor: &Actor, a: &NewAttempt) -> Result<Attempt> {
        actor.refuse_job_worker("record_attempt")?;
        for named in [&a.job_id, &a.agent.session_id, &a.idempotency_key] {
            actor.check_job_id(named.as_deref())?;
        }
        let job_id = actor.token_job().or(a.job_id.as_deref());
        let task = self.resolve_task(actor, &a.task).await?;
        actor.check_job_task(&task)?;
        validate_agent(Some(&a.agent))?;
        let code = a.code.as_ref().map(validate_code).transpose()?;
        let base = a.base_commit.trim().to_ascii_lowercase();
        if !autobahn_types::valid_commit_sha(&base) {
            return Err(Error::Invalid(format!(
                "base_commit must be 7-64 hex characters: {:?}",
                a.base_commit
            )));
        }
        for (name, v) in [
            ("worker", &a.worker),
            ("trajectory_format", &a.trajectory_format),
            ("handoff_id", &a.handoff_id),
            ("idempotency_key", &a.idempotency_key),
            ("job_id", &a.job_id),
        ] {
            if let Some(v) = v {
                check_len(name, v)?;
            }
        }
        validate_template(&a.prompt_template, &a.prompt_template_version)?;
        if let Some(e) = &a.error {
            check_size("error", e, MAX_TEXT_BYTES)?;
        }
        if a.prompt_sources.len() > MAX_PROMPT_SOURCES {
            return Err(Error::Invalid(format!(
                "at most {MAX_PROMPT_SOURCES} prompt_sources"
            )));
        }
        for src in &a.prompt_sources {
            check_len("prompt_sources.author", &src.author)?;
            if let Some(m) = &src.model {
                check_len("prompt_sources.model", m)?;
            }
        }
        // Oversized content is dropped, not rejected, so the attempt's
        // outcome is still recorded. A trajectory is never cut: a partial
        // one would not parse.
        let mut notes = Vec::new();
        let mut fit = |name: &str, v: Option<&str>, max: usize| -> Option<String> {
            let v = v?;
            if v.len() > max {
                notes.push(format!(
                    "{name} dropped: {} bytes, over the {max}-byte limit",
                    v.len()
                ));
                return None;
            }
            Some(v.to_string())
        };
        let prompt = fit("prompt", Some(&a.prompt), MAX_PROMPT_BYTES);
        let mut trajectory = fit("trajectory", a.trajectory.as_deref(), MAX_TRAJECTORY_BYTES);
        let mut diff = fit("diff", a.diff.as_deref(), MAX_DIFF_BYTES);
        // An export needs the prompt to use either of the others.
        if prompt.is_none() && (trajectory.is_some() || diff.is_some()) {
            notes.push("trajectory and diff dropped with the prompt".into());
            trajectory = None;
            diff = None;
        }

        // Usage is read from the trajectory as sent, even when it is dropped
        // for size or because the project is not opted in. A trajectory that
        // does not parse leaves the columns NULL. Parsed before the write
        // lock is taken, so a large trajectory does not hold it, and on a
        // blocking thread, since parsing a large one takes ~100 ms. Only a
        // request with no trajectory (the client left one out for its size)
        // may carry its own usage, which is bounded the same way.
        // The per-turn breakdown comes from the same parse; it is stored for
        // every project, since it holds no trajectory content.
        let usage_only_format = a.trajectory_format.as_deref()
            == Some(autobahn_types::ANTIGRAVITY_STREAM)
            || a.agent.agent.eq_ignore_ascii_case("antigravity");
        let (usage, breakdown) = match &a.trajectory {
            Some(t) => {
                let (t, format) = (t.clone(), a.trajectory_format.clone());
                tokio::task::spawn_blocking(move || read_usage(format.as_deref(), &t))
                    .await
                    .map_err(anyhow::Error::from)?
            }
            None => (a.usage.clone().and_then(|u| u.bounded()), None),
        };
        let usage = usage.unwrap_or_default();
        // Usage-only formats never store transcript content on the server,
        // even for projects opted in to training (AB-592).
        if usage_only_format {
            trajectory = None;
        }
        let stored_format = (!usage_only_format)
            .then(|| a.trajectory_format.clone())
            .flatten();
        // Stored compressed (see `content`), on a blocking thread before the
        // write lock is taken: a 16 MiB trajectory takes ~30 ms at level 3.
        // Compressed even when the project turns out not to be opted in,
        // which is read inside the transaction.
        let (trajectory, diff) = tokio::task::spawn_blocking(move || {
            (
                trajectory.as_deref().map(content::encode),
                diff.as_deref().map(content::encode),
            )
        })
        .await
        .map_err(anyhow::Error::from)?;

        let mut tx = self.write_tx().await?;
        // Read again under the write lock: a project merge may have moved
        // the task since.
        let task = super::tasks::fetch_task(&mut tx, &task.id).await?;
        // A retry of an upload that already succeeded. The write
        // transaction is exclusive, so two concurrent retries cannot both
        // pass this check.
        if let Some(key) = &a.idempotency_key {
            let prior: Option<(String, String)> = sqlx::query_as(
                "SELECT id, task_id FROM attempts WHERE actor_id = ? AND idempotency_key = ?",
            )
            .bind(&actor.id)
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some((id, task_id)) = prior {
                drop(tx);
                if task_id != task.id {
                    return Err(Error::Conflict(
                        "idempotency_key was already used for an attempt on another task".into(),
                    ));
                }
                return self.fetch_attempt(&id).await;
            }
        }
        // The attempt's model and content are as reported by the recording
        // actor. The server checks only that the actor has claimed the task
        // and wrote the handoff it names.
        let claimed: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM events WHERE task_id = ? AND actor_id = ? AND kind = 'task_claimed' \
             LIMIT 1",
        )
        .bind(&task.id)
        .bind(&actor.id)
        .fetch_optional(&mut *tx)
        .await?;
        if claimed.is_none() {
            return Err(Error::Forbidden(format!(
                "only an actor that has claimed {} can record an attempt at it",
                task.reference
            )));
        }
        // The claim above is the actor's, and jobs can share an actor. For a
        // job token, and against a job's lease, the attempt's job must also
        // hold the lease or have claimed the task. A claim over the actor's
        // own live lease is recorded as a renewal.
        let ours = task.lease_actor_id.as_deref() == Some(actor.id.as_str());
        let job_claimed = match session_id(job_id) {
            _ if actor.job.is_none() && !(ours && task.lease_job().is_some()) => true,
            None => false,
            Some(job) if ours && task.lease_session_id.as_deref() == Some(job) => true,
            Some(job) => {
                sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM events WHERE task_id = ? AND actor_id = ? \
                     AND kind IN ('task_claimed', 'lease_renewed') \
                     AND TRIM(json_extract(data, '$.agent.session_id')) = ?)",
                )
                .bind(&task.id)
                .bind(&actor.id)
                .bind(job)
                .fetch_one(&mut *tx)
                .await?
            }
        };
        if !job_claimed {
            return Err(Error::Forbidden(match job_id {
                Some(job) => format!("job {job} has not claimed {}", task.reference),
                None => format!(
                    "{} is leased for a job; an attempt recorded now needs its job_id",
                    task.reference
                ),
            }));
        }
        if let Some(h) = &a.handoff_id {
            let ok: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM handoffs WHERE id = ? AND task_id = ? AND actor_id = ?",
            )
            .bind(h)
            .bind(&task.id)
            .bind(&actor.id)
            .fetch_optional(&mut *tx)
            .await?;
            if ok.is_none() {
                return Err(Error::Invalid(format!(
                    "handoff {h} is not a handoff of {} by {}",
                    task.reference, actor.display
                )));
            }
        }
        // Who wrote the task's text, from the tracker's own records: its
        // creator and every actor that changed its title, body or
        // acceptance criteria. Their models are not recorded, so an agent
        // among them counts as unknown in an export.
        let task_authors: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT n.display FROM ( \
               SELECT created_by AS actor_id FROM tasks WHERE id = ? \
               UNION SELECT actor_id FROM events WHERE task_id = ? AND kind = 'task_updated' \
                 AND actor_id IS NOT NULL \
                 AND (json_extract(data, '$.title') IS NOT NULL \
                   OR json_extract(data, '$.body') IS NOT NULL \
                   OR json_extract(data, '$.acceptance') IS NOT NULL) \
             ) x JOIN actor_names n ON n.id = x.actor_id ORDER BY n.display",
        )
        .bind(&task.id)
        .bind(&task.id)
        .fetch_all(&mut *tx)
        .await?;
        let mut sources = a.prompt_sources.clone();
        for author in task_authors {
            let s = TextSource {
                author,
                model: None,
            };
            if !sources.contains(&s) {
                sources.push(s);
            }
        }
        // The memories in the prompt are text by their authors. Read from the
        // server's records, so a client that names none of them still cannot
        // get an excluded model's text into an export.
        let memories = known_memories(&mut tx, actor, &a.delivered_memories, &mut notes).await?;
        for (m, source) in &memories {
            if m.delivered && source.author.contains('/') && !sources.contains(source) {
                sources.push(source.clone());
            }
        }
        let opted_in: bool = sqlx::query_scalar(
            "SELECT COALESCE(p.training, c.training_opt_in) != 0 AND t.training_withheld = 0 \
             FROM tasks t JOIN projects p ON p.id = t.project_id \
             JOIN customers c ON c.id = p.customer_id WHERE t.id = ?",
        )
        .bind(&task.id)
        .fetch_one(&mut *tx)
        .await?;
        fn keep<T>(opted_in: bool, v: Option<T>) -> Option<T> {
            if opted_in { v } else { None }
        }
        // The attempt's group comes from its job id (docs/design.md,
        // "Attempt groups"), not from an argument.
        let slot = match job_id {
            Some(j) => super::groups::slot_of_job(&mut tx, &task.id, j).await?,
            None => None,
        };
        let group_id = slot.as_ref().map(|(g, _, _)| g.clone());
        // Both are kept only for an attempt in a group, for every project.
        // Like served_models, a malformed value is left out, not refused: a
        // 4xx would lose the whole attempt.
        let in_group = group_id.is_some();
        let sibling_refs = a
            .sibling_refs
            .clone()
            .filter(|_| in_group)
            .map(clamp_sibling_refs)
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(anyhow::Error::from)?;
        let default_branch_commit = a
            .default_branch_commit
            .as_deref()
            .map(|c| c.trim().to_ascii_lowercase())
            .filter(|c| in_group && autobahn_types::valid_commit_sha(c));
        let id = new_id();
        // Model ids are metadata, not content: stored for every project.
        // Capped and truncated rather than rejected: the client treats a 4xx
        // as permanent and would lose the whole attempt.
        let served_models = a
            .served_models
            .clone()
            .map(autobahn_types::served::clamp)
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(anyhow::Error::from)?;
        // An id, not content: stored for every project. A value that is not
        // a plausible id is dropped, not refused, as with
        // default_branch_commit.
        let agent_session_id = a
            .agent_session_id
            .as_deref()
            .filter(|id| autobahn_types::usage::is_conversation_id(id));
        sqlx::query(
            "INSERT INTO attempts (id, task_id, actor_id, agent, model, machine, worker, outcome, \
             error, base_commit, repo, branch, commit_sha, handoff_id, duration_ms, prompt, \
             prompt_sha256, prompt_sources, content_notes, trajectory, trajectory_format, diff, \
             created_at, idempotency_key, input_tokens, output_tokens, cache_read_tokens, \
             cache_write_tokens, turns, api_ms, cost_usd, prompt_template, prompt_template_version, \
             job_id, served_models, group_id, sibling_refs, default_branch_commit, memory_arm, \
             memory_fetch_status, agent_session_id) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, \
             ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&task.id)
        .bind(&actor.id)
        .bind(&a.agent.agent)
        .bind(&a.agent.model)
        .bind(&a.agent.machine)
        .bind(&a.worker)
        .bind(a.outcome.as_str())
        .bind(&a.error)
        .bind(&base)
        .bind(code.as_ref().map(|c| c.repo.as_str()))
        .bind(code.as_ref().and_then(|c| c.branch.as_deref()))
        .bind(code.as_ref().map(|c| c.commit.as_str()))
        .bind(&a.handoff_id)
        .bind(a.duration_ms.map(|d| d.min(i64::MAX as u64) as i64))
        .bind(keep(opted_in, prompt))
        .bind(sha256_hex(&a.prompt))
        .bind(serde_json::to_string(&sources).map_err(anyhow::Error::from)?)
        .bind(serde_json::to_string(&notes).map_err(anyhow::Error::from)?)
        .bind(keep(opted_in, trajectory))
        .bind(keep(opted_in, stored_format))
        .bind(keep(opted_in, diff))
        .bind(self.clock.now())
        .bind(&a.idempotency_key)
        .bind(usage.input_tokens)
        .bind(usage.output_tokens)
        .bind(usage.cache_read_tokens)
        .bind(usage.cache_write_tokens)
        .bind(usage.turns)
        .bind(usage.api_ms)
        .bind(usage.cost_usd)
        .bind(&a.prompt_template)
        .bind(&a.prompt_template_version)
        .bind(job_id)
        .bind(served_models)
        .bind(&group_id)
        .bind(sibling_refs)
        .bind(default_branch_commit)
        .bind(a.memory_arm.map(MemoryArm::as_str))
        .bind(a.memory_fetch_status.map(MemoryFetchStatus::as_str))
        .bind(agent_session_id)
        .execute(&mut *tx)
        .await?;
        // Ids and sizes, no text: kept for every project, opted in or not.
        for (m, _) in &memories {
            sqlx::query(
                "INSERT INTO attempt_memories (attempt_id, memory_id, position, bytes, delivered) \
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(&id)
            .bind(&m.id)
            .bind(m.position)
            .bind(m.bytes)
            .bind(m.delivered)
            .execute(&mut *tx)
            .await?;
        }
        // The job's attempt ends its slot when no handoff did.
        if let Some(j) = job_id {
            super::groups::end_job_slot(&mut tx, &task.id, j, self.clock.now()).await?;
        }
        // The actor that records an attempt is the token a worker runs
        // with. A worker may not accept proposed tasks (AB-155), so this
        // applies migration 0014's rule to actors created after it ran.
        // actor-accept allow lifts it until the actor records another
        // attempt. A role actor's settings are its role's.
        sqlx::query(
            "UPDATE actors SET can_accept = 0 WHERE id = ? AND can_accept != 0 AND role IS NULL",
        )
        .bind(&actor.id)
        .execute(&mut *tx)
        .await?;
        if let Some(b) = &breakdown {
            sqlx::query("INSERT INTO attempt_turns (attempt_id, breakdown) VALUES (?, ?)")
                .bind(&id)
                .bind(b)
                .execute(&mut *tx)
                .await?;
        }
        self.record(
            &mut tx,
            Some(actor),
            scope(&task),
            "attempt_recorded",
            json!({
                "attempt_id": id,
                "outcome": a.outcome.as_str(),
                "agent": actor.recorded_agent(Some(&a.agent)),
                "content_stored": opted_in,
            }),
        )
        .await?;
        tx.commit().await?;
        after_commit(self.fetch_attempt(&id).await)
    }

    /// Recompute usage and the per-turn breakdown of attempts that have a
    /// stored trajectory and either no usage or no `attempt_turns` row (every
    /// attempt recorded before AB-146, whose Claude usage counted only the
    /// last result line). Returns (attempts examined, attempts filled). An
    /// attempt whose trajectory reports no usage stays NULL and is examined
    /// again on the next run, and so is one whose trajectory has usage but
    /// no turns (a `result` line and no `assistant` event).
    pub async fn backfill_usage(&self) -> Result<(usize, usize)> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT a.id FROM attempts a WHERE a.trajectory IS NOT NULL AND ( \
             NOT EXISTS (SELECT 1 FROM attempt_turns x WHERE x.attempt_id = a.id) \
             OR (a.input_tokens IS NULL AND a.output_tokens IS NULL \
             AND a.cache_read_tokens IS NULL AND a.cache_write_tokens IS NULL AND a.turns IS NULL \
             AND a.api_ms IS NULL AND a.cost_usd IS NULL))",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut filled = 0;
        for id in &ids {
            let (format, trajectory): (Option<String>, Option<Vec<u8>>) =
                sqlx::query_as("SELECT trajectory_format, trajectory FROM attempts WHERE id = ?")
                    .bind(id)
                    .fetch_one(&self.pool)
                    .await?;
            let Some(trajectory) = trajectory else {
                continue;
            };
            let (u, breakdown) = tokio::task::spawn_blocking(move || {
                let trajectory = content::decode(trajectory)?;
                Ok::<_, Error>(read_usage(format.as_deref(), &trajectory))
            })
            .await
            .map_err(anyhow::Error::from)??;
            let Some(u) = u else {
                continue;
            };
            let mut tx = self.write_tx().await?;
            sqlx::query(
                "UPDATE attempts SET input_tokens = ?, output_tokens = ?, cache_read_tokens = ?, \
                 cache_write_tokens = ?, turns = ?, api_ms = ?, cost_usd = ? WHERE id = ?",
            )
            .bind(u.input_tokens)
            .bind(u.output_tokens)
            .bind(u.cache_read_tokens)
            .bind(u.cache_write_tokens)
            .bind(u.turns)
            .bind(u.api_ms)
            .bind(u.cost_usd)
            .bind(id)
            .execute(&mut *tx)
            .await?;
            if let Some(b) = &breakdown {
                sqlx::query(
                    "INSERT INTO attempt_turns (attempt_id, breakdown) VALUES (?, ?) \
                     ON CONFLICT (attempt_id) DO UPDATE SET breakdown = excluded.breakdown",
                )
                .bind(id)
                .bind(b)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            filled += 1;
        }
        Ok((ids.len(), filled))
    }

    async fn fetch_attempt(&self, id: &str) -> Result<Attempt> {
        let mut qb = QueryBuilder::<Sqlite>::new(ATTEMPT_SELECT);
        qb.push(" AND a.id = ").push_bind(id.to_string());
        let row: AttemptRow = qb
            .build_query_as()
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| Error::NotFound(format!("attempt {id}")))?;
        let reviews = self
            .reviews_of(&[id.to_string()])
            .await?
            .into_iter()
            .map(ReviewRow::into_review)
            .collect::<Result<_>>()?;
        row.into_attempt(reviews)
    }

    async fn reviews_of(&self, attempt_ids: &[String]) -> Result<Vec<ReviewRow>> {
        let mut out = Vec::new();
        for chunk in attempt_ids.chunks(IDS_PER_QUERY) {
            let mut qb = QueryBuilder::<Sqlite>::new(REVIEW_SELECT);
            qb.push(" AND r.attempt_id IN (");
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(id.clone());
            }
            qb.push(") ORDER BY r.created_at ASC, r.id ASC");
            let rows: Vec<ReviewRow> = qb.build_query_as().fetch_all(&self.pool).await?;
            out.extend(rows);
        }
        Ok(out)
    }

    /// A task's attempts, newest first, each with its reviews.
    pub async fn list_attempts(&self, actor: &Actor, reference: &str) -> Result<Vec<Attempt>> {
        let task = self.resolve_task(actor, reference).await?;
        let mut qb = QueryBuilder::<Sqlite>::new(ATTEMPT_SELECT);
        qb.push(" AND a.task_id = ")
            .push_bind(task.id)
            .push(" ORDER BY a.created_at DESC, a.id DESC LIMIT 100");
        let rows: Vec<AttemptRow> = qb.build_query_as().fetch_all(&self.pool).await?;
        let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
        // An unknown verdict leaves the review out, and an unknown outcome
        // the attempt, with a warning (AB-5331).
        let mut reviews = Vec::new();
        for r in self.reviews_of(&ids).await? {
            reviews.extend(listed(r.into_review())?);
        }
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let mine: Vec<Review> = reviews.extract_if(.., |rv| rv.attempt == r.id).collect();
            out.extend(listed(r.into_attempt(mine))?);
        }
        Ok(out)
    }

    /// Record a review of `attempt`, one of `reference`'s attempts. An
    /// attempt cannot be reviewed by the actor that made it.
    pub async fn review_attempt(
        &self,
        actor: &Actor,
        reference: &str,
        attempt: &str,
        r: &NewReview,
    ) -> Result<Review> {
        if let Some(role) = actor.role
            && !role.policy().can_review
        {
            return Err(Error::Forbidden(format!(
                "{} cannot record reviews: its role {} may not; a lead records them",
                actor.display,
                role.as_str()
            )));
        }
        let task = self.resolve_task(actor, reference).await?;
        if r.agent
            .as_ref()
            .and_then(|a| a.model.as_deref())
            .is_none_or(|m| m.trim().is_empty())
        {
            return Err(Error::Invalid(
                "agent with model is required: exports use it to leave out a model's claim checks"
                    .into(),
            ));
        }
        validate_agent(r.agent.as_ref())?;
        validate_agent(r.corrected_by.as_ref())?;
        validate_template(&r.prompt_template, &r.prompt_template_version)?;
        if r.findings.len() > MAX_FINDINGS {
            return Err(Error::Invalid(format!(
                "at most {MAX_FINDINGS} findings per review"
            )));
        }
        for f in &r.findings {
            check_size("finding", f, MAX_TEXT_BYTES)?;
        }
        if r.claims.len() > MAX_CLAIMS {
            return Err(Error::Invalid(format!(
                "at most {MAX_CLAIMS} claims per review"
            )));
        }
        for c in &r.claims {
            if c.claim.trim().is_empty() {
                return Err(Error::Invalid("a claim's text is empty".into()));
            }
            check_size("claim", &c.claim, MAX_TEXT_BYTES)?;
            if let Some(e) = &c.evidence {
                check_size("evidence", e, MAX_TEXT_BYTES)?;
            }
        }
        if let Some(h) = &r.corrected_handoff {
            if h.trim().is_empty() {
                return Err(Error::Invalid("corrected_handoff is empty".into()));
            }
            check_size("corrected_handoff", h, MAX_HANDOFF_BYTES)?;
        }
        if r.corrected_by.is_some() && r.corrected_handoff.is_none() {
            return Err(Error::Invalid(
                "corrected_by is set but corrected_handoff is not".into(),
            ));
        }
        if r.verdict == Verdict::Reject && r.findings.is_empty() {
            return Err(Error::Invalid(
                "a reject verdict needs at least one finding".into(),
            ));
        }

        // Bounded as an attempt's client-reported usage is; a review without
        // usage leaves the columns NULL.
        let usage = r
            .usage
            .clone()
            .and_then(|u| u.bounded())
            .unwrap_or_default();
        if let Some(o) = &r.usage_omitted {
            check_size("usage_omitted", o, MAX_TEXT_BYTES)?;
        }
        if let Some(w) = &r.usage_window {
            super::accounting::check_stream_ids(&w.session_id, Some(&w.agent_id))?;
            if r.usage.is_none() {
                return Err(Error::Invalid(
                    "usage_window is set but usage is not".into(),
                ));
            }
            if w.started_at <= 0 || w.ended_at < w.started_at {
                return Err(Error::Invalid(format!(
                    "usage_window needs 0 < started_at <= ended_at: {} {}",
                    w.started_at, w.ended_at
                )));
            }
        }

        let mut tx = self.write_tx().await?;
        let task = super::tasks::fetch_task(&mut tx, &task.id).await?;
        // The caller names the attempt. The client records an attempt after
        // the task is in review, so the task's newest attempt can be an
        // earlier run than the one reviewed.
        let found: Option<(String, String)> =
            sqlx::query_as("SELECT id, actor_id FROM attempts WHERE id = ? AND task_id = ?")
                .bind(attempt)
                .bind(&task.id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some((attempt_id, attempt_actor)) = found else {
            return Err(Error::NotFound(format!(
                "attempt {attempt} of {}",
                task.reference
            )));
        };
        if attempt_actor == actor.id {
            return Err(Error::Forbidden(
                "an attempt cannot be reviewed by the actor that made it".into(),
            ));
        }
        let id = new_id();
        // A subagent's review window takes the agent's messages after its
        // previous review. Lead windows of the agent inside it were read by
        // record_lead_usage before the review was recorded; they are
        // removed, so each message counts once, on the review.
        let mut lead_removed = 0;
        if let Some(w) = &r.usage_window {
            let (_, prev) =
                super::accounting::stream_mark(&mut tx, actor, &w.session_id, Some(&w.agent_id))
                    .await?;
            if let Some(m) = prev
                && w.started_at <= m
            {
                return Err(Error::Invalid(format!(
                    "usage_window ({}..{}) overlaps agent {}'s last review, which counted \
                     messages up to {m}; read only messages after the review mark",
                    w.started_at, w.ended_at, w.agent_id
                )));
            }
            let after = prev.unwrap_or(i64::MIN);
            let straddles: Option<i64> = sqlx::query_scalar(
                "SELECT ended_at FROM lead_usage WHERE session_id = ? AND agent_id = ? \
                 AND started_at > ? AND started_at <= ? AND ended_at > ? LIMIT 1",
            )
            .bind(&w.session_id)
            .bind(&w.agent_id)
            .bind(after)
            .bind(w.ended_at)
            .bind(w.ended_at)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(end) = straddles {
                return Err(Error::Invalid(format!(
                    "agent {}'s lead usage was recorded up to {end}, after usage_window's end \
                     {}; read the transcript again",
                    w.agent_id, w.ended_at
                )));
            }
            // A held actor cannot record lead usage (record_lead_usage), so
            // it cannot remove any either. Its review is refused when the
            // window covers lead windows of the agent; skipping the DELETE
            // instead would count those messages twice. A held lead's own
            // session has no lead windows, as its timer is refused.
            if actor.is_held() {
                let covered: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM lead_usage WHERE session_id = ? AND agent_id = ? \
                     AND started_at > ? AND ended_at <= ?",
                )
                .bind(&w.session_id)
                .bind(&w.agent_id)
                .bind(after)
                .bind(w.ended_at)
                .fetch_one(&mut *tx)
                .await?;
                if covered > 0 {
                    return Err(Error::Forbidden(format!(
                        "{} is held and usage_window would remove {covered} lead usage \
                         record(s) of agent {}, which needs a trusted actor; have a \
                         trusted actor record this review",
                        actor.display, w.agent_id
                    )));
                }
            }
            // Not filtered by project, as the marks are not: the agent's
            // messages are counted once across projects, so lead windows
            // the timer recorded for another project move to the review's.
            lead_removed = sqlx::query(
                "DELETE FROM lead_usage WHERE session_id = ? AND agent_id = ? \
                 AND started_at > ? AND ended_at <= ?",
            )
            .bind(&w.session_id)
            .bind(&w.agent_id)
            .bind(after)
            .bind(w.ended_at)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        // The corrected handoff is the reviewer's own unless it says otherwise.
        let corrected_by = match (&r.corrected_handoff, &r.corrected_by) {
            (None, _) => None,
            (Some(_), Some(c)) => Some(c.clone()),
            (Some(_), None) => r.agent.clone(),
        };
        let now = self.clock.now();
        sqlx::query(
            "INSERT INTO reviews (id, attempt_id, actor_id, agent, model, verdict, findings, claims, \
             corrected_handoff, corrected_by_agent, corrected_by_model, prompt_template, \
             prompt_template_version, created_at, input_tokens, output_tokens, \
             cache_read_tokens, cache_write_tokens, turns, api_ms, cost_usd, usage_session_id, \
             usage_agent_id, usage_started_at, usage_ended_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&attempt_id)
        .bind(&actor.id)
        .bind(r.agent.as_ref().map(|a| a.agent.as_str()))
        .bind(r.agent.as_ref().and_then(|a| a.model.as_deref()))
        .bind(r.verdict.as_str())
        .bind(serde_json::to_string(&r.findings).map_err(anyhow::Error::from)?)
        .bind(serde_json::to_string(&r.claims).map_err(anyhow::Error::from)?)
        .bind(&r.corrected_handoff)
        .bind(corrected_by.as_ref().map(|a| a.agent.as_str()))
        .bind(corrected_by.as_ref().and_then(|a| a.model.as_deref()))
        .bind(&r.prompt_template)
        .bind(&r.prompt_template_version)
        .bind(now)
        .bind(usage.input_tokens)
        .bind(usage.output_tokens)
        .bind(usage.cache_read_tokens)
        .bind(usage.cache_write_tokens)
        .bind(usage.turns)
        .bind(usage.api_ms)
        .bind(usage.cost_usd)
        .bind(r.usage_window.as_ref().map(|w| w.session_id.as_str()))
        .bind(r.usage_window.as_ref().map(|w| w.agent_id.as_str()))
        .bind(r.usage_window.as_ref().map(|w| w.started_at))
        .bind(r.usage_window.as_ref().map(|w| w.ended_at))
        .execute(&mut *tx)
        .await?;
        super::docs::index_review_in_tx(
            &mut tx,
            &task.id,
            &id,
            &r.findings,
            r.corrected_handoff.as_deref(),
            now,
        )
        .await?;
        let unsupported = r.claims.iter().filter(|c| !c.supported).count();
        self.record(
            &mut tx,
            Some(actor),
            scope(&task),
            "attempt_reviewed",
            json!({
                "attempt_id": attempt_id,
                "review_id": id,
                "verdict": r.verdict.as_str(),
                "findings": r.findings.len(),
                "claims": r.claims.len(),
                "unsupported_claims": unsupported,
                "usage_recorded": usage != Usage::default(),
                "usage_agent_id": r.usage_window.as_ref().map(|w| w.agent_id.as_str()),
                "usage_omitted": r.usage_omitted,
                "lead_windows_removed": lead_removed,
            }),
        )
        .await?;
        tx.commit().await?;
        let mut qb = QueryBuilder::<Sqlite>::new(REVIEW_SELECT);
        qb.push(" AND r.id = ").push_bind(id);
        let row: ReviewRow = after_commit(
            qb.build_query_as()
                .fetch_one(&self.pool)
                .await
                .map_err(Error::from),
        )?;
        row.into_review()
    }

    /// Set a customer's training default. CLI only, so no agent can change
    /// it. It decides whether content is kept and exported for the customer's
    /// projects that have no setting of their own (`set_project_training`).
    /// Opting out stops new content being stored for those projects and drops
    /// them from exports; it does not delete what is already stored.
    pub async fn set_training_opt_in(&self, slug: &str, on: bool) -> Result<Customer> {
        let mut tx = self.write_tx().await?;
        let c: Option<Customer> =
            sqlx::query_as("SELECT id, slug, name, created_at FROM customers WHERE slug = ?")
                .bind(slug)
                .fetch_optional(&mut *tx)
                .await?;
        let c = c.ok_or_else(|| Error::NotFound(format!("customer {slug}")))?;
        sqlx::query("UPDATE customers SET training_opt_in = ? WHERE id = ?")
            .bind(on)
            .bind(&c.id)
            .execute(&mut *tx)
            .await?;
        self.record(
            &mut tx,
            None,
            super::EventScope {
                customer_id: &c.id,
                ..Default::default()
            },
            "training_opt_in_changed",
            json!({ "training_opt_in": on }),
        )
        .await?;
        tx.commit().await?;
        Ok(c)
    }

    /// Set a project's training setting: `Some(true)` opts it in and
    /// `Some(false)` out whatever its customer's setting is, `None` makes it
    /// follow the customer. `project` is a key or a former key. CLI only, like
    /// `set_training_opt_in`. Records `training_changed`. Returns the project
    /// with its effective setting.
    pub async fn set_project_training(
        &self,
        project: &str,
        setting: Option<bool>,
    ) -> Result<Project> {
        let key = project.to_ascii_uppercase();
        let mut tx = self.write_tx().await?;
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT p.id, p.customer_id, p.training FROM projects p WHERE ",
        );
        super::projects::push_key_match(&mut qb, &key);
        let (id, customer_id, before): (String, String, Option<bool>) = qb
            .build_query_as()
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| Error::NotFound(format!("project {key:?}")))?;
        sqlx::query("UPDATE projects SET training = ?, updated_at = ? WHERE id = ?")
            .bind(setting)
            .bind(self.clock.now())
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        self.record(
            &mut tx,
            None,
            super::EventScope {
                customer_id: &customer_id,
                project_id: Some(&id),
                ..Default::default()
            },
            "training_changed",
            json!({ "from": before, "to": setting }),
        )
        .await?;
        let mut qb = QueryBuilder::<Sqlite>::new(super::projects::PROJECT_SELECT);
        qb.push(" AND p.id = ").push_bind(&id);
        let p = qb.build_query_as().fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(p)
    }

    /// Change an attempt's model to `model`. Returns `Invalid` for an empty
    /// or untrimmed model, an empty reason, or either over the field length
    /// limit, and `NotFound` when the attempt id does not exist. Either
    /// error changes nothing.
    ///
    /// Records a `model_changed` event in the same transaction, carrying the
    /// attempt id, the old model (`null` when unset), the new model, the
    /// reason and `by`, the caller the admin CLI resolved (see
    /// `Cmd::AttemptSetModel` in the server binary).
    pub async fn set_attempt_model(
        &self,
        attempt_id: &str,
        model: &str,
        reason: &str,
        by: &str,
    ) -> Result<()> {
        if model.trim().is_empty() {
            return Err(Error::Invalid("model is empty".into()));
        }
        if model.trim() != model {
            return Err(Error::Invalid(
                "model has leading or trailing whitespace".into(),
            ));
        }
        if reason.trim().is_empty() {
            return Err(Error::Invalid("reason is empty".into()));
        }
        check_len("model", model)?;
        check_len("reason", reason)?;
        let mut tx = self.write_tx().await?;
        let (customer_id, old_model): (String, Option<String>) = sqlx::query_as(
            "SELECT c.id, a.model FROM attempts a JOIN tasks t ON t.id = a.task_id \
                 JOIN projects p ON p.id = t.project_id JOIN customers c ON c.id = p.customer_id \
                 WHERE a.id = ?",
        )
        .bind(attempt_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| Error::NotFound(format!("attempt {attempt_id:?}")))?;
        sqlx::query("UPDATE attempts SET model = ? WHERE id = ?")
            .bind(model)
            .bind(attempt_id)
            .execute(&mut *tx)
            .await?;
        self.record(
            &mut tx,
            None,
            super::EventScope {
                customer_id: &customer_id,
                ..Default::default()
            },
            "model_changed",
            json!({
                "attempt": attempt_id,
                "from": old_model,
                "to": model,
                "reason": reason,
                "by": by,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Every attempt with stored content from a project opted in to
    /// training now (its own setting, else its customer's), oldest first.
    /// Attempts at a task that came from an opted-out project in a merge
    /// (`tasks.training_withheld`) are left out.
    pub async fn training_attempts(&self) -> Result<Vec<TrainingAttempt>> {
        #[derive(sqlx::FromRow)]
        struct TrainingRow {
            id: String,
            task: String,
            customer: String,
            agent: String,
            model: Option<String>,
            outcome: String,
            prompt: String,
            prompt_sha256: String,
            prompt_sources: String,
            trajectory: Option<Vec<u8>>,
            trajectory_format: Option<String>,
            diff: Option<Vec<u8>>,
            handoff: Option<String>,
            base_commit: String,
            prompt_template: Option<String>,
            prompt_template_version: Option<String>,
            served_models: Option<String>,
            group_id: Option<String>,
            job_id: Option<String>,
            worker: Option<String>,
            error: Option<String>,
            branch: Option<String>,
            commit_sha: Option<String>,
            sibling_refs: Option<String>,
            default_branch_commit: Option<String>,
            slot: Option<i64>,
            slot_state: Option<String>,
            claimed_at: Option<i64>,
            replaced_by: Option<String>,
        }
        let rows: Vec<TrainingRow> = sqlx::query_as(
            "SELECT a.id, p.key || '-' || t.number AS task, c.slug AS customer, a.agent, a.model, \
             a.outcome, a.prompt, \
             a.prompt_sha256, a.prompt_sources, a.trajectory, a.trajectory_format, a.diff, h.body AS handoff, \
             a.base_commit, a.prompt_template, a.prompt_template_version, a.served_models, \
             a.group_id, a.job_id, a.worker, a.error, a.branch, a.commit_sha, a.sibling_refs, \
             a.default_branch_commit, j.slot, j.state AS slot_state, j.claimed_at, \
             (SELECT r.job_id FROM group_jobs r WHERE r.group_id = a.group_id \
              AND r.replaces_job_id = a.job_id LIMIT 1) AS replaced_by \
             FROM attempts a JOIN tasks t ON t.id = a.task_id JOIN projects p ON p.id = t.project_id \
             JOIN customers c ON c.id = p.customer_id LEFT JOIN handoffs h ON h.id = a.handoff_id \
             LEFT JOIN group_jobs j ON j.group_id = a.group_id AND j.job_id = a.job_id \
             WHERE COALESCE(p.training, c.training_opt_in) != 0 AND t.training_withheld = 0 \
             AND a.prompt IS NOT NULL \
             ORDER BY a.created_at ASC, a.id ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
        // The export refuses an unknown outcome, verdict or slot state
        // rather than export a guess (AB-5331).
        let mut reviews: Vec<Review> = self
            .reviews_of(&ids)
            .await?
            .into_iter()
            .map(ReviewRow::into_review)
            .collect::<Result<_>>()?;
        // Decompressed here, so a caller gets the text as it was recorded.
        rows.into_iter()
            .map(|r| {
                let mine: Vec<Review> = reviews.extract_if(.., |rv| rv.attempt == r.id).collect();
                let of = || format!("attempt {}", r.id);
                let outcome = stored(of, &r.outcome)?;
                if let Some(st) = &r.slot_state {
                    stored::<SlotState>(of, st)?;
                }
                Ok(TrainingAttempt {
                    id: r.id,
                    task: r.task,
                    customer: r.customer,
                    agent: r.agent,
                    model: r.model,
                    outcome,
                    prompt: r.prompt,
                    prompt_sha256: r.prompt_sha256,
                    prompt_sources: serde_json::from_str(&r.prompt_sources).unwrap_or_default(),
                    trajectory: content::decode_opt(r.trajectory)?,
                    trajectory_format: r.trajectory_format,
                    diff: content::decode_opt(r.diff)?,
                    handoff: r.handoff,
                    base_commit: r.base_commit,
                    prompt_template: r.prompt_template,
                    prompt_template_version: r.prompt_template_version,
                    served_models: r
                        .served_models
                        .map(|s| serde_json::from_str(&s).unwrap_or_default()),
                    reviews: mine,
                    group: r.group_id.map(|group| TrainingGroupLink {
                        group,
                        job: r.job_id,
                        worker: r.worker,
                        error: r.error,
                        branch: r.branch,
                        commit: r.commit_sha,
                        slot: r.slot,
                        slot_state: r.slot_state,
                        replaced_by: r.replaced_by,
                        started_at: r.claimed_at.map(ts::fmt),
                        sibling_refs: r
                            .sibling_refs
                            .as_deref()
                            .and_then(|s| serde_json::from_str(s).ok()),
                        default_branch_commit: r.default_branch_commit,
                    }),
                })
            })
            .collect()
    }

    /// Groups of opted-in tasks, oldest first, each with its newest
    /// selection (None when it has none).
    pub async fn training_groups(&self) -> Result<Vec<TrainingGroup>> {
        #[derive(sqlx::FromRow)]
        struct Row {
            id: String,
            project: String,
            task: String,
            state: String,
            repo: String,
            base_commit: String,
            prompt_sha256: String,
        }
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT g.id, p.key AS project, p.key || '-' || t.number AS task, g.state, g.repo, \
             g.base_commit, g.prompt_sha256 \
             FROM attempt_groups g JOIN tasks t ON t.id = g.task_id \
             JOIN projects p ON p.id = t.project_id JOIN customers c ON c.id = p.customer_id \
             WHERE COALESCE(p.training, c.training_opt_in) != 0 AND t.training_withheld = 0 \
             ORDER BY g.created_at ASC, g.id ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut conn = self.pool.acquire().await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let selection = super::selections::newest_selection(&mut conn, &r.id).await?;
            out.push(TrainingGroup {
                state: stored(|| format!("group {}", r.id), &r.state)?,
                id: r.id,
                project: r.project,
                task: r.task,
                repo: r.repo,
                base_commit: r.base_commit,
                prompt_sha256: r.prompt_sha256,
                selection,
            });
        }
        Ok(out)
    }
}

/// Usage and the per-turn breakdown (as JSON) of a trajectory. Either is
/// `None` if the format has none or the trajectory reports none.
fn read_usage(format: Option<&str>, trajectory: &str) -> (Option<Usage>, Option<String>) {
    let usage = crate::usage::extract(format, trajectory);
    let breakdown = format
        .and_then(|f| autobahn_types::turns::breakdown(f, trajectory, usage.as_ref()))
        .and_then(|b| serde_json::to_string(&b).ok());
    (usage, breakdown)
}

/// Claims marked unsupported in a review.
pub fn unsupported(r: &Review) -> impl Iterator<Item = &ClaimCheck> {
    r.claims.iter().filter(|c| !c.supported)
}

/// One job's usage to apply in [`Service::backfill_attempt_usage`].
#[derive(Debug, Clone)]
pub struct BackfillEntry {
    pub job_id: String,
    pub usage: Option<Usage>,
    pub model: Option<String>,
    pub conversation_id: Option<String>,
    pub duration_seconds: Option<f64>,
}

/// Outcome for one job in [`Service::backfill_attempt_usage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackfillStatus {
    /// Usage was written (or, in a dry run, would be written) to this attempt.
    Filled { attempt_id: String },
    /// The matching attempt already had usage recorded; refused to overwrite.
    AlreadyHasUsage { attempt_id: String },
    /// No attempt in the database matched this job id.
    NoAttempt,
    /// More than one attempt matched this job id; left untouched.
    Ambiguous { attempt_ids: Vec<String> },
    /// One or more counts were negative, non-finite or over the limit; the
    /// whole record was skipped so it can be corrected and run again.
    InvalidUsage { reasons: Vec<String> },
    /// The input carried no usage counts to write.
    NoUsage,
}

#[derive(Debug, Clone)]
pub struct BackfillItem {
    pub job_id: String,
    pub status: BackfillStatus,
    pub usage: Option<Usage>,
    /// Notes for the operator (for example missing `turns` or a model mismatch
    /// between the backfill record and the matched attempt).
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct BackfillReport {
    pub dry_run: bool,
    pub items: Vec<BackfillItem>,
    pub filled: usize,
    pub already_has_usage: usize,
    pub no_attempt: usize,
    pub ambiguous: usize,
    pub invalid_usage: usize,
    pub no_usage: usize,
}

/// Longest log line read while scanning `worker.log` or `stdout.jsonl` for
/// backfill usage (16 MiB, matching the client's `MAX_USAGE_LINE`).
const MAX_BACKFILL_LINE: usize = 16 * 1024 * 1024;

#[derive(serde::Deserialize)]
struct JsonlRecord {
    job: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    conversation_id: Option<String>,
    #[serde(default)]
    duration_seconds: Option<f64>,
    #[serde(default)]
    turns: Option<i64>,
    #[serde(default)]
    usage: Option<JsonlUsage>,
}

#[derive(serde::Deserialize)]
struct JsonlUsage {
    #[serde(default)]
    input_tokens: Option<i64>,
    #[serde(default)]
    output_tokens: Option<i64>,
    #[serde(default)]
    cache_read_tokens: Option<i64>,
    #[serde(default)]
    cache_write_tokens: Option<i64>,
    #[serde(default)]
    turns: Option<i64>,
    #[serde(default)]
    api_ms: Option<i64>,
    #[serde(default)]
    cost_usd: Option<f64>,
    // Accepted from raw agy usage objects and intentionally ignored:
    // thinking_tokens is inferred part of output_tokens, and total_tokens
    // is derived.
    #[serde(default)]
    #[allow(dead_code)]
    thinking_tokens: Option<i64>,
    #[serde(default)]
    #[allow(dead_code)]
    total_tokens: Option<i64>,
}

/// Parse a JSON-lines stream of `{job, model, conversation_id,
/// duration_seconds, turns, usage}` records for
/// [`Service::backfill_attempt_usage`]. Counts are kept as parsed so
/// [`Service::backfill_attempt_usage`] can report and skip records with
/// out-of-range counts rather than writing partial usage.
pub fn parse_backfill_jsonl(r: impl std::io::BufRead) -> anyhow::Result<Vec<BackfillEntry>> {
    let mut entries = Vec::new();
    for (idx, line) in r.lines().enumerate() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: JsonlRecord =
            serde_json::from_str(trimmed).map_err(|e| anyhow::anyhow!("line {}: {e}", idx + 1))?;
        let job_id = rec.job.trim().to_string();
        if job_id.is_empty() {
            anyhow::bail!("line {}: job is empty", idx + 1);
        }
        let usage = match rec.usage {
            Some(u) => {
                let u = Usage {
                    input_tokens: u.input_tokens,
                    output_tokens: u.output_tokens,
                    cache_read_tokens: u.cache_read_tokens,
                    cache_write_tokens: u.cache_write_tokens,
                    turns: u.turns.or(rec.turns),
                    api_ms: u.api_ms,
                    cost_usd: u.cost_usd,
                };
                (u != Usage::default()).then_some(u)
            }
            None => rec.turns.map(|t| Usage {
                turns: Some(t),
                ..Default::default()
            }),
        };
        entries.push(BackfillEntry {
            job_id,
            usage,
            model: rec.model,
            conversation_id: rec.conversation_id,
            duration_seconds: rec.duration_seconds,
        });
    }
    Ok(entries)
}

/// Write extracted backfill entries as JSON lines of `{job, model,
/// conversation_id, duration_seconds, turns, usage}` (with no transcript
/// text), skipping entries that carry no usage. Output is accepted directly by
/// [`parse_backfill_jsonl`] / `attempt-backfill-usage --jsonl -`.
pub fn write_backfill_jsonl(
    entries: &[BackfillEntry],
    mut w: impl std::io::Write,
) -> anyhow::Result<()> {
    #[derive(serde::Serialize)]
    struct PrintableUsage {
        #[serde(skip_serializing_if = "Option::is_none")]
        input_tokens: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output_tokens: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_read_tokens: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_write_tokens: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        api_ms: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
    }
    #[derive(serde::Serialize)]
    struct PrintableRecord<'a> {
        job: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        conversation_id: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        duration_seconds: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        turns: Option<i64>,
        usage: PrintableUsage,
    }
    for entry in entries {
        let Some(u) = entry.usage.as_ref() else {
            continue;
        };
        if *u == Usage::default() {
            continue;
        }
        let rec = PrintableRecord {
            job: &entry.job_id,
            model: entry.model.as_deref(),
            conversation_id: entry.conversation_id.as_deref(),
            duration_seconds: entry.duration_seconds,
            turns: u.turns,
            usage: PrintableUsage {
                input_tokens: u.input_tokens,
                output_tokens: u.output_tokens,
                cache_read_tokens: u.cache_read_tokens,
                cache_write_tokens: u.cache_write_tokens,
                api_ms: u.api_ms,
                cost_usd: u.cost_usd,
            },
        };
        serde_json::to_writer(&mut w, &rec)?;
        w.write_all(b"\n")?;
    }
    w.flush()?;
    Ok(())
}

/// Read `<dir>/<job-id>/trajectory/stdout.jsonl` (if present and yielding
/// usage) or `<dir>/<job-id>/worker.log` as `antigravity-stream-json` for
/// every job subdirectory in `dir`, ordered by job id.
pub fn read_backfill_jobs_dir(dir: &std::path::Path) -> anyhow::Result<Vec<BackfillEntry>> {
    let mut subdirs: Vec<(String, std::path::PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(dir)
        .map_err(|e| anyhow::anyhow!("reading jobs directory {}: {e}", dir.display()))?
    {
        let entry = entry?;
        let meta = std::fs::symlink_metadata(entry.path())?;
        if !meta.file_type().is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        subdirs.push((name, entry.path()));
    }
    subdirs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = Vec::new();
    for (job_id, path) in subdirs {
        let stdout_path = path.join("trajectory").join("stdout.jsonl");
        let log_path = path.join("worker.log");
        let has_stdout = is_regular_file(&stdout_path);
        let has_log = is_regular_file(&log_path);
        if !has_stdout && !has_log {
            continue;
        }
        let mut parsed = if has_stdout {
            read_agy_log_file(&stdout_path)?
        } else {
            ParsedAgyLog::default()
        };
        if parsed.usage.is_none() && has_log {
            parsed = read_agy_log_file(&log_path)?;
        }
        out.push(BackfillEntry {
            job_id,
            usage: parsed.usage,
            model: parsed.model,
            conversation_id: parsed.conversation_id,
            duration_seconds: parsed.duration_seconds,
        });
    }
    Ok(out)
}

fn is_regular_file(path: &std::path::Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

#[derive(Default)]
struct ParsedAgyLog {
    usage: Option<Usage>,
    model: Option<String>,
    conversation_id: Option<String>,
    duration_seconds: Option<f64>,
}

/// Stream-read one agy log file line by line (skipping lines over
/// `MAX_BACKFILL_LINE` bytes) to extract usage, model, `conversation_id` and
/// `duration_seconds`.
fn read_agy_log_file(path: &std::path::Path) -> anyhow::Result<ParsedAgyLog> {
    use std::io::{BufRead, Read};
    let f = std::fs::File::open(path)
        .map_err(|e| anyhow::anyhow!("opening {}: {e}", path.display()))?;
    let mut r = std::io::BufReader::new(f);
    let mut ex = autobahn_types::usage::LineExtractor::new(autobahn_types::ANTIGRAVITY_STREAM)
        .expect("antigravity-stream-json is supported");
    let mut model: Option<String> = None;
    let mut conversation_id: Option<String> = None;
    let mut duration_seconds: Option<f64> = None;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = (&mut r)
            .take(MAX_BACKFILL_LINE as u64 + 1)
            .read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if buf.last() == Some(&b'\n') {
            buf.pop();
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
        } else if n > MAX_BACKFILL_LINE {
            r.skip_until(b'\n')?;
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        if conversation_id.is_none()
            && line.contains("\"init\"")
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(line)
            && v["event"] == "init"
        {
            conversation_id = v["conversation_id"].as_str().map(str::to_string);
            model = v["init"]["model"].as_str().map(str::to_string);
        }
        if line.contains("\"duration_seconds\"")
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(line)
            && v["event"] == "result"
            && let Some(d) = v["result"]["duration_seconds"]
                .as_f64()
                .filter(|d| d.is_finite() && *d >= 0.0)
        {
            duration_seconds = Some(d);
        }
        ex.feed(line);
    }
    Ok(ParsedAgyLog {
        usage: ex.finish(),
        model,
        conversation_id,
        duration_seconds,
    })
}

/// Reasons a backfill record's usage counts are invalid (negative, non-finite or
/// over the server's bounds). Empty when every present field is in range.
fn invalid_usage_reasons(u: &Usage) -> Vec<String> {
    use autobahn_types::usage::{MAX_COST_USD, MAX_COUNT};
    let mut reasons = Vec::new();
    let check_i64 = |reasons: &mut Vec<String>, name: &str, v: Option<i64>| {
        if let Some(n) = v {
            if n < 0 {
                reasons.push(format!("{name}={n} is negative"));
            } else if n > MAX_COUNT {
                reasons.push(format!("{name}={n} is over the limit ({MAX_COUNT})"));
            }
        }
    };
    check_i64(&mut reasons, "input_tokens", u.input_tokens);
    check_i64(&mut reasons, "output_tokens", u.output_tokens);
    check_i64(&mut reasons, "cache_read_tokens", u.cache_read_tokens);
    check_i64(&mut reasons, "cache_write_tokens", u.cache_write_tokens);
    check_i64(&mut reasons, "turns", u.turns);
    check_i64(&mut reasons, "api_ms", u.api_ms);
    if let Some(c) = u.cost_usd {
        if !c.is_finite() {
            reasons.push("cost_usd is not finite".into());
        } else if c < 0.0 {
            reasons.push(format!("cost_usd={c} is negative"));
        } else if c > MAX_COST_USD {
            reasons.push(format!("cost_usd={c} is over the limit ({MAX_COST_USD})"));
        }
    }
    reasons
}

#[derive(sqlx::FromRow)]
struct BackfillMatch {
    id: String,
    customer_id: String,
    model: Option<String>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
    turns: Option<i64>,
    api_ms: Option<i64>,
    cost_usd: Option<f64>,
}

impl BackfillMatch {
    fn has_usage(&self) -> bool {
        self.input_tokens.is_some()
            || self.output_tokens.is_some()
            || self.cache_read_tokens.is_some()
            || self.cache_write_tokens.is_some()
            || self.turns.is_some()
            || self.api_ms.is_some()
            || self.cost_usd.is_some()
    }
}

impl Service {
    /// Set usage on attempts that currently have no usage recorded, matching
    /// each entry by `attempts.job_id` (or, for attempts from before `job_id`
    /// existed, by their handoff's `session_id` when `attempts.job_id` is
    /// NULL). Refuses to overwrite any attempt that already has any usage
    /// column set, is safe to repeat, and writes nothing when `dry_run` is
    /// true. Records a `usage_backfilled` event per filled attempt.
    pub async fn backfill_attempt_usage(
        &self,
        entries: &[BackfillEntry],
        dry_run: bool,
        by: &str,
    ) -> Result<BackfillReport> {
        let mut seen = std::collections::HashSet::with_capacity(entries.len());
        for e in entries {
            if e.job_id.trim().is_empty() {
                return Err(Error::Invalid("job id is empty".into()));
            }
            check_len("job_id", &e.job_id)?;
            if !seen.insert(e.job_id.as_str()) {
                return Err(Error::Invalid(format!(
                    "duplicate job id in backfill input: {:?}",
                    e.job_id
                )));
            }
        }
        let mut report = BackfillReport {
            dry_run,
            ..Default::default()
        };
        if entries.is_empty() {
            return Ok(report);
        }
        let mut tx = if dry_run {
            None
        } else {
            Some(self.write_tx().await?)
        };
        for entry in entries {
            let Some(raw) = entry.usage.as_ref().filter(|u| **u != Usage::default()) else {
                report.no_usage += 1;
                report.items.push(BackfillItem {
                    job_id: entry.job_id.clone(),
                    status: BackfillStatus::NoUsage,
                    usage: None,
                    warnings: Vec::new(),
                });
                continue;
            };
            let reasons = invalid_usage_reasons(raw);
            if !reasons.is_empty() {
                report.invalid_usage += 1;
                report.items.push(BackfillItem {
                    job_id: entry.job_id.clone(),
                    status: BackfillStatus::InvalidUsage { reasons },
                    usage: None,
                    warnings: Vec::new(),
                });
                continue;
            }
            let u = raw.clone();
            let mut warnings = Vec::new();
            if u.turns.is_none() {
                warnings.push(
                    "record has usage but no turns; once filled, turns cannot be backfilled later"
                        .to_string(),
                );
            }
            let matches = match &mut tx {
                Some(t) => find_attempts_for_job(t, &entry.job_id).await?,
                None => {
                    let mut conn = self.pool.acquire().await?;
                    find_attempts_for_job(&mut conn, &entry.job_id).await?
                }
            };
            match matches.as_slice() {
                [] => {
                    report.no_attempt += 1;
                    report.items.push(BackfillItem {
                        job_id: entry.job_id.clone(),
                        status: BackfillStatus::NoAttempt,
                        usage: Some(u),
                        warnings,
                    });
                }
                [m] if m.has_usage() => {
                    report.already_has_usage += 1;
                    report.items.push(BackfillItem {
                        job_id: entry.job_id.clone(),
                        status: BackfillStatus::AlreadyHasUsage {
                            attempt_id: m.id.clone(),
                        },
                        usage: Some(u),
                        warnings: Vec::new(),
                    });
                }
                [m] => {
                    if let Some(rec_model) = entry
                        .model
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        && m.model.as_deref() != Some(rec_model)
                    {
                        warnings.push(format!(
                            "record model {rec_model:?} differs from attempt model {:?}",
                            m.model.as_deref().unwrap_or("(none)")
                        ));
                    }
                    if let Some(t) = &mut tx {
                        let res = sqlx::query(
                            "UPDATE attempts \
                             SET input_tokens = ?, output_tokens = ?, cache_read_tokens = ?, \
                                 cache_write_tokens = ?, turns = ?, api_ms = ?, cost_usd = ? \
                             WHERE id = ? \
                               AND input_tokens IS NULL AND output_tokens IS NULL \
                               AND cache_read_tokens IS NULL AND cache_write_tokens IS NULL \
                               AND turns IS NULL AND api_ms IS NULL AND cost_usd IS NULL",
                        )
                        .bind(u.input_tokens)
                        .bind(u.output_tokens)
                        .bind(u.cache_read_tokens)
                        .bind(u.cache_write_tokens)
                        .bind(u.turns)
                        .bind(u.api_ms)
                        .bind(u.cost_usd)
                        .bind(&m.id)
                        .execute(&mut **t)
                        .await?;
                        if res.rows_affected() == 0 {
                            report.already_has_usage += 1;
                            report.items.push(BackfillItem {
                                job_id: entry.job_id.clone(),
                                status: BackfillStatus::AlreadyHasUsage {
                                    attempt_id: m.id.clone(),
                                },
                                usage: Some(u),
                                warnings: Vec::new(),
                            });
                            continue;
                        }
                        let mut data = json!({
                            "attempt": m.id,
                            "job_id": entry.job_id,
                            "usage": u,
                            "by": by,
                        });
                        if let Some(cid) = &entry.conversation_id {
                            data["conversation_id"] = json!(cid);
                        }
                        self.record(
                            t,
                            None,
                            super::EventScope {
                                customer_id: &m.customer_id,
                                ..Default::default()
                            },
                            "usage_backfilled",
                            data,
                        )
                        .await?;
                    }
                    report.filled += 1;
                    report.items.push(BackfillItem {
                        job_id: entry.job_id.clone(),
                        status: BackfillStatus::Filled {
                            attempt_id: m.id.clone(),
                        },
                        usage: Some(u),
                        warnings,
                    });
                }
                many => {
                    report.ambiguous += 1;
                    report.items.push(BackfillItem {
                        job_id: entry.job_id.clone(),
                        status: BackfillStatus::Ambiguous {
                            attempt_ids: many.iter().map(|m| m.id.clone()).collect(),
                        },
                        usage: Some(u),
                        warnings: Vec::new(),
                    });
                }
            }
        }
        if let Some(t) = tx
            && report.filled > 0
        {
            t.commit().await?;
        }
        Ok(report)
    }
}

async fn find_attempts_for_job(
    conn: &mut sqlx::SqliteConnection,
    job_id: &str,
) -> Result<Vec<BackfillMatch>> {
    let by_job: Vec<BackfillMatch> = sqlx::query_as(
        "SELECT a.id, c.id AS customer_id, a.model, a.input_tokens, a.output_tokens, \
                a.cache_read_tokens, a.cache_write_tokens, a.turns, a.api_ms, a.cost_usd \
         FROM attempts a \
         JOIN tasks t ON t.id = a.task_id \
         JOIN projects p ON p.id = t.project_id \
         JOIN customers c ON c.id = p.customer_id \
         WHERE a.job_id = ? \
         ORDER BY a.created_at ASC, a.id ASC",
    )
    .bind(job_id)
    .fetch_all(&mut *conn)
    .await?;
    if !by_job.is_empty() {
        return Ok(by_job);
    }
    Ok(sqlx::query_as(
        "SELECT a.id, c.id AS customer_id, a.model, a.input_tokens, a.output_tokens, \
                a.cache_read_tokens, a.cache_write_tokens, a.turns, a.api_ms, a.cost_usd \
         FROM attempts a \
         JOIN handoffs h ON h.id = a.handoff_id \
         JOIN tasks t ON t.id = a.task_id \
         JOIN projects p ON p.id = t.project_id \
         JOIN customers c ON c.id = p.customer_id \
         WHERE a.job_id IS NULL AND h.session_id = ? \
         ORDER BY a.created_at ASC, a.id ASC",
    )
    .bind(job_id)
    .fetch_all(&mut *conn)
    .await?)
}

/// Check a prompt template name and version. Empty strings are rejected, not
/// stored as NULL, so a client that sends one learns it sent nothing useful.
/// The version must be a sha256 as 64 lowercase hex digits; the server cannot
/// check what was hashed.
fn validate_template(name: &Option<String>, version: &Option<String>) -> Result<()> {
    // sha256 of no bytes: what a hash command prints when its input was empty.
    const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    if let Some(n) = name {
        if n.trim().is_empty() {
            return Err(Error::Invalid("prompt_template must not be empty".into()));
        }
        if n.trim() != n {
            return Err(Error::Invalid(
                "prompt_template must not have leading or trailing whitespace".into(),
            ));
        }
        check_len("prompt_template", n)?;
    }
    if let Some(v) = version {
        check_len("prompt_template_version", v)?;
        if v.len() != 64 || !v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(Error::Invalid(
                "prompt_template_version must be a sha256 as 64 lowercase hex characters".into(),
            ));
        }
        if v == EMPTY_SHA256 {
            return Err(Error::Invalid(
                "prompt_template_version is the sha256 of empty input: the hash command read nothing".into(),
            ));
        }
    }
    Ok(())
}
