//! Token accounting read back out: one attempt's per-turn breakdown, one
//! task's usage across its attempts, reviews and lead windows, a project's
//! usage by worker and model with its lead-session usage, and a project's
//! usage per day. Also where lead-session windows are recorded (AB-151).
//!
//! Every cost here is notional: the agent's own figure at list prices, not a
//! charge for subscription use.
//!
//! A lead window belongs to its project. It is attributed to a task only
//! when that task is the only task of the project with a lease interval
//! that overlaps the window. A lease interval runs from a `task_claimed`
//! event (a dispatch or a pickup) to the task's next `task_released`,
//! `task_completed`, `lease_expired` or `lease_broken` event, or the
//! `task_updated` event of a state change, whichever comes first; a lease
//! still held ends at its `lease_expires_at`. A task released, reopened and
//! claimed again has one interval per lease. Attributing every overlapping task would count a
//! window once per task.

use std::collections::{BTreeMap, HashMap};

use schemars::JsonSchema;
use serde::Serialize;

use super::Service;
use crate::error::{Error, Result};
use crate::model::Actor;
use crate::usage::Usage;
use autobahn_types::lead::DAY_MS;
pub use autobahn_types::lead::{LeadMark, NewLeadUsage, RecordedLeadUsage};
use autobahn_types::turns::{Breakdown, Summary, Turn, summarize};

/// Tool calls listed in [`AttemptUsage::summary`]'s `top_context_adders`.
const TOP_ADDERS: usize = 10;

/// Stated on every rollup so a reader does not take the cost as a charge.
pub const COST_NOTE: &str = "cost_usd is notional (the agent's figure at list prices), not a \
    charge for subscription use. Lead-session usage counts only windows recorded with \
    record_lead_usage; a task's lead usage counts only windows during which no other task's \
    lease interval overlaps.";

/// Most windows one record_lead_usage call may carry: a year of days with
/// two models each.
pub const MAX_LEAD_WINDOWS: usize = 732;
/// How far after the server's time a lead window may end: clock skew
/// between the lead's machine and the server.
const MAX_LEAD_SKEW_MS: i64 = 60 * 60 * 1000;
/// Longest session id or model name accepted with lead usage, in bytes.
const MAX_LEAD_ID: usize = 128;

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AttemptUsage {
    pub attempt: String,
    pub task: String,
    pub worker: Option<String>,
    pub model: Option<String>,
    /// The attempt's totals, as stored at ingest.
    pub usage: Option<Usage>,
    /// Absent when the attempt has no per-turn breakdown: its trajectory
    /// was not sent (over the size limit), had no turns, or it was recorded
    /// before AB-146 and not backfilled.
    pub summary: Option<Summary>,
    /// Every turn, only when asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turns: Option<Vec<Turn>>,
    pub note: &'static str,
}

/// Sums over a set of usage records. A record without usage adds to
/// `records` only. `cost_usd` is `None` when no record in the group has a
/// recorded cost (`with_cost == 0`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UsageTotals {
    pub records: usize,
    pub with_usage: usize,
    /// Records in the group with a recorded `cost_usd`. When less than
    /// `records`, `cost_usd` omits the uncosted records.
    pub with_cost: usize,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub turns: i64,
    pub cost_usd: Option<f64>,
}

/// Descending order for optional costs: known costs largest first, then
/// unknown (`None`).
pub(crate) fn cmp_cost_desc(a: Option<f64>, b: Option<f64>) -> std::cmp::Ordering {
    match (a, b) {
        (Some(x), Some(y)) => y.total_cmp(&x),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

impl UsageTotals {
    fn add(&mut self, u: Option<&Usage>) {
        self.records += 1;
        let Some(u) = u else {
            return;
        };
        self.with_usage += 1;
        let s = |acc: &mut i64, v: Option<i64>| *acc = acc.saturating_add(v.unwrap_or(0));
        s(&mut self.input_tokens, u.input_tokens);
        s(&mut self.output_tokens, u.output_tokens);
        s(&mut self.cache_read_tokens, u.cache_read_tokens);
        s(&mut self.cache_write_tokens, u.cache_write_tokens);
        s(&mut self.turns, u.turns);
        if let Some(c) = u.cost_usd {
            self.with_cost += 1;
            self.cost_usd = Some(self.cost_usd.unwrap_or(0.0) + c);
        }
    }

    /// Every token the totals count: input, output, cache read and cache
    /// write together.
    pub fn tokens(&self) -> i64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    pub fn merge(&mut self, o: &UsageTotals) {
        self.records += o.records;
        self.with_usage += o.with_usage;
        self.with_cost += o.with_cost;
        self.input_tokens = self.input_tokens.saturating_add(o.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(o.output_tokens);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(o.cache_read_tokens);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(o.cache_write_tokens);
        self.turns = self.turns.saturating_add(o.turns);
        if let Some(c) = o.cost_usd {
            self.cost_usd = Some(self.cost_usd.unwrap_or(0.0) + c);
        }
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AttemptLine {
    pub id: String,
    pub worker: Option<String>,
    pub model: Option<String>,
    pub outcome: String,
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ReviewLine {
    pub id: String,
    pub attempt: String,
    pub model: Option<String>,
    pub verdict: String,
    /// The reviewer's brief as recorded, such as `cs:review/t1` for a light
    /// review (AB-149).
    pub prompt_template: Option<String>,
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TaskUsage {
    pub task: String,
    /// Attempts recorded: the rounds it took, whether or not one was
    /// accepted.
    pub rounds: usize,
    /// Whether any attempt has an accept review.
    pub accepted: bool,
    pub attempts: Vec<AttemptLine>,
    pub reviews: Vec<ReviewLine>,
    pub attempt_totals: UsageTotals,
    pub review_totals: UsageTotals,
    /// Lead-session windows attributed to this task: those that overlap
    /// one of its lease intervals and no other task's.
    pub lead_windows: Vec<LeadWindowLine>,
    pub lead_totals: UsageTotals,
    /// Attempts, reviews and attributed lead windows together.
    pub total: UsageTotals,
    pub note: &'static str,
}

/// One recorded window of a lead session.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct LeadWindowLine {
    pub session_id: String,
    pub model: Option<String>,
    /// Unix ms of the window's first and last message.
    pub started_at: i64,
    pub ended_at: i64,
    pub usage: Option<Usage>,
}

/// A project's lead-session usage. Every window counts in `totals`, which
/// is not split among tasks or workers.
#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct LeadTotals {
    /// Distinct lead sessions with a recorded window.
    pub sessions: usize,
    pub totals: UsageTotals,
    /// The part of `totals` in windows attributed to exactly one task.
    pub attributed: UsageTotals,
    /// The rest: windows that overlap no task's lease interval, or the
    /// intervals of more than one task.
    pub unattributed: UsageTotals,
}

/// One worker and model in a project.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct WorkerUsage {
    pub worker: Option<String>,
    pub model: Option<String>,
    pub attempts: usize,
    /// Attempts with at least one review.
    pub reviewed: usize,
    /// Attempts with an accept review.
    pub accepted: usize,
    /// `accepted / reviewed`; absent with no reviewed attempt.
    pub acceptance_rate: Option<f64>,
    /// Distinct tasks with an accepted attempt by this worker and model.
    pub tasks_accepted: usize,
    pub attempt_totals: UsageTotals,
    /// Reviews of this worker's attempts.
    pub review_totals: UsageTotals,
    /// Of `attempts`, those with a recorded cost. With fewer than `attempts`,
    /// `cost_per_accepted_task_usd` omits the uncosted attempts.
    pub attempts_with_cost: usize,
    /// (attempt cost + review cost) / `tasks_accepted`, over every attempt by
    /// this worker and model, accepted or not. Absent with no accepted task or
    /// when no attempt in the group has a recorded cost.
    pub cost_per_accepted_task_usd: Option<f64>,
}

/// A project's reviews with one `prompt_template`: how many, their
/// verdicts and their usage. Review tiers record `cs:review/t1` and
/// `cs:review/t2` (AB-149), so this compares cost and outcome by tier.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TemplateUsage {
    /// Absent for reviews recorded without one.
    pub prompt_template: Option<String>,
    pub reviews: usize,
    pub accepted: usize,
    pub rejected: usize,
    pub totals: UsageTotals,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ProjectUsage {
    pub project: String,
    pub workers: Vec<WorkerUsage>,
    /// Every review of the project's attempts, by `prompt_template`,
    /// ordered by template with reviews that have none first.
    pub review_templates: Vec<TemplateUsage>,
    /// Lead-session usage, reported for the project as a whole.
    pub lead: LeadTotals,
    pub note: &'static str,
}

/// One UTC day of a project's usage.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct DayUsage {
    /// `YYYY-MM-DD`, UTC.
    pub day: String,
    /// Attempts recorded that day.
    pub attempts: UsageTotals,
    /// Reviews recorded that day.
    pub reviews: UsageTotals,
    /// Lead windows whose last message was that day. Windows recorded by
    /// autobahn-client hold one day's messages each, so this splits a
    /// session that ran for days by message time.
    pub lead: UsageTotals,
    pub total: UsageTotals,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct UsageByDay {
    pub project: String,
    /// Days with any usage, oldest first.
    pub days: Vec<DayUsage>,
    pub note: &'static str,
}

/// What a period's usage is grouped by: who did the work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum SpendKind {
    /// A worker attempt.
    Attempt,
    /// A review of an attempt.
    Review,
    /// A lead-session window.
    Lead,
}

/// One kind, worker and model's usage in a period. A review or a lead
/// window has no worker.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ModelSpend {
    pub kind: SpendKind,
    pub worker: Option<String>,
    pub model: Option<String>,
    pub totals: UsageTotals,
}

/// One task's usage in a period: its attempts, the reviews of them, and the
/// lead windows attributed to it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TaskSpend {
    pub task: String,
    pub title: String,
    pub attempts: UsageTotals,
    pub reviews: UsageTotals,
    pub lead: UsageTotals,
    pub total: UsageTotals,
}

/// A project's usage from a UTC day on: the same records as
/// [`Service::usage_by_day`], counted on the same days, grouped by kind, by
/// worker and model, and by task.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PeriodUsage {
    pub project: String,
    /// First day counted, `YYYY-MM-DD` (UTC); absent for all time.
    pub from: Option<String>,
    pub attempts: UsageTotals,
    pub reviews: UsageTotals,
    /// Lead windows; `attributed` and `unattributed` split `totals` as in
    /// [`ProjectUsage::lead`].
    pub lead: LeadTotals,
    pub total: UsageTotals,
    /// Ordered by kind, worker, then model.
    pub by_model: Vec<ModelSpend>,
    /// Every task with a record in the period, most notional cost first,
    /// then most tokens, then by reference.
    pub tasks: Vec<TaskSpend>,
    pub note: &'static str,
}

#[derive(Clone, sqlx::FromRow)]
struct UsageCols {
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
    turns: Option<i64>,
    api_ms: Option<i64>,
    cost_usd: Option<f64>,
}

impl UsageCols {
    fn usage(self) -> Option<Usage> {
        let u = Usage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
            turns: self.turns,
            api_ms: self.api_ms,
            cost_usd: self.cost_usd,
        };
        (u != Usage::default()).then_some(u)
    }
}

const USAGE_COLS: &str =
    "input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, turns, api_ms, cost_usd";

#[derive(sqlx::FromRow)]
struct AttemptRow {
    id: String,
    task_id: String,
    worker: Option<String>,
    model: Option<String>,
    outcome: String,
    #[sqlx(flatten)]
    usage: UsageCols,
}

#[derive(sqlx::FromRow)]
struct LeadRow {
    session_id: String,
    model: Option<String>,
    started_at: i64,
    ended_at: i64,
    #[sqlx(flatten)]
    usage: UsageCols,
}

/// One lease interval of a task, in Unix ms (see the module docs).
#[derive(Debug, PartialEq)]
struct Span {
    task_id: String,
    start: i64,
    end: i64,
}

/// One event that opens or ends a lease, or a task's current lease.
#[derive(sqlx::FromRow)]
struct LeaseEvent {
    task_id: String,
    at: i64,
    /// `true` for `task_claimed`, `false` for an event that ends the lease.
    opens: bool,
}

/// The lease intervals of `events` (ordered by task, then time). An
/// interval still open after a task's last event ends at that task's entry
/// in `open_until`: its `lease_expires_at`, else its `updated_at`.
fn lease_spans(events: Vec<LeaseEvent>, open_until: &HashMap<String, i64>) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut open: Option<(String, i64)> = None;
    let close = |open: &mut Option<(String, i64)>, spans: &mut Vec<Span>| {
        if let Some((task_id, start)) = open.take() {
            let end = open_until
                .get(&task_id)
                .copied()
                .unwrap_or(start)
                .max(start);
            spans.push(Span {
                task_id,
                start,
                end,
            });
        }
    };
    for e in events {
        if open.as_ref().is_some_and(|(t, _)| *t != e.task_id) {
            close(&mut open, &mut spans);
        }
        match (&open, e.opens) {
            // A claim while a lease is open (a reclaim after an expiry the
            // sweep has not recorded yet) continues the interval.
            (Some(_), true) => {}
            (None, true) => open = Some((e.task_id, e.at)),
            (Some((_, start)), false) => {
                let start = *start;
                open = None;
                spans.push(Span {
                    task_id: e.task_id,
                    start,
                    end: e.at.max(start),
                });
            }
            (None, false) => {}
        }
    }
    close(&mut open, &mut spans);
    spans
}

/// The task a window `[start, end]` is attributed to: the only task with a
/// span that overlaps it, else `None`.
fn attributed(spans: &[Span], start: i64, end: i64) -> Option<&str> {
    let mut hit = spans
        .iter()
        .filter(|s| s.start <= end && start <= s.end)
        .map(|s| s.task_id.as_str());
    let first = hit.next()?;
    hit.all(|t| t == first).then_some(first)
}

/// `YYYY-MM-DD` of the UTC day `day` days after the epoch.
pub(super) fn day_string(day: i64) -> String {
    chrono::DateTime::from_timestamp_millis(day.saturating_mul(DAY_MS))
        .map(|t| t.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// Days since the epoch of a `YYYY-MM-DD` date.
pub(super) fn parse_day(s: &str) -> Result<i64> {
    let d = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map_err(|_| Error::Invalid(format!("not a YYYY-MM-DD date: {s:?}")))?;
    Ok(d.and_hms_opt(0, 0, 0)
        .expect("midnight exists")
        .and_utc()
        .timestamp_millis()
        .div_euclid(DAY_MS))
}

fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_LEAD_ID
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(sqlx::FromRow)]
struct ReviewRow {
    id: String,
    attempt_id: String,
    model: Option<String>,
    verdict: String,
    prompt_template: Option<String>,
    #[sqlx(flatten)]
    usage: UsageCols,
}

impl Service {
    /// One attempt's usage and per-turn summary; `turns` adds every turn.
    pub async fn attempt_usage(
        &self,
        actor: &Actor,
        attempt: &str,
        turns: bool,
    ) -> Result<AttemptUsage> {
        let reference: Option<String> = sqlx::query_scalar(
            "SELECT p.key || '-' || t.number FROM attempts a JOIN tasks t ON t.id = a.task_id \
             JOIN projects p ON p.id = t.project_id WHERE a.id = ?",
        )
        .bind(attempt)
        .fetch_optional(&self.pool)
        .await?;
        let not_found = || Error::NotFound(format!("attempt {attempt}"));
        let reference = reference.ok_or_else(not_found)?;
        // Visibility is the task's: an attempt the actor cannot see is not
        // found, not forbidden.
        let task = self
            .resolve_task(actor, &reference)
            .await
            .map_err(|_| not_found())?;
        let row: AttemptRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT id, task_id, worker, model, outcome, {USAGE_COLS} FROM attempts WHERE id = ?"
        )))
        .bind(attempt)
        .fetch_one(&self.pool)
        .await?;
        let stored: Option<String> =
            sqlx::query_scalar("SELECT breakdown FROM attempt_turns WHERE attempt_id = ?")
                .bind(attempt)
                .fetch_optional(&self.pool)
                .await?;
        let breakdown: Option<Breakdown> = stored.and_then(|s| serde_json::from_str(&s).ok());
        Ok(AttemptUsage {
            attempt: row.id,
            task: task.reference,
            worker: row.worker,
            model: row.model,
            usage: row.usage.usage(),
            summary: breakdown.as_ref().map(|b| summarize(b, TOP_ADDERS)),
            turns: if turns {
                breakdown.map(|b| b.turns)
            } else {
                None
            },
            note: COST_NOTE,
        })
    }

    /// A task's usage: every attempt and every review, summed.
    pub async fn task_usage(&self, actor: &Actor, reference: &str) -> Result<TaskUsage> {
        let task = self.resolve_task(actor, reference).await?;
        let attempts: Vec<AttemptRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT id, task_id, worker, model, outcome, {USAGE_COLS} FROM attempts \
             WHERE task_id = ? ORDER BY created_at ASC, id ASC"
        )))
        .bind(&task.id)
        .fetch_all(&self.pool)
        .await?;
        let reviews: Vec<ReviewRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT r.id, r.attempt_id, r.model, r.verdict, r.prompt_template, {} FROM reviews r \
             JOIN attempts a ON a.id = r.attempt_id WHERE a.task_id = ? \
             ORDER BY r.created_at ASC, r.id ASC",
            prefixed("r")
        )))
        .bind(&task.id)
        .fetch_all(&self.pool)
        .await?;
        let mut attempt_totals = UsageTotals::default();
        let attempts: Vec<AttemptLine> = attempts
            .into_iter()
            .map(|a| {
                let usage = a.usage.usage();
                attempt_totals.add(usage.as_ref());
                AttemptLine {
                    id: a.id,
                    worker: a.worker,
                    model: a.model,
                    outcome: a.outcome,
                    usage,
                }
            })
            .collect();
        let mut review_totals = UsageTotals::default();
        let reviews: Vec<ReviewLine> = reviews
            .into_iter()
            .map(|r| {
                let usage = r.usage.usage();
                review_totals.add(usage.as_ref());
                ReviewLine {
                    id: r.id,
                    attempt: r.attempt_id,
                    model: r.model,
                    verdict: r.verdict,
                    prompt_template: r.prompt_template,
                    usage,
                }
            })
            .collect();
        let project_id: String = sqlx::query_scalar("SELECT project_id FROM tasks WHERE id = ?")
            .bind(&task.id)
            .fetch_one(&self.pool)
            .await?;
        let spans = self.task_spans(&project_id).await?;
        let mut lead_totals = UsageTotals::default();
        let mut lead_windows = Vec::new();
        for r in self.lead_rows(&project_id).await? {
            if attributed(&spans, r.started_at, r.ended_at) != Some(task.id.as_str()) {
                continue;
            }
            let usage = r.usage.usage();
            lead_totals.add(usage.as_ref());
            lead_windows.push(LeadWindowLine {
                session_id: r.session_id,
                model: r.model,
                started_at: r.started_at,
                ended_at: r.ended_at,
                usage,
            });
        }
        let mut total = attempt_totals.clone();
        total.merge(&review_totals);
        total.merge(&lead_totals);
        Ok(TaskUsage {
            task: task.reference,
            rounds: attempts.len(),
            accepted: reviews.iter().any(|r| r.verdict == "accept"),
            attempts,
            reviews,
            attempt_totals,
            review_totals,
            lead_windows,
            lead_totals,
            total,
            note: COST_NOTE,
        })
    }

    /// A project's usage by worker and model.
    pub async fn project_usage(&self, actor: &Actor, project: &str) -> Result<ProjectUsage> {
        let p = self.resolve_project(actor, project).await?;
        let attempts: Vec<AttemptRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT a.id, a.task_id, a.worker, a.model, a.outcome, {} FROM attempts a \
             JOIN tasks t ON t.id = a.task_id WHERE t.project_id = ? \
             ORDER BY a.created_at ASC, a.id ASC",
            prefixed("a")
        )))
        .bind(&p.id)
        .fetch_all(&self.pool)
        .await?;
        let reviews: Vec<ReviewRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT r.id, r.attempt_id, r.model, r.verdict, r.prompt_template, {} FROM reviews r \
             JOIN attempts a ON a.id = r.attempt_id JOIN tasks t ON t.id = a.task_id \
             WHERE t.project_id = ?",
            prefixed("r")
        )))
        .bind(&p.id)
        .fetch_all(&self.pool)
        .await?;
        let mut templates: BTreeMap<Option<String>, TemplateUsage> = BTreeMap::new();
        for r in &reviews {
            let t = templates
                .entry(r.prompt_template.clone())
                .or_insert_with(|| TemplateUsage {
                    prompt_template: r.prompt_template.clone(),
                    reviews: 0,
                    accepted: 0,
                    rejected: 0,
                    totals: UsageTotals::default(),
                });
            t.reviews += 1;
            match r.verdict.as_str() {
                "accept" => t.accepted += 1,
                "reject" => t.rejected += 1,
                _ => {}
            }
            t.totals.add(r.usage.clone().usage().as_ref());
        }
        let mut by_attempt: HashMap<String, Vec<ReviewRow>> = HashMap::new();
        for r in reviews {
            by_attempt.entry(r.attempt_id.clone()).or_default().push(r);
        }
        type Key = (Option<String>, Option<String>);
        let mut groups: std::collections::BTreeMap<
            Key,
            (WorkerUsage, std::collections::HashSet<String>),
        > = std::collections::BTreeMap::new();
        for a in attempts {
            let key = (a.worker.clone(), a.model.clone());
            let (w, tasks) = groups.entry(key).or_insert_with(|| {
                (
                    WorkerUsage {
                        worker: a.worker.clone(),
                        model: a.model.clone(),
                        attempts: 0,
                        reviewed: 0,
                        accepted: 0,
                        acceptance_rate: None,
                        tasks_accepted: 0,
                        attempt_totals: UsageTotals::default(),
                        review_totals: UsageTotals::default(),
                        attempts_with_cost: 0,
                        cost_per_accepted_task_usd: None,
                    },
                    Default::default(),
                )
            });
            w.attempts += 1;
            w.attempt_totals.add(a.usage.usage().as_ref());
            let rs = by_attempt.remove(&a.id).unwrap_or_default();
            if !rs.is_empty() {
                w.reviewed += 1;
            }
            if rs.iter().any(|r| r.verdict == "accept") {
                w.accepted += 1;
                tasks.insert(a.task_id.clone());
            }
            for r in rs {
                w.review_totals.add(r.usage.usage().as_ref());
            }
        }
        let workers = groups
            .into_values()
            .map(|(mut w, tasks)| {
                w.tasks_accepted = tasks.len();
                w.acceptance_rate =
                    (w.reviewed > 0).then_some(w.accepted as f64 / w.reviewed as f64);
                w.attempts_with_cost = w.attempt_totals.with_cost;
                w.cost_per_accepted_task_usd = (w.tasks_accepted > 0 && w.attempts_with_cost > 0)
                    .then(|| {
                        (w.attempt_totals.cost_usd.unwrap_or(0.0)
                            + w.review_totals.cost_usd.unwrap_or(0.0))
                            / w.tasks_accepted as f64
                    });
                w
            })
            .collect();
        let spans = self.task_spans(&p.id).await?;
        let mut lead = LeadTotals::default();
        let mut sessions = std::collections::HashSet::new();
        for r in self.lead_rows(&p.id).await? {
            let usage = r.usage.usage();
            lead.totals.add(usage.as_ref());
            if attributed(&spans, r.started_at, r.ended_at).is_some() {
                lead.attributed.add(usage.as_ref());
            } else {
                lead.unattributed.add(usage.as_ref());
            }
            sessions.insert(r.session_id);
        }
        lead.sessions = sessions.len();
        Ok(ProjectUsage {
            project: p.key,
            workers,
            review_templates: templates.into_values().collect(),
            lead,
            note: COST_NOTE,
        })
    }

    /// A project's usage per UTC day across attempts, reviews and lead
    /// windows, for days `from..=to` (`YYYY-MM-DD`; either may be omitted).
    /// An attempt or review counts on the day it was recorded, a lead window
    /// on the day of its last message.
    pub async fn usage_by_day(
        &self,
        actor: &Actor,
        project: &str,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<UsageByDay> {
        let p = self.resolve_project(actor, project).await?;
        let from = from.map(parse_day).transpose()?.unwrap_or(i64::MIN);
        let to = to.map(parse_day).transpose()?.unwrap_or(i64::MAX);
        #[derive(sqlx::FromRow)]
        struct Dated {
            at: i64,
            #[sqlx(flatten)]
            usage: UsageCols,
        }
        let attempts: Vec<Dated> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT a.created_at AS at, {} FROM attempts a JOIN tasks t ON t.id = a.task_id \
             WHERE t.project_id = ?",
            prefixed("a")
        )))
        .bind(&p.id)
        .fetch_all(&self.pool)
        .await?;
        let reviews: Vec<Dated> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT r.created_at AS at, {} FROM reviews r JOIN attempts a ON a.id = r.attempt_id \
             JOIN tasks t ON t.id = a.task_id WHERE t.project_id = ?",
            prefixed("r")
        )))
        .bind(&p.id)
        .fetch_all(&self.pool)
        .await?;
        let lead: Vec<Dated> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT ended_at AS at, {USAGE_COLS} FROM lead_usage WHERE project_id = ?"
        )))
        .bind(&p.id)
        .fetch_all(&self.pool)
        .await?;
        #[derive(Default)]
        struct Day {
            attempts: UsageTotals,
            reviews: UsageTotals,
            lead: UsageTotals,
        }
        let mut days: BTreeMap<i64, Day> = BTreeMap::new();
        type Field = fn(&mut Day) -> &mut UsageTotals;
        let sources: [(Vec<Dated>, Field); 3] = [
            (attempts, |d| &mut d.attempts),
            (reviews, |d| &mut d.reviews),
            (lead, |d| &mut d.lead),
        ];
        for (rows, field) in sources {
            for r in rows {
                let day = r.at.div_euclid(DAY_MS);
                if day < from || day > to {
                    continue;
                }
                field(days.entry(day).or_default()).add(r.usage.usage().as_ref());
            }
        }
        let days = days
            .into_iter()
            .map(|(day, d)| {
                let mut total = d.attempts.clone();
                total.merge(&d.reviews);
                total.merge(&d.lead);
                DayUsage {
                    day: day_string(day),
                    attempts: d.attempts,
                    reviews: d.reviews,
                    lead: d.lead,
                    total,
                }
            })
            .collect();
        Ok(UsageByDay {
            project: p.key,
            days,
            note: COST_NOTE,
        })
    }

    /// A project's usage from UTC day `from` (`YYYY-MM-DD`) on, or over all
    /// time with `None`. An attempt or review counts when it was recorded, a
    /// lead window when its last message was, as in [`Self::usage_by_day`];
    /// lead windows are attributed to tasks as in [`Self::project_usage`].
    pub async fn usage_in_period(
        &self,
        actor: &Actor,
        project: &str,
        from: Option<&str>,
    ) -> Result<PeriodUsage> {
        let p = self.resolve_project(actor, project).await?;
        let from_day = from.map(parse_day).transpose()?;
        let since = from_day.map_or(i64::MIN, |d| d.saturating_mul(DAY_MS));
        #[derive(sqlx::FromRow)]
        struct Row {
            task_id: String,
            worker: Option<String>,
            model: Option<String>,
            #[sqlx(flatten)]
            usage: UsageCols,
        }
        let attempts: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT a.task_id, a.worker, a.model, {} FROM attempts a \
             JOIN tasks t ON t.id = a.task_id WHERE t.project_id = ? AND a.created_at >= ?",
            prefixed("a")
        )))
        .bind(&p.id)
        .bind(since)
        .fetch_all(&self.pool)
        .await?;
        let reviews: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT a.task_id, NULL AS worker, r.model, {} FROM reviews r \
             JOIN attempts a ON a.id = r.attempt_id JOIN tasks t ON t.id = a.task_id \
             WHERE t.project_id = ? AND r.created_at >= ?",
            prefixed("r")
        )))
        .bind(&p.id)
        .bind(since)
        .fetch_all(&self.pool)
        .await?;
        let names: HashMap<String, (String, String)> =
            sqlx::query_as::<_, (String, String, String)>(
                "SELECT t.id, p.key || '-' || t.number, t.title FROM tasks t \
             JOIN projects p ON p.id = t.project_id WHERE t.project_id = ?",
            )
            .bind(&p.id)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|(id, reference, title)| (id, (reference, title)))
            .collect();

        let mut out = PeriodUsage {
            project: p.key.clone(),
            from: from_day.map(day_string),
            attempts: UsageTotals::default(),
            reviews: UsageTotals::default(),
            lead: LeadTotals::default(),
            total: UsageTotals::default(),
            by_model: Vec::new(),
            tasks: Vec::new(),
            note: COST_NOTE,
        };
        type ModelKey = (SpendKind, Option<String>, Option<String>);
        let mut models: BTreeMap<ModelKey, UsageTotals> = BTreeMap::new();
        #[derive(Default)]
        struct PerTask {
            attempts: UsageTotals,
            reviews: UsageTotals,
            lead: UsageTotals,
        }
        let mut tasks: HashMap<String, PerTask> = HashMap::new();
        for (kind, rows) in [(SpendKind::Attempt, attempts), (SpendKind::Review, reviews)] {
            for r in rows {
                let usage = r.usage.usage();
                let t = tasks.entry(r.task_id).or_default();
                let (kind_total, task_total) = match kind {
                    SpendKind::Attempt => (&mut out.attempts, &mut t.attempts),
                    _ => (&mut out.reviews, &mut t.reviews),
                };
                kind_total.add(usage.as_ref());
                task_total.add(usage.as_ref());
                models
                    .entry((kind, r.worker, r.model))
                    .or_default()
                    .add(usage.as_ref());
            }
        }
        let spans = self.task_spans(&p.id).await?;
        let mut sessions = std::collections::HashSet::new();
        for r in self.lead_rows(&p.id).await? {
            if r.ended_at < since {
                continue;
            }
            let usage = r.usage.usage();
            out.lead.totals.add(usage.as_ref());
            match attributed(&spans, r.started_at, r.ended_at) {
                Some(task_id) => {
                    out.lead.attributed.add(usage.as_ref());
                    tasks
                        .entry(task_id.to_string())
                        .or_default()
                        .lead
                        .add(usage.as_ref());
                }
                None => out.lead.unattributed.add(usage.as_ref()),
            }
            models
                .entry((SpendKind::Lead, None, r.model))
                .or_default()
                .add(usage.as_ref());
            sessions.insert(r.session_id);
        }
        out.lead.sessions = sessions.len();
        out.total = out.attempts.clone();
        out.total.merge(&out.reviews);
        out.total.merge(&out.lead.totals);
        out.by_model = models
            .into_iter()
            .map(|((kind, worker, model), totals)| ModelSpend {
                kind,
                worker,
                model,
                totals,
            })
            .collect();
        out.tasks = tasks
            .into_iter()
            .map(|(id, t)| {
                let (task, title) = names
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| (id, String::new()));
                let mut total = t.attempts.clone();
                total.merge(&t.reviews);
                total.merge(&t.lead);
                TaskSpend {
                    task,
                    title,
                    attempts: t.attempts,
                    reviews: t.reviews,
                    lead: t.lead,
                    total,
                }
            })
            .collect();
        out.tasks.sort_by(|a, b| {
            cmp_cost_desc(a.total.cost_usd, b.total.cost_usd)
                .then(b.total.tokens().cmp(&a.total.tokens()))
                .then_with(|| a.task.cmp(&b.task))
        });
        Ok(out)
    }

    /// Where lead session `session_id`'s recorded usage ends: its own
    /// transcript's, or subagent `agent_id`'s.
    pub async fn lead_usage_mark(
        &self,
        actor: &Actor,
        project: &str,
        session_id: &str,
        agent_id: Option<&str>,
    ) -> Result<LeadMark> {
        self.resolve_project(actor, project).await?;
        check_stream_ids(session_id, agent_id)?;
        let mut conn = self.pool.acquire().await?;
        let (mark, review_mark) = stream_mark(&mut conn, actor, session_id, agent_id).await?;
        Ok(LeadMark {
            session_id: session_id.to_string(),
            agent_id: agent_id.map(str::to_string),
            mark,
            review_mark,
        })
    }

    /// Store a lead session's windows for `project`. A window that ends at
    /// or before the session's mark was recorded by an earlier call and is
    /// skipped, so sending the same windows again stores nothing. A window
    /// that starts at or before the mark and ends after it is refused, with
    /// nothing stored: it would count messages already counted.
    pub async fn record_lead_usage(
        &self,
        actor: &Actor,
        project: &str,
        new: &NewLeadUsage,
    ) -> Result<RecordedLeadUsage> {
        let p = self.resolve_project(actor, project).await?;
        super::projects::refuse_held_project_write(actor, "record_lead_usage")?;
        let session = new.session_id.as_str();
        let agent = new.agent_id.as_deref();
        check_stream_ids(session, agent)?;
        if new.windows.len() > MAX_LEAD_WINDOWS {
            return Err(Error::Invalid(format!(
                "at most {MAX_LEAD_WINDOWS} windows per call"
            )));
        }
        let now = self.clock.now();
        for w in &new.windows {
            if w.started_at <= 0 || w.ended_at < w.started_at {
                return Err(Error::Invalid(format!(
                    "a window needs 0 < started_at <= ended_at: {} {}",
                    w.started_at, w.ended_at
                )));
            }
            // The session's mark is its latest ended_at, and a window at or
            // before it is skipped, so a window in the future would make the
            // session unrecordable until then.
            if w.ended_at > now + MAX_LEAD_SKEW_MS {
                return Err(Error::Invalid(format!(
                    "a window ends at {}, more than an hour after the server's time {now}",
                    w.ended_at
                )));
            }
            if w.model.as_ref().is_some_and(|m| m.len() > MAX_LEAD_ID) {
                return Err(Error::Invalid(format!("model is over {MAX_LEAD_ID} bytes")));
            }
        }
        let mut tx = self.write_tx().await?;
        super::projects::refuse_merged(&mut tx, &p.id).await?;
        let (mark, _) = stream_mark(&mut tx, actor, session, agent).await?;
        let mut recorded = 0;
        let mut skipped = 0;
        let mut new_mark = mark;
        for w in &new.windows {
            if let Some(m) = mark {
                if w.ended_at <= m {
                    skipped += 1;
                    continue;
                }
                if w.started_at <= m {
                    return Err(Error::Invalid(format!(
                        "a window ({}..{}) overlaps {}'s recorded usage, \
                         which ends at {m}; {}",
                        w.started_at,
                        w.ended_at,
                        stream_name(session, agent),
                        autobahn_types::lead::MARK_STRADDLE
                    )));
                }
            }
            let u = w.usage.clone().bounded().unwrap_or_default();
            let r = sqlx::query(
                "INSERT INTO lead_usage (id, project_id, actor_id, session_id, agent_id, model, \
                 started_at, ended_at, recorded_at, input_tokens, output_tokens, \
                 cache_read_tokens, cache_write_tokens, turns, api_ms, cost_usd) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(super::new_id())
            .bind(&p.id)
            .bind(&actor.id)
            .bind(session)
            .bind(agent)
            .bind(&w.model)
            .bind(w.started_at)
            .bind(w.ended_at)
            .bind(now)
            .bind(u.input_tokens)
            .bind(u.output_tokens)
            .bind(u.cache_read_tokens)
            .bind(u.cache_write_tokens)
            .bind(u.turns)
            .bind(u.api_ms)
            .bind(u.cost_usd)
            .execute(&mut *tx)
            .await;
            match r {
                Ok(_) => {}
                Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
                    return Err(Error::Invalid(format!(
                        "two windows of {} start at {} with the same model",
                        stream_name(session, agent),
                        w.started_at
                    )));
                }
                Err(e) => return Err(e.into()),
            }
            recorded += 1;
            new_mark = Some(new_mark.map_or(w.ended_at, |m| m.max(w.ended_at)));
        }
        // A session that records its usage is alive: renew its lead lease.
        let renewed = super::leads::renew_for_usage(&mut tx, &p.id, actor, session, now).await?;
        tx.commit().await?;
        Ok(RecordedLeadUsage {
            project: p.key,
            session_id: session.to_string(),
            agent_id: agent.map(str::to_string),
            recorded,
            skipped,
            mark: new_mark,
            lease_renewed: renewed > 0,
        })
    }

    /// Every lead window of a project.
    async fn lead_rows(&self, project_id: &str) -> Result<Vec<LeadRow>> {
        Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT session_id, model, started_at, ended_at, {USAGE_COLS} FROM lead_usage \
             WHERE project_id = ? ORDER BY started_at ASC, id ASC"
        )))
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?)
    }

    /// The lease intervals of every task of a project (see the module docs).
    async fn task_spans(&self, project_id: &str) -> Result<Vec<Span>> {
        let events: Vec<LeaseEvent> = sqlx::query_as(
            "SELECT e.task_id, e.at, e.kind = 'task_claimed' AS opens FROM events e \
             JOIN tasks t ON t.id = e.task_id WHERE t.project_id = ? AND (e.kind IN \
             ('task_claimed', 'task_released', 'task_completed', 'lease_expired', 'lease_broken') \
             OR (e.kind = 'task_updated' AND (json_extract(e.data, '$.state') IS NOT NULL \
             OR json_extract(e.data, '$.reproposed') IS NOT NULL))) \
             ORDER BY e.task_id, e.at, e.id",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        let open_until: Vec<(String, i64)> = sqlx::query_as(
            "SELECT id, COALESCE(lease_expires_at, updated_at) FROM tasks WHERE project_id = ?",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(lease_spans(events, &open_until.into_iter().collect()))
    }
}

/// Refuse ids that could not have come from a transcript's file name.
pub(super) fn check_stream_ids(session_id: &str, agent_id: Option<&str>) -> Result<()> {
    if !valid_session_id(session_id) {
        return Err(Error::Invalid(format!(
            "session_id must be 1-{MAX_LEAD_ID} letters, digits, '-' or '_'"
        )));
    }
    if agent_id.is_some_and(|a| !valid_session_id(a)) {
        return Err(Error::Invalid(format!(
            "agent_id must be 1-{MAX_LEAD_ID} letters, digits, '-' or '_'"
        )));
    }
    Ok(())
}

fn stream_name(session: &str, agent: Option<&str>) -> String {
    match agent {
        None => format!("session {session}"),
        Some(a) => format!("agent {a} of session {session}"),
    }
}

/// Where a transcript's recorded usage ends: the session's own (`agent_id`
/// `None`) or one subagent's. Returns the mark (the latest `ended_at` of its
/// lead windows in any project and, for a subagent, of its reviews' usage
/// windows) and, for a subagent, the review mark (its reviews' latest
/// `usage_ended_at`). Refused if the session's windows were recorded by
/// another user.
pub(super) async fn stream_mark(
    conn: &mut sqlx::SqliteConnection,
    actor: &Actor,
    session_id: &str,
    agent_id: Option<&str>,
) -> Result<(Option<i64>, Option<i64>)> {
    session_owner(conn, actor, session_id).await?;
    let Some(agent) = agent_id else {
        let mark = sqlx::query_scalar(
            "SELECT MAX(ended_at) FROM lead_usage WHERE session_id = ? AND agent_id IS NULL",
        )
        .bind(session_id)
        .fetch_one(&mut *conn)
        .await?;
        return Ok((mark, None));
    };
    let lead: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(ended_at) FROM lead_usage WHERE session_id = ? AND agent_id = ?",
    )
    .bind(session_id)
    .bind(agent)
    .fetch_one(&mut *conn)
    .await?;
    let review: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(usage_ended_at) FROM reviews WHERE usage_session_id = ? \
         AND usage_agent_id = ?",
    )
    .bind(session_id)
    .bind(agent)
    .fetch_one(&mut *conn)
    .await?;
    Ok((lead.max(review), review))
}

/// Refuse `actor` if session `session_id`'s lead usage was recorded by
/// another user.
async fn session_owner(
    conn: &mut sqlx::SqliteConnection,
    actor: &Actor,
    session_id: &str,
) -> Result<()> {
    let other: Option<String> = sqlx::query_scalar(
        "SELECT a.user_id FROM lead_usage l JOIN actors a ON a.id = l.actor_id \
         WHERE l.session_id = ? AND a.user_id != ? LIMIT 1",
    )
    .bind(session_id)
    .bind(&actor.user_id)
    .fetch_optional(&mut *conn)
    .await?;
    if other.is_some() {
        return Err(Error::Forbidden(format!(
            "session {session_id}'s lead usage was recorded by another user"
        )));
    }
    Ok(())
}

/// [`USAGE_COLS`] with each column qualified by `table`.
fn prefixed(table: &str) -> String {
    USAGE_COLS
        .split(", ")
        .map(|c| format!("{table}.{c}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::Clock;
    use crate::model::{AgentInfo, NewAttempt, TaskState};
    use crate::service::{ClaimOptions, NewTask};

    fn job_agent(job: &str) -> AgentInfo {
        AgentInfo {
            agent: "pi".into(),
            model: None,
            session_id: Some(job.into()),
            machine: None,
        }
    }

    /// A claim over a broken lease starts a new interval: `lease_broken`
    /// ends the dead job's (AB-3995), as `lease_expired` would have.
    #[tokio::test]
    async fn a_broken_lease_ends_its_interval() {
        const JOB_1: &str = "6b000001-11-1-aaaaaaaa";
        const JOB_2: &str = "6b000002-22-1-bbbbbbbb";
        let clock = Clock::manual(1_800_000_000_000);
        let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
            .await
            .unwrap();
        let alice = svc.create_user("alice", "Alice", false).await.unwrap();
        let bob = svc.create_user("bob", "Bob", false).await.unwrap();
        svc.create_customer(None, "acme", "Acme").await.unwrap();
        svc.add_member("acme", "alice").await.unwrap();
        svc.add_member("acme", "bob").await.unwrap();
        svc.create_project(&alice, "acme", "web", "Website", "", None)
            .await
            .unwrap();
        let t = svc
            .create_task(
                &alice,
                NewTask {
                    project: "WEB".into(),
                    title: "t".into(),
                    state: Some(TaskState::Ready),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let r = t.reference.clone();
        let start = clock.now();
        svc.claim_task(&alice, &r, None, Some(&job_agent(JOB_1)))
            .await
            .unwrap();
        clock.advance(10 * 60_000);
        let attempt: NewAttempt = serde_json::from_value(serde_json::json!({
            "task": r,
            "agent": job_agent(JOB_1),
            "outcome": "failed",
            "base_commit": "93d4dfc",
            "prompt": "p",
            "job_id": JOB_1,
        }))
        .unwrap();
        svc.record_attempt(&alice, &attempt).await.unwrap();
        clock.advance(10 * 60_000);
        let broke = clock.now();
        let agent = job_agent(JOB_2);
        svc.claim_task_with(
            &bob,
            &r,
            &ClaimOptions {
                agent: Some(&agent),
                over_failed_job: Some(JOB_1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        clock.advance(10 * 60_000);
        let released = clock.now();
        svc.release_task_job(&bob, &r, None, None, None, false, Some(JOB_2), None)
            .await
            .unwrap();
        let spans = svc.task_spans(&t.project_id).await.unwrap();
        assert_eq!(
            spans,
            [
                Span {
                    task_id: t.id.clone(),
                    start,
                    end: broke,
                },
                Span {
                    task_id: t.id.clone(),
                    start: broke,
                    end: released,
                },
            ]
        );
    }
}
