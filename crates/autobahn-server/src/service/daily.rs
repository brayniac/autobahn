//! A project's events and task completions per UTC day, for the web UI's
//! heatmaps (AB-158). Token usage per day is [`Service::usage_by_day`].

use schemars::JsonSchema;
use serde::Serialize;

use super::Service;
use crate::error::{Error, Result};
use crate::model::Actor;
use autobahn_types::lead::DAY_MS;

/// The SQL condition for an event that moved a task to `done`:
/// `complete_task` and `release_task` record the new state as `state`,
/// `update_task` as `state.to`. A task moved to done, reopened and done
/// again counts twice; an `update_task` that sets a done task to done again
/// (`from` is `done`) does not count.
const DONE_EVENT: &str = "((e.kind IN ('task_completed', 'task_released') \
    AND json_extract(e.data, '$.state') = 'done') \
    OR (e.kind = 'task_updated' AND json_extract(e.data, '$.state.to') = 'done' \
    AND json_extract(e.data, '$.state.from') IS NOT 'done'))";

/// One UTC day of a project's events.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct DayActivity {
    /// `YYYY-MM-DD`, UTC.
    pub day: String,
    /// Events recorded that day about the project, its tasks or its docs.
    pub events: i64,
    /// Of those, the events that moved a task to `done`.
    pub completed: i64,
}

impl Service {
    /// A project's events and completions per UTC day from day `from`
    /// (`YYYY-MM-DD`) on, oldest first, listing only days with an event.
    /// Customer-level events (no project) are not counted.
    pub async fn activity_by_day(
        &self,
        actor: &Actor,
        project: &str,
        from: &str,
    ) -> Result<Vec<DayActivity>> {
        let p = self.resolve_project(actor, project).await?;
        let from_day = chrono::NaiveDate::parse_from_str(from, "%Y-%m-%d")
            .map_err(|_| Error::Invalid(format!("not a YYYY-MM-DD date: {from:?}")))?
            .and_hms_opt(0, 0, 0)
            .expect("midnight exists")
            .and_utc()
            .timestamp_millis();
        let rows: Vec<(i64, i64, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT e.at / {DAY_MS} AS day, COUNT(*), SUM(CASE WHEN {DONE_EVENT} THEN 1 ELSE 0 END) \
             FROM events e WHERE e.project_id = ? AND e.at >= ? GROUP BY day ORDER BY day"
        )))
        .bind(&p.id)
        .bind(from_day)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(day, events, completed)| DayActivity {
                day: chrono::DateTime::from_timestamp_millis(day.saturating_mul(DAY_MS))
                    .map(|t| t.format("%Y-%m-%d").to_string())
                    .unwrap_or_default(),
                events,
                completed,
            })
            .collect())
    }
}
