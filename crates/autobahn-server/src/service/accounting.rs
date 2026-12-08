//! Token accounting read back out: one attempt's per-turn breakdown, one
//! task's usage across its attempts and reviews, and a project's usage by
//! worker and model.
//!
//! Every cost here is notional: the agent's own figure at list prices, not a
//! charge for subscription use. Lead sessions are not counted (AB-146 left
//! them to a follow-up), so a task's total covers attempts and reviews only.

use schemars::JsonSchema;
use serde::Serialize;

use super::Service;
use crate::error::{Error, Result};
use crate::model::Actor;
use crate::usage::Usage;
use autobahn_types::turns::{Breakdown, Summary, Turn, summarize};

/// Tool calls listed in [`AttemptUsage::summary`]'s `top_context_adders`.
const TOP_ADDERS: usize = 10;

/// Stated on every rollup so a reader does not take the cost as a charge.
pub const COST_NOTE: &str = "cost_usd is notional (the agent's figure at list prices), not a \
    charge for subscription use. Lead-session usage is not included.";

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
/// `records` only.
#[derive(Debug, Clone, Default, PartialEq, Serialize, JsonSchema)]
pub struct UsageTotals {
    pub records: usize,
    pub with_usage: usize,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub turns: i64,
    pub cost_usd: f64,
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
        self.cost_usd += u.cost_usd.unwrap_or(0.0);
    }

    fn merge(&mut self, o: &UsageTotals) {
        self.records += o.records;
        self.with_usage += o.with_usage;
        self.input_tokens = self.input_tokens.saturating_add(o.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(o.output_tokens);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(o.cache_read_tokens);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(o.cache_write_tokens);
        self.turns = self.turns.saturating_add(o.turns);
        self.cost_usd += o.cost_usd;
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
    /// Attempts and reviews together.
    pub total: UsageTotals,
    pub note: &'static str,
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
    /// (attempt cost + review cost) / `tasks_accepted`, over every attempt by
    /// this worker and model, accepted or not. Absent with no accepted task.
    pub cost_per_accepted_task_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ProjectUsage {
    pub project: String,
    pub workers: Vec<WorkerUsage>,
    pub note: &'static str,
}

#[derive(sqlx::FromRow)]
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
struct ReviewRow {
    id: String,
    attempt_id: String,
    model: Option<String>,
    verdict: String,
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
            "SELECT r.id, r.attempt_id, r.model, r.verdict, {} FROM reviews r \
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
                    usage,
                }
            })
            .collect();
        let mut total = attempt_totals.clone();
        total.merge(&review_totals);
        Ok(TaskUsage {
            task: task.reference,
            rounds: attempts.len(),
            accepted: reviews.iter().any(|r| r.verdict == "accept"),
            attempts,
            reviews,
            attempt_totals,
            review_totals,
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
            "SELECT r.id, r.attempt_id, r.model, r.verdict, {} FROM reviews r \
             JOIN attempts a ON a.id = r.attempt_id JOIN tasks t ON t.id = a.task_id \
             WHERE t.project_id = ?",
            prefixed("r")
        )))
        .bind(&p.id)
        .fetch_all(&self.pool)
        .await?;
        let mut by_attempt: std::collections::HashMap<String, Vec<ReviewRow>> =
            std::collections::HashMap::new();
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
                w.acceptance_rate = (w.reviewed > 0).then(|| w.accepted as f64 / w.reviewed as f64);
                w.cost_per_accepted_task_usd = (w.tasks_accepted > 0).then(|| {
                    (w.attempt_totals.cost_usd + w.review_totals.cost_usd) / w.tasks_accepted as f64
                });
                w
            })
            .collect();
        Ok(ProjectUsage {
            project: p.key,
            workers,
            note: COST_NOTE,
        })
    }
}

/// [`USAGE_COLS`] with each column qualified by `table`.
fn prefixed(table: &str) -> String {
    USAGE_COLS
        .split(", ")
        .map(|c| format!("{table}.{c}"))
        .collect::<Vec<_>>()
        .join(", ")
}
