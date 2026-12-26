//! The model scorecard (AB-543): acceptance, speed and cost by worker, model
//! and task kind.
//!
//! The unit is one task for one (worker, model): its attempts on that task in
//! the order they were recorded. An attempt with no review is left out of
//! every rate and time, and counted. An attempt's verdict is that of its
//! latest review. A failed attempt is counted and is not a rejection. Tokens
//! and cost sum all attempts, reviewed or not.

use std::collections::{BTreeMap, HashMap};

use schemars::JsonSchema;
use serde::Serialize;
use sqlx::{QueryBuilder, Sqlite};

use super::Service;
use super::accounting::{day_string, parse_day};
use crate::error::Result;
use crate::model::{Actor, AttemptOutcome};
use autobahn_types::lead::DAY_MS;

/// A row with fewer tasks than this is marked `small_sample`.
pub const SCORECARD_MIN_TASKS: usize = 10;

/// The labels that name a task's kind, in the fixed order that decides which
/// one a task with several of them gets.
const KIND_LABELS: [&str; 5] = ["design", "experiment", "feature", "bug", "docs"];

/// How the figures are counted, stated with every scorecard.
pub const SCORECARD_NOTE: &str = "Kind: the first, in the order design, experiment, feature, \
    bug, docs, of the kind labels the task has (kind_source label); else its workstream \
    (kind_source workstream); else other. Labels and workstream are the task's current ones. \
    Attempts with no review are left out of the rates and times and counted as unreviewed; an \
    attempt's verdict is its latest review's. Failed attempts are counted and shown as failed, \
    reviewed or not, and are not treated as rejections. First attempt: the first reviewed \
    attempt by that worker and model on the task. Times are nearest-rank percentiles over \
    reviewed attempts with a duration. Tokens and cost per accepted task sum all attempts by \
    the worker and model on the row's tasks (reviewed, unreviewed and failed, including tasks \
    with no reviewed attempt) and divide by the tasks ever accepted; review and lead-session \
    usage are not counted. Cost is notional. With from, a worker and model's task is counted, \
    with all its attempts, when its first attempt on the task was recorded on or after that \
    day.";

/// Where a row's `kind` came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum KindSource {
    /// One of the kind labels.
    Label,
    /// The task had no kind label; `kind` is its workstream's slug.
    Workstream,
    /// Neither; `kind` is `other`.
    None,
}

/// One worker, model and task kind.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ScorecardRow {
    pub kind: String,
    pub kind_source: KindSource,
    pub worker: Option<String>,
    pub model: Option<String>,
    /// Tasks with a reviewed attempt: the denominator of both rates. 0 when
    /// every attempt is unreviewed.
    pub tasks: usize,
    /// `tasks` is under [`SCORECARD_MIN_TASKS`].
    pub small_sample: bool,
    /// Reviewed attempts.
    pub attempts: usize,
    /// Attempts with no review, left out of the rates and times. `attempts +
    /// unreviewed` is all attempts.
    pub unreviewed: usize,
    /// Failed attempts, reviewed or not: a subset of all attempts, not a
    /// count of rejections.
    pub failed: usize,
    /// Tasks whose first attempt was accepted.
    pub first_accepted: usize,
    /// `first_accepted / tasks`; absent with no task.
    pub first_acceptance_rate: Option<f64>,
    /// Tasks with any accepted attempt.
    pub ever_accepted: usize,
    /// `ever_accepted / tasks`; absent with no task.
    pub ever_acceptance_rate: Option<f64>,
    /// Over the `ever_accepted` tasks, the mean number of attempts up to and
    /// including the first accepted one.
    pub mean_attempts_to_accept: Option<f64>,
    /// Reviewed attempts with a duration: the sample of the two times.
    pub timed_attempts: usize,
    pub median_ms: Option<i64>,
    pub p90_ms: Option<i64>,
    /// Of all attempts, those with a token count. With fewer than
    /// `attempts + unreviewed`, `tokens_per_accepted_task` is an undercount.
    pub attempts_with_tokens: usize,
    /// The same for cost.
    pub attempts_with_cost: usize,
    /// Input, output, cache read and cache write tokens of all attempts,
    /// reviewed or not, per accepted task. Absent with no accepted task or no
    /// attempt with a token count.
    pub tokens_per_accepted_task: Option<f64>,
    /// Notional cost of all attempts per accepted task, absent the same way.
    pub cost_per_accepted_task_usd: Option<f64>,
    /// The UTC days, `YYYY-MM-DD`, of the first and last attempt, reviewed or
    /// not.
    pub first_seen: String,
    pub last_seen: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Scorecard {
    /// First day counted, `YYYY-MM-DD` (UTC); absent for all time.
    pub from: Option<String>,
    /// Ordered by kind source, kind, worker, then model.
    pub rows: Vec<ScorecardRow>,
    /// Attempts with and without a review, over all rows.
    pub reviewed_attempts: usize,
    pub unreviewed_attempts: usize,
    /// Rows with fewer tasks than this have `small_sample` set.
    pub min_tasks: usize,
    #[cfg_attr(test, ts(type = "string"))]
    pub note: &'static str,
}

#[derive(sqlx::FromRow)]
struct Attempt {
    id: String,
    task_id: String,
    worker: Option<String>,
    model: Option<String>,
    duration_ms: Option<i64>,
    created_at: i64,
    tokens: Option<i64>,
    cost_usd: Option<f64>,
    outcome: String,
    workstream: Option<String>,
    /// JSON array of the task's labels.
    labels: String,
}

fn kind_of(labels: &[String], workstream: Option<&str>) -> (KindSource, String) {
    if let Some(k) = KIND_LABELS.iter().find(|k| labels.iter().any(|l| l == *k)) {
        return (KindSource::Label, k.to_string());
    }
    match workstream {
        Some(w) => (KindSource::Workstream, w.to_string()),
        None => (KindSource::None, "other".to_string()),
    }
}

/// The nearest-rank `pct` percentile of `sorted`: the smallest value with at
/// least `pct` percent of the values at or below it.
fn percentile(sorted: &[i64], pct: usize) -> Option<i64> {
    let rank = (sorted.len() * pct).div_ceil(100).max(1);
    sorted.get(rank - 1).copied()
}

#[derive(Default)]
struct Group {
    tasks: usize,
    attempts: usize,
    unreviewed: usize,
    failed: usize,
    first_accepted: usize,
    ever_accepted: usize,
    /// Sum, over accepted tasks, of the attempts up to the first accepted.
    to_accept: usize,
    durations: Vec<i64>,
    tokens: i64,
    with_tokens: usize,
    cost: f64,
    with_cost: usize,
    first_seen: Option<i64>,
    last_seen: i64,
}

impl Group {
    /// Add one task's attempts by this worker and model, oldest first, each
    /// with whether it was accepted (`None`: not reviewed).
    fn add_task(&mut self, attempts: &[(Attempt, Option<bool>)]) {
        let mut reviewed = 0;
        let mut accepted_at = None;
        for (a, verdict) in attempts {
            self.first_seen = Some(
                self.first_seen
                    .map_or(a.created_at, |f| f.min(a.created_at)),
            );
            self.last_seen = self.last_seen.max(a.created_at);
            self.failed += usize::from(a.outcome == AttemptOutcome::Failed.as_str());
            if let Some(t) = a.tokens {
                self.tokens = self.tokens.saturating_add(t);
                self.with_tokens += 1;
            }
            if let Some(c) = a.cost_usd {
                self.cost += c;
                self.with_cost += 1;
            }
            let Some(accepted) = *verdict else {
                self.unreviewed += 1;
                continue;
            };
            reviewed += 1;
            if accepted && accepted_at.is_none() {
                accepted_at = Some(reviewed);
            }
            self.durations.extend(a.duration_ms);
        }
        if reviewed == 0 {
            return;
        }
        self.tasks += 1;
        self.attempts += reviewed;
        if let Some(n) = accepted_at {
            self.ever_accepted += 1;
            self.to_accept += n;
            self.first_accepted += usize::from(n == 1);
        }
    }

    fn row(
        mut self,
        (kind_source, kind, worker, model): (KindSource, String, Option<String>, Option<String>),
    ) -> ScorecardRow {
        self.durations.sort_unstable();
        let per = |n: f64, d: usize| (d > 0).then_some(n / d as f64);
        let day = |ms: i64| day_string(ms.div_euclid(DAY_MS));
        ScorecardRow {
            kind,
            kind_source,
            worker,
            model,
            tasks: self.tasks,
            small_sample: self.tasks < SCORECARD_MIN_TASKS,
            attempts: self.attempts,
            unreviewed: self.unreviewed,
            failed: self.failed,
            first_accepted: self.first_accepted,
            first_acceptance_rate: per(self.first_accepted as f64, self.tasks),
            ever_accepted: self.ever_accepted,
            ever_acceptance_rate: per(self.ever_accepted as f64, self.tasks),
            mean_attempts_to_accept: per(self.to_accept as f64, self.ever_accepted),
            timed_attempts: self.durations.len(),
            median_ms: percentile(&self.durations, 50),
            p90_ms: percentile(&self.durations, 90),
            attempts_with_tokens: self.with_tokens,
            attempts_with_cost: self.with_cost,
            tokens_per_accepted_task: per(self.tokens as f64, self.ever_accepted)
                .filter(|_| self.with_tokens > 0),
            cost_per_accepted_task_usd: per(self.cost, self.ever_accepted)
                .filter(|_| self.with_cost > 0),
            first_seen: day(self.first_seen.unwrap_or(self.last_seen)),
            last_seen: day(self.last_seen),
        }
    }
}

impl Service {
    /// The scorecard over `projects` (every project the actor can see with
    /// `None`), from UTC day `from` (`YYYY-MM-DD`) on, or over all time.
    pub async fn model_scorecard(
        &self,
        actor: &Actor,
        projects: Option<&[String]>,
        from: Option<&str>,
    ) -> Result<Scorecard> {
        let from_day = from.map(parse_day).transpose()?;
        let since = from_day.map_or(i64::MIN, |d| d.saturating_mul(DAY_MS));
        let keys: Vec<String> = match projects {
            Some(p) => p.to_vec(),
            None => self
                .list_projects(actor, None, true)
                .await?
                .into_iter()
                .map(|p| p.key)
                .collect(),
        };
        let mut ids = Vec::with_capacity(keys.len());
        for k in &keys {
            ids.push(self.resolve_project(actor, k).await?.id);
        }
        let in_projects = |qb: &mut QueryBuilder<Sqlite>| {
            qb.push(" WHERE t.project_id IN (");
            let mut list = qb.separated(", ");
            for id in &ids {
                list.push_bind(id.clone());
            }
            list.push_unseparated(")");
        };

        // A token column that is NULL counts as 0 beside one that is not; an
        // attempt with all four NULL has no token count.
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT a.id, a.task_id, a.worker, a.model, a.duration_ms, a.created_at, \
             CASE WHEN COALESCE(a.input_tokens, a.output_tokens, a.cache_read_tokens, \
             a.cache_write_tokens) IS NOT NULL THEN COALESCE(a.input_tokens, 0) + \
             COALESCE(a.output_tokens, 0) + COALESCE(a.cache_read_tokens, 0) + \
             COALESCE(a.cache_write_tokens, 0) END AS tokens, a.cost_usd, a.outcome, \
             w.slug AS workstream, \
             (SELECT json_group_array(label) FROM task_labels l WHERE l.task_id = t.id) AS labels \
             FROM attempts a JOIN tasks t ON t.id = a.task_id \
             LEFT JOIN workstreams w ON w.id = t.workstream_id",
        );
        in_projects(&mut qb);
        qb.push(" ORDER BY a.created_at ASC, a.id ASC");
        let attempts: Vec<Attempt> = qb.build_query_as().fetch_all(&self.pool).await?;

        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT r.attempt_id, r.verdict FROM reviews r JOIN attempts a ON a.id = r.attempt_id \
             JOIN tasks t ON t.id = a.task_id",
        );
        in_projects(&mut qb);
        qb.push(" ORDER BY r.created_at ASC, r.id ASC");
        let reviews: Vec<(String, String)> = qb.build_query_as().fetch_all(&self.pool).await?;
        // A later review replaces an earlier one.
        let accepted: HashMap<String, bool> = reviews
            .into_iter()
            .map(|(attempt, verdict)| (attempt, verdict == "accept"))
            .collect();

        type Unit = (Option<String>, Option<String>, String);
        let mut units: BTreeMap<Unit, Vec<(Attempt, Option<bool>)>> = BTreeMap::new();
        for a in attempts {
            let verdict = accepted.get(&a.id).copied();
            units
                .entry((a.worker.clone(), a.model.clone(), a.task_id.clone()))
                .or_default()
                .push((a, verdict));
        }

        let mut groups: BTreeMap<(KindSource, String, Option<String>, Option<String>), Group> =
            BTreeMap::new();
        for ((worker, model, _), attempts) in units {
            let Some((first, _)) = attempts.first() else {
                continue;
            };
            if first.created_at < since {
                continue;
            }
            let labels: Vec<String> =
                serde_json::from_str(&first.labels).map_err(anyhow::Error::from)?;
            let (source, kind) = kind_of(&labels, first.workstream.as_deref());
            groups
                .entry((source, kind, worker, model))
                .or_default()
                .add_task(&attempts);
        }
        let rows: Vec<ScorecardRow> = groups.into_iter().map(|(k, g)| g.row(k)).collect();
        Ok(Scorecard {
            from: from_day.map(day_string),
            reviewed_attempts: rows.iter().map(|r| r.attempts).sum(),
            unreviewed_attempts: rows.iter().map(|r| r.unreviewed).sum(),
            rows,
            min_tasks: SCORECARD_MIN_TASKS,
            note: SCORECARD_NOTE,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_are_nearest_rank() {
        assert_eq!(percentile(&[], 50), None);
        assert_eq!(percentile(&[7], 90), Some(7));
        assert_eq!(percentile(&[1, 2], 50), Some(1));
        let ten: Vec<i64> = (1..=10).collect();
        assert_eq!(percentile(&ten, 50), Some(5));
        assert_eq!(percentile(&ten, 90), Some(9));
        assert_eq!(percentile(&[1, 2, 3], 90), Some(3));
    }

    #[test]
    fn a_kind_label_wins_over_the_workstream_in_list_order() {
        let l = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            kind_of(&l(&["bug", "design", "perf"]), Some("web-ui")),
            (KindSource::Label, "design".into())
        );
        assert_eq!(
            kind_of(&l(&["perf"]), Some("web-ui")),
            (KindSource::Workstream, "web-ui".into())
        );
        assert_eq!(kind_of(&[], None), (KindSource::None, "other".into()));
    }
}
