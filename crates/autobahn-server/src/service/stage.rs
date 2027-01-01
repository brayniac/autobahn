//! The derived SDLC stage of a task (docs/pipeline.md).
//!
//! `stage` and `stage_detail` are a read-time function of signals the server
//! already stores, never a column: [`derive`] is the derivation table of
//! docs/pipeline.md section 2, over a [`StageSignals`] and a time, and
//! [`Service::fill_stages`] is the live read that builds the signals from
//! current columns with a fixed set of batched queries (section 3). The
//! fields are presentation only: no scheduling, demand, attention or gate
//! reads them, and clients must not parse `stage_detail`.
//!
//! A task's `blocked` stage is narrower than the `blocked` task state: a
//! parked experiment is `measuring` and a task waiting for a person is
//! `needs-you`, so `blocked` is only the rest (waiting on a machine or the
//! clock).

use std::collections::{HashMap, HashSet};

use sqlx::SqliteConnection;

use super::Service;
use super::stored::stored_or_warn;
use crate::brief::excerpt;
use crate::error::Result;
use crate::model::{GroupState, SlotState, Task};

/// The labels that put a task in the `research` stage (docs/pipeline.md
/// section 2.1; adopted by the owner on AB-3996, 2026-12-29).
pub const RESEARCH_LABELS: [&str; 4] = ["research-read", "research", "design", "investigation"];

/// How many characters of an open question the `needs-you` detail shows.
const QUESTION_CHARS: usize = 100;

/// One derived stage per task; [`derive`] picks the first matching row of
/// the table in docs/pipeline.md section 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Inbox,
    Backlog,
    Research,
    Ready,
    Development,
    Measuring,
    Review,
    Merge,
    NeedsYou,
    Blocked,
    Done,
    Canceled,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Inbox => "inbox",
            Stage::Backlog => "backlog",
            Stage::Research => "research",
            Stage::Ready => "ready",
            Stage::Development => "development",
            Stage::Measuring => "measuring",
            Stage::Review => "review",
            Stage::Merge => "merge",
            Stage::NeedsYou => "needs-you",
            Stage::Blocked => "blocked",
            Stage::Done => "done",
            Stage::Canceled => "canceled",
        }
    }
}

/// The task's newest attempt, with its newest review and, for an attempt in
/// a group, whether that group's newest selection chose an attempt.
#[derive(Debug, Clone, Default)]
pub struct AttemptSignal {
    pub succeeded: bool,
    pub in_group: bool,
    /// The worker's agent name.
    pub agent: String,
    pub branch: Option<String>,
    pub created_at: i64,
    /// The newest review of this attempt.
    pub review: Option<ReviewSignal>,
    /// For an attempt in a group: whether the group's newest selection chose
    /// an attempt (any attempt, not necessarily this one). None without a
    /// selection.
    pub group_selection_chose: Option<bool>,
}

/// The newest review of the newest attempt.
#[derive(Debug, Clone, Copy)]
pub struct ReviewSignal {
    pub accepted: bool,
    pub created_at: i64,
}

/// The task's newest attempt group, its slots and its newest selection.
#[derive(Debug, Clone, Default)]
pub struct GroupSignal {
    /// `open` or `abandoning`: a job may still run or start.
    pub live: bool,
    /// `abandoned`: ended without a selection being required.
    pub abandoned: bool,
    /// Slots that are not `replaced` or `canceled`.
    pub slots: i64,
    pub ended_slots: i64,
    /// The slot whose attempt the newest selection chose.
    pub chosen_slot: Option<i64>,
}

/// The task's oldest open owner question.
#[derive(Debug, Clone, Default)]
pub struct QuestionSignal {
    pub number: i64,
    pub question: String,
    pub created_at: i64,
}

/// The task's newest claim by a dispatched job, from the `task_claimed`
/// and `lease_renewed` events (an actor that holds a plain lease and claims
/// again with a job id records a renewal). The merge gate is shut while it
/// has no attempt yet: a job's attempt is uploaded after the task enters
/// review, so an earlier accepted attempt would otherwise read as `merge`
/// while rework is in flight. A claim its holder released without a handoff
/// never ran a worker (every such release in autobahn-client leaves the
/// handoff out), will record no attempt, and does not shut the gate.
#[derive(Debug, Clone, Default)]
pub struct JobClaimSignal {
    /// Whether an attempt of this claim's job is recorded: one carrying the
    /// job id, or any attempt recorded at or after the claim (a client may
    /// not record the job id).
    pub has_attempt: bool,
    /// Whether the first lease-ending event after the claim was a release
    /// by the lease holder without a handoff (not a forced release by
    /// someone else, which says nothing about whether the job ran).
    pub released_without_handoff: bool,
}

/// Everything [`derive`] reads. The live read fills it from current columns
/// ([`Service::fill_stages`]); the stage timeline (docs/pipeline.md section
/// 3.2, a later task) fills it from history.
#[derive(Debug, Clone, Default)]
pub struct StageSignals {
    /// The task state, e.g. "in_progress".
    pub state: String,
    pub proposed: bool,
    pub labels: Vec<String>,
    /// For a blocked task: "person" or "external".
    pub blocked_on: Option<String>,
    /// Display name of the lease holder, if a lease is set (live or lapsed
    /// and not yet swept).
    pub lease_holder: Option<String>,
    pub lease_expires_at: Option<i64>,
    /// Whether the lease's session id is a dispatched job's id.
    pub lease_is_job: bool,
    /// For a task in progress, the state its claim moved it from.
    pub in_progress_from: Option<String>,
    /// Display name of the task's creator, for the `inbox` detail.
    pub created_by: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// Experiment ids parked in the newest handoff; read only for a blocked
    /// task labelled `experiment`, empty otherwise.
    pub parked: Vec<String>,
    pub attempt: Option<AttemptSignal>,
    pub group: Option<GroupSignal>,
    /// The oldest open owner question.
    pub question: Option<QuestionSignal>,
    /// Read only for a task in `review` or `in_progress`, the states whose
    /// rows read the merge gate; None otherwise, and when no job ever
    /// claimed the task.
    pub job_claim: Option<JobClaimSignal>,
}

/// What [`derive`] returns.
#[derive(Debug, Clone)]
pub struct StageRead {
    pub stage: Stage,
    /// One line for the pipeline view; empty when the stage name says it
    /// all. Presentation, not contract: clients must not parse it.
    pub detail: String,
    /// An open owner question, or an open task labelled `needs-owner`.
    pub needs_owner: bool,
}

impl StageSignals {
    fn live_lease(&self, now: i64) -> bool {
        self.lease_holder.is_some() && self.lease_expires_at.is_some_and(|e| e > now)
    }

    fn label(&self, label: &str) -> bool {
        self.labels.iter().any(|l| l == label)
    }

    fn research(&self) -> bool {
        self.labels
            .iter()
            .any(|l| RESEARCH_LABELS.contains(&l.as_str()))
    }

    /// Row 8's condition: a parked experiment.
    fn parked_experiment(&self) -> bool {
        self.state == "blocked" && self.label("experiment") && !self.parked.is_empty()
    }

    /// Whether the newest job claim's attempt is still to come, which shuts
    /// the merge gate.
    fn job_attempt_pending(&self) -> bool {
        self.job_claim
            .as_ref()
            .is_some_and(|c| !c.has_attempt && !c.released_without_handoff)
    }

    /// The merge gate (docs/pipeline.md section 2): open when the newest
    /// attempt is outside a group, succeeded, and its newest review is
    /// `accept`, or is in a group whose newest selection chose an attempt;
    /// shut while the newest job claim has no attempt yet.
    fn merge_gate_open(&self) -> bool {
        if self.job_attempt_pending() {
            return false;
        }
        match &self.attempt {
            None => false,
            Some(a) if a.in_group => a.group_selection_chose == Some(true),
            Some(a) => a.succeeded && a.review.is_some_and(|r| r.accepted),
        }
    }

    fn holder(&self) -> &str {
        self.lease_holder.as_deref().unwrap_or("?")
    }
}

/// "5 min", "3 h", "2 d", "1 mo"; "under 1 min" below a minute (or for a
/// clock that went backwards). Thresholds as the web UI's `rel_age`.
fn span(ms: i64) -> String {
    const MINUTE: i64 = 60_000;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    const MONTH: i64 = 30 * DAY;
    let (n, unit) = if ms < MINUTE {
        return "under 1 min".into();
    } else if ms < HOUR {
        (ms / MINUTE, "min")
    } else if ms < 48 * HOUR {
        (ms / HOUR, "h")
    } else if ms < 60 * DAY {
        (ms / DAY, "d")
    } else {
        (ms / MONTH, "mo")
    };
    format!("{n} {unit}")
}

/// `text` with each run of whitespace (newlines included) collapsed to one
/// space, as `stage_detail` is one line.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn ago(now: i64, at: i64) -> String {
    format!("{} ago", span(now - at))
}

/// The detail of the `merge` stage.
fn merge_detail(s: &StageSignals, now: i64) -> String {
    if let Some(a) = &s.attempt
        && a.in_group
    {
        return match s.group.as_ref().and_then(|g| g.chosen_slot) {
            Some(n) => format!("attempt of slot {n} chosen from group"),
            None => "attempt chosen from group".into(),
        };
    }
    let (review, branch) = match &s.attempt {
        Some(a) => (a.review, a.branch.as_deref()),
        None => (None, None),
    };
    let accepted = match review {
        Some(r) => format!("accepted {}", ago(now, r.created_at)),
        None => "accepted".into(),
    };
    match branch {
        Some(b) => format!("{accepted}; branch {b} unmerged"),
        None => accepted,
    }
}

/// The detail of the `review` stage for a task in the `review` state
/// (rows 10-11 fall to it when the gate is shut).
fn review_detail(s: &StageSignals, now: i64) -> String {
    let Some(a) = &s.attempt else {
        return "in review, no attempt recorded".into();
    };
    if a.in_group && a.group_selection_chose != Some(true) {
        return match s.group.as_ref() {
            Some(g) if g.abandoned => "group abandoned, no attempt chosen".into(),
            _ => "group finished, no attempt chosen".into(),
        };
    }
    if s.job_attempt_pending()
        && let Some(r) = a.review
        && r.accepted
    {
        return format!(
            "accepted {}; a newer job's attempt is not yet recorded",
            ago(now, r.created_at)
        );
    }
    match a.review {
        Some(r) if !r.accepted => format!("rejected {}, awaiting rework", ago(now, r.created_at)),
        _ => format!(
            "attempt by {} awaits review ({})",
            a.agent,
            ago(now, a.created_at)
        ),
    }
}

/// The detail of the `development` stage (row 6).
fn development_detail(s: &StageSignals, now: i64) -> String {
    if s.live_lease(now) {
        let expires = s.lease_expires_at.unwrap_or(now);
        return format!(
            "{} holds the lease, expires in {}",
            s.holder(),
            span(expires - now)
        );
    }
    if let (Some(h), Some(e)) = (&s.lease_holder, s.lease_expires_at) {
        return format!("lease of {h} expired {}", ago(now, e));
    }
    if let Some(g) = s.group.as_ref().filter(|g| g.live) {
        return format!("{} of {} done", g.ended_slots, g.slots);
    }
    String::new()
}

/// The line for an open owner question, as the `needs-you` detail says it:
/// "question #qN open <age>: <its first 100 characters on one line>". The
/// pipeline view uses it for a question on a task in another stage.
pub(crate) fn question_detail(q: &QuestionSignal, now: i64) -> String {
    format!(
        "question #q{} open {}: {}",
        q.number,
        span(now - q.created_at),
        one_line(&excerpt(&q.question, QUESTION_CHARS))
    )
}

/// The detail of the `needs-you` stage (row 7).
fn needs_you_detail(s: &StageSignals, now: i64) -> String {
    if let Some(q) = &s.question {
        return question_detail(q, now);
    }
    format!("blocked on a person for {}", span(now - s.updated_at))
}

/// The detail of the `measuring` stage (row 8).
fn measuring_detail(s: &StageSignals) -> String {
    let Some(first) = s.parked.first() else {
        return String::new();
    };
    match s.parked.len() {
        1 => format!("waiting on experiment {first}"),
        n => format!("waiting on experiment {first} +{} more", n - 1),
    }
}

/// The detail of the `ready` stage (row 13).
fn ready_detail(s: &StageSignals, now: i64) -> String {
    if let Some(a) = &s.attempt {
        if a.review.is_some_and(|r| !r.accepted) {
            return "rework after rejection".into();
        }
        if !a.succeeded {
            return format!("newest attempt failed {}", ago(now, a.created_at));
        }
    }
    format!("ready for {}", span(now - s.updated_at))
}

/// The derivation table of docs/pipeline.md section 2: one stage per task,
/// first matching row wins. Total over every (state, signals) combination.
pub fn derive(s: &StageSignals, now: i64) -> StageRead {
    let closed = autobahn_types::task_state_closed(&s.state);
    let needs_owner =
        s.question.is_some() || (!closed && s.label(super::questions::NEEDS_OWNER_LABEL));
    let read = |stage, detail| StageRead {
        stage,
        detail,
        needs_owner,
    };
    // Rows 1-3: terminal states and the inbox.
    if s.state == "canceled" {
        return read(Stage::Canceled, String::new());
    }
    if s.state == "done" {
        return read(Stage::Done, String::new());
    }
    if s.proposed {
        return read(
            Stage::Inbox,
            format!("proposed by {} {}", s.created_by, ago(now, s.created_at)),
        );
    }
    // Rows 4-5: a lead or a person reviewing in its own session. A job's
    // lease on such a task is rework and falls to row 6.
    if s.state == "in_progress"
        && s.in_progress_from.as_deref() == Some("review")
        && !s.lease_is_job
    {
        if s.merge_gate_open() {
            return read(Stage::Merge, merge_detail(s, now));
        }
        return read(Stage::Review, format!("held by {}", s.holder()));
    }
    // Row 6: work in hand wins over everything below, a resumed (still
    // blocked) experiment included.
    let working =
        s.state == "in_progress" || s.live_lease(now) || s.group.as_ref().is_some_and(|g| g.live);
    if working {
        if s.research() {
            let detail = if s.live_lease(now) {
                format!("reading under {}", s.holder())
            } else {
                development_detail(s, now)
            };
            return read(Stage::Research, detail);
        }
        return read(Stage::Development, development_detail(s, now));
    }
    // Row 7: the owner (or a person) must act. "Not parked" keeps a parked
    // experiment whose blocked_on was never set in row 8. A needs-owner
    // label with no open question is the lead's to convert (AB-3986): it
    // sets needs_owner, not this stage.
    if s.question.is_some()
        || (s.state == "blocked"
            && (s.blocked_on.as_deref() == Some("person")
                || (s.blocked_on.is_none() && !s.parked_experiment())))
    {
        return read(Stage::NeedsYou, needs_you_detail(s, now));
    }
    // Row 8: a parked experiment.
    if s.parked_experiment() {
        return read(Stage::Measuring, measuring_detail(s));
    }
    // Row 9: the rest of blocked, waiting on a machine or the clock.
    if s.state == "blocked" {
        return read(
            Stage::Blocked,
            format!("blocked on external for {}", span(now - s.updated_at)),
        );
    }
    // Rows 10-11: review, split by the merge gate.
    if s.state == "review" {
        if s.merge_gate_open() {
            return read(Stage::Merge, merge_detail(s, now));
        }
        return read(Stage::Review, review_detail(s, now));
    }
    // Row 12: reached only in backlog or ready.
    if s.research() {
        let detail = if s.state == "ready" { "queued" } else { "" };
        return read(Stage::Research, detail.into());
    }
    // Rows 13-14.
    if s.state == "ready" {
        return read(Stage::Ready, ready_detail(s, now));
    }
    read(Stage::Backlog, String::new())
}

// ---- The live read ---------------------------------------------------------

#[derive(sqlx::FromRow)]
struct AttemptRow {
    task_id: String,
    outcome: String,
    in_group: bool,
    agent: String,
    branch: Option<String>,
    created_at: i64,
    verdict: Option<String>,
    review_at: Option<i64>,
    group_chose: Option<bool>,
}

#[derive(sqlx::FromRow)]
struct GroupRow {
    task_id: String,
    group_id: String,
    state: String,
    /// A slot state this server does not know, if any.
    unknown_slot: Option<String>,
    slots: i64,
    ended_slots: i64,
    chosen_slot: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct QuestionRow {
    task_id: String,
    number: i64,
    question: String,
    created_at: i64,
}

#[derive(sqlx::FromRow)]
struct EventRow {
    task_id: String,
    kind: String,
    session: Option<String>,
    has_handoff: bool,
    forced: bool,
    state_change: bool,
    has_attempt: bool,
}

fn ids_json(ids: impl Iterator<Item = impl AsRef<str>>) -> Result<String> {
    let ids: Vec<String> = ids.map(|s| s.as_ref().to_string()).collect();
    Ok(serde_json::to_string(&ids).map_err(anyhow::Error::from)?)
}

/// The newest attempt per task, with its newest review and, for one in a
/// group, whether its group's newest selection chose an attempt.
async fn newest_attempts(
    conn: &mut SqliteConnection,
    ids: &str,
) -> Result<HashMap<String, AttemptSignal>> {
    let rows: Vec<AttemptRow> = sqlx::query_as(
        "SELECT a.task_id, a.outcome, a.group_id IS NOT NULL AS in_group, a.agent, \
                a.branch, a.created_at, r.verdict, r.created_at AS review_at, \
                (SELECT s.chosen_attempt_id IS NOT NULL FROM group_selections s \
                 WHERE s.group_id = a.group_id \
                 ORDER BY s.rowid DESC LIMIT 1) AS group_chose \
         FROM json_each(?1) AS ids \
         JOIN attempts a ON a.rowid = (SELECT a2.rowid FROM attempts a2 \
             WHERE a2.task_id = ids.value \
             ORDER BY a2.created_at DESC, a2.rowid DESC LIMIT 1) \
         LEFT JOIN reviews r ON r.id = (SELECT r2.id FROM reviews r2 \
             WHERE r2.attempt_id = a.id \
             ORDER BY r2.created_at DESC, r2.rowid DESC LIMIT 1)",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.task_id,
                AttemptSignal {
                    succeeded: r.outcome == "succeeded",
                    in_group: r.in_group,
                    agent: r.agent,
                    branch: r.branch,
                    created_at: r.created_at,
                    review: r.verdict.map(|v| ReviewSignal {
                        accepted: v == "accept",
                        created_at: r.review_at.unwrap_or_default(),
                    }),
                    group_selection_chose: r.group_chose,
                },
            )
        })
        .collect())
}

/// The newest group per task, its slot counts and its newest selection.
async fn newest_groups(
    conn: &mut SqliteConnection,
    ids: &str,
) -> Result<HashMap<String, GroupSignal>> {
    let rows: Vec<GroupRow> = sqlx::query_as(
        "SELECT g.task_id, g.id AS group_id, g.state, \
                (SELECT MIN(j.state) FROM group_jobs j WHERE j.group_id = g.id \
                 AND j.state NOT IN ('planned', 'claimed', 'ended', 'canceled', 'replaced')) \
                 AS unknown_slot, \
                (SELECT COUNT(*) FROM group_jobs j WHERE j.group_id = g.id \
                 AND j.state NOT IN ('replaced', 'canceled')) AS slots, \
                (SELECT COUNT(*) FROM group_jobs j WHERE j.group_id = g.id \
                 AND j.state = 'ended') AS ended_slots, \
                (SELECT j2.slot FROM group_jobs j2 JOIN attempts a2 \
                 ON a2.id = s.chosen_attempt_id AND a2.job_id = j2.job_id \
                 WHERE j2.group_id = g.id) AS chosen_slot \
         FROM json_each(?1) AS ids \
         JOIN attempt_groups g ON g.rowid = (SELECT MAX(g2.rowid) FROM attempt_groups g2 \
             WHERE g2.task_id = ids.value) \
         LEFT JOIN group_selections s ON s.rowid = (SELECT MAX(s2.rowid) \
             FROM group_selections s2 WHERE s2.group_id = g.id)",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?;
    // A group with an unknown group or slot state is left out, as if the
    // task had none, with a warning (AB-5331; `super::stored`).
    Ok(rows
        .into_iter()
        .filter_map(|r| {
            let of = || format!("group {}", r.group_id);
            let state: GroupState = stored_or_warn(of, &r.state)?;
            if let Some(slot) = &r.unknown_slot {
                stored_or_warn::<SlotState>(of, slot)?;
            }
            Some((
                r.task_id,
                GroupSignal {
                    live: state.is_live(),
                    abandoned: state == GroupState::Abandoned,
                    slots: r.slots,
                    ended_slots: r.ended_slots,
                    chosen_slot: r.chosen_slot,
                },
            ))
        })
        .collect())
}

/// The oldest open owner question per task.
async fn open_questions(
    conn: &mut SqliteConnection,
    ids: &str,
) -> Result<HashMap<String, QuestionSignal>> {
    let rows: Vec<QuestionRow> = sqlx::query_as(
        "SELECT q.task_id, q.number, q.question, q.created_at \
         FROM json_each(?1) AS ids \
         JOIN owner_questions q ON q.task_id = ids.value AND q.state = 'open' \
         AND q.number = (SELECT MIN(q2.number) FROM owner_questions q2 \
             WHERE q2.task_id = ids.value AND q2.state = 'open')",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.task_id,
                QuestionSignal {
                    number: r.number,
                    question: r.question,
                    created_at: r.created_at,
                },
            )
        })
        .collect())
}

/// Where the fold of [`newest_job_claims`] is for one task.
struct ClaimFold {
    /// The job whose stretch is open, None once a lease-ending event or
    /// another session's claim ended it.
    open_job: Option<String>,
    claim: JobClaimSignal,
}

/// The newest job claim per task, from the lease lifecycle events
/// (`events_task` index): the newest `task_claimed` or `lease_renewed`
/// whose session id is a job id (other than a renewal of the job already
/// holding the lease), whether an attempt of it is recorded, and whether
/// the first lease-ending event after it was the holder's release without
/// a handoff (the job never ran). A `lease_broken` is not read: the claim
/// that broke the lease is recorded after it in the same transaction and
/// ends the stretch itself.
async fn newest_job_claims(
    conn: &mut SqliteConnection,
    ids: &str,
) -> Result<HashMap<String, JobClaimSignal>> {
    let rows: Vec<EventRow> = sqlx::query_as(
        "SELECT e.task_id, e.kind, \
                json_extract(e.data, '$.agent.session_id') AS session, \
                json_extract(e.data, '$.handoff_id') IS NOT NULL AS has_handoff, \
                json_extract(e.data, '$.forced_over') IS NOT NULL AS forced, \
                (e.kind = 'task_updated' \
                 AND (json_extract(e.data, '$.state') IS NOT NULL \
                      OR json_extract(e.data, '$.reproposed') IS NOT NULL)) AS state_change, \
                (e.kind IN ('task_claimed', 'lease_renewed') AND EXISTS (SELECT 1 FROM attempts a \
                 WHERE a.task_id = e.task_id AND (a.job_id = \
                     json_extract(e.data, '$.agent.session_id') \
                     OR a.created_at >= e.at))) AS has_attempt \
         FROM json_each(?1) AS ids \
         JOIN events e ON e.task_id = ids.value \
         WHERE e.kind IN ('task_claimed', 'lease_renewed', 'task_released', \
                          'task_completed', 'lease_expired', 'task_updated') \
         ORDER BY e.task_id, e.id",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?;
    let mut folds: HashMap<String, ClaimFold> = HashMap::new();
    for e in rows {
        let job = e
            .session
            .as_deref()
            .filter(|s| autobahn_types::is_job_id(s));
        let fold = folds.get_mut(&e.task_id);
        let open = fold.as_ref().and_then(|f| f.open_job.as_deref());
        match e.kind.as_str() {
            // A renewal of the open job's own lease, or of a plain lease,
            // changes nothing.
            "lease_renewed" if job.is_none() || job == open => {}
            "task_claimed" | "lease_renewed" => match job {
                Some(j) => {
                    folds.insert(
                        e.task_id,
                        ClaimFold {
                            open_job: Some(j.to_string()),
                            claim: JobClaimSignal {
                                has_attempt: e.has_attempt,
                                released_without_handoff: false,
                            },
                        },
                    );
                }
                // A person's or a lead session's claim ends the job's
                // stretch.
                None => {
                    if let Some(f) = fold {
                        f.open_job = None;
                    }
                }
            },
            "task_updated" if !e.state_change => {}
            kind => {
                // The first lease-ending event after the claim decides.
                if let Some(f) = fold
                    && f.open_job.is_some()
                {
                    if kind == "task_released" && !e.has_handoff && !e.forced {
                        f.claim.released_without_handoff = true;
                    }
                    f.open_job = None;
                }
            }
        }
    }
    Ok(folds.into_iter().map(|(id, f)| (id, f.claim)).collect())
}

/// The park lines of the newest (non-group) handoff per task.
async fn park_lines(
    conn: &mut SqliteConnection,
    ids: &str,
) -> Result<HashMap<String, Vec<String>>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT h.task_id, h.body FROM json_each(?1) AS ids \
         JOIN handoffs h ON h.id = (SELECT h2.id FROM handoffs h2 \
             WHERE h2.task_id = ids.value AND h2.group_id IS NULL \
             ORDER BY h2.created_at DESC, h2.id DESC LIMIT 1)",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, body)| (id, autobahn_types::experiment::parked_experiments(&body)))
        .collect())
}

impl Service {
    /// Fill `stage`, `stage_detail` and `needs_owner` on `tasks` from current
    /// columns, with one batched query each for the newest attempts (and
    /// their reviews and group selections), the newest groups, the open
    /// owner questions, the newest job claims (only for tasks in `review` or
    /// `in_progress`, the states whose rows read the merge gate) and the
    /// park lines (only for blocked tasks labelled `experiment`).
    pub(crate) async fn fill_stages(&self, tasks: &mut [Task]) -> Result<()> {
        if tasks.is_empty() {
            return Ok(());
        }
        let now = self.clock.now();
        let mut conn = self.pool.acquire().await?;
        let all = ids_json(tasks.iter().map(|t| t.id.as_str()))?;
        let mut attempts = newest_attempts(&mut conn, &all).await?;
        let mut groups = newest_groups(&mut conn, &all).await?;
        let mut questions = open_questions(&mut conn, &all).await?;
        let gated: HashSet<&str> = tasks
            .iter()
            .filter(|t| matches!(t.state.as_str(), "review" | "in_progress"))
            .map(|t| t.id.as_str())
            .collect();
        let mut claims = if gated.is_empty() {
            HashMap::new()
        } else {
            newest_job_claims(&mut conn, &ids_json(gated.iter())?).await?
        };
        let parked_ids: HashSet<&str> = tasks
            .iter()
            .filter(|t| t.state == "blocked" && t.labels.iter().any(|l| l == "experiment"))
            .map(|t| t.id.as_str())
            .collect();
        let mut parked = if parked_ids.is_empty() {
            HashMap::new()
        } else {
            park_lines(&mut conn, &ids_json(parked_ids.iter())?).await?
        };
        for t in tasks {
            let signals = StageSignals {
                state: t.state.clone(),
                proposed: t.proposed,
                labels: t.labels.clone(),
                blocked_on: t.blocked_on.clone(),
                lease_holder: t.lease_holder.clone(),
                lease_expires_at: t.lease_expires_at,
                lease_is_job: t.lease_job().is_some(),
                in_progress_from: t.in_progress_from.clone(),
                created_by: t.created_by.clone(),
                created_at: t.created_at,
                updated_at: t.updated_at,
                parked: parked.remove(t.id.as_str()).unwrap_or_default(),
                attempt: attempts.remove(t.id.as_str()),
                group: groups.remove(t.id.as_str()),
                question: questions.remove(t.id.as_str()),
                job_claim: claims.remove(t.id.as_str()),
            };
            let read = derive(&signals, now);
            t.stage = Some(read.stage.as_str().to_string());
            t.stage_detail = Some(read.detail);
            t.needs_owner = Some(read.needs_owner);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans() {
        assert_eq!(span(0), "under 1 min");
        assert_eq!(span(59_999), "under 1 min");
        assert_eq!(span(60_000), "1 min");
        assert_eq!(span(59 * 60_000), "59 min");
        assert_eq!(span(60 * 60_000), "1 h");
        assert_eq!(span(47 * 3_600_000), "47 h");
        assert_eq!(span(48 * 3_600_000), "2 d");
        assert_eq!(span(59 * 86_400_000), "59 d");
        assert_eq!(span(61 * 86_400_000), "2 mo");
        assert_eq!(span(-5), "under 1 min");
    }
}
