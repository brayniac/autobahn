//! The service layer. The MCP server and the HTTP API both call these methods;
//! every access check and every event write happens here.

/// The closed task states as an SQL list, `('done', 'canceled')`: the SQL
/// form of [`autobahn_types::TaskState::is_closed`]. Every SQL "is this task
/// open" test is written `t.state NOT IN ` followed by this (AB-5331). It is
/// a macro, not a const, so a `concat!` can take it; it is defined before
/// the modules so that each can use it. A test checks it against
/// `TaskState`.
macro_rules! closed_task_states {
    () => {
        "('done', 'canceled')"
    };
}

pub mod accounting;
mod attention;
mod auth;
pub mod clients;
pub mod content;
pub mod daily;
mod docs;
mod groups;
mod handoffs;
mod journal;
pub mod lead_demand;
pub mod leads;
mod memories;
mod memory_admin;
mod memory_attention;
mod memory_conflicts;
mod memory_context;
mod memory_lint;
mod memory_search;
mod memory_similarity;
mod merge;
pub mod notifications;
mod projects;
pub mod questions;
pub mod roles;
pub mod scorecard;
mod selections;
pub mod stage;
mod stored;
pub mod stuck;
mod tasks;
pub mod token_holders;
mod training;
mod workstreams;

pub use attention::{
    ATTENTION_KINDS, AttentionItem, CatchUp, CatchUpEvent, CatchUpQuery, HandoffSummary, Holding,
    LEAD_HANDLED_KINDS,
};
pub use auth::{ActorSettings, LAST_USED_INTERVAL_MS, TokenInfo};
pub use docs::{DocScope, KnowledgeQuery};
pub use groups::{GroupJobsAdded, MAX_GROUP_SLOTS, NewGroup};
pub use memories::{MemoryReview, MemoryReviewAction, MemoryRoute, NewMemory};
pub use memory_admin::{
    ImpactAttempt, ImpactMemory, MemoryImpact, RetractActorReport, RetractedMemory,
    SupersededActorMemory,
};
pub use memory_attention::{ACTIVATION_NOTICE_DAYS, MemoryActivation};
pub use memory_context::MemoryContextQuery;
pub use memory_search::MemoryFilter;
pub use merge::MergeOptions;
pub use projects::validate_key as validate_project_key;
pub use selections::{MAX_LISTED_GROUPS, NewSelection};
pub use tasks::{
    ClaimOptions, DECLINE_REASON_MAX, GroupClaim, LiveTaskStatus, LiveTaskTriage, NewTask,
    ProposeProjectReport, ProposeTasksReport, SkippedLeasedTask, TASK_STATES_CHUNK_SIZE,
    TaskFilter, TaskPatch, WebIntake,
};
pub use training::{
    BackfillEntry, BackfillItem, BackfillReport, BackfillStatus, MAX_DIFF_BYTES, MAX_PROMPT_BYTES,
    MAX_TRAJECTORY_BYTES, TrainingAttempt, TrainingGroup, TrainingGroupLink, parse_backfill_jsonl,
    read_backfill_jobs_dir, unsupported, write_backfill_jsonl,
};
pub use workstreams::{MAX_LABEL_LEN, MAX_LABELS, NewWorkstream, WorkstreamPatch};

use std::str::FromStr;
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{QueryBuilder, Sqlite, SqliteConnection, SqlitePool};

use crate::clock::Clock;
use crate::error::{Error, Result};
use crate::model::{Actor, Event};

#[derive(Clone)]
pub struct Service {
    pool: SqlitePool,
    clock: Clock,
}

/// Columns for [`Event`]. Callers append `AND ...` filters.
const EVENT_SELECT: &str = "SELECT e.id, e.at, an.display AS actor, e.kind, c.slug AS customer, \
    p.key AS project, \
    CASE WHEN t.id IS NULL THEN NULL ELSE tp.key || '-' || t.number END AS task, \
    d.path AS doc, e.data \
    FROM events e JOIN customers c ON c.id = e.customer_id \
    LEFT JOIN actor_names an ON an.id = e.actor_id \
    LEFT JOIN projects p ON p.id = e.project_id \
    LEFT JOIN tasks t ON t.id = e.task_id LEFT JOIN projects tp ON tp.id = t.project_id \
    LEFT JOIN docs d ON d.id = e.doc_id \
    WHERE 1=1";

/// SQL condition, over a task aliased `t`, for an open proposed task: one
/// waiting in the inbox for `accept_task` or a decline. A declined task keeps
/// `proposed = 1` in `canceled` and is not open.
/// [`closed_task_states!`] as a const, for `format!`.
pub(crate) const CLOSED_TASK_STATES: &str = closed_task_states!();

pub(crate) const OPEN_PROPOSED: &str = concat!(
    "(t.proposed = 1 AND t.state NOT IN ",
    closed_task_states!(),
    ")"
);

/// The research-flag label as a literal, so [`OPEN_FLAG`] can be built from
/// it with `concat!`.
macro_rules! research_flag_label {
    () => {
        "research-flag"
    };
}

/// The label the research tool files flags with ("Research flags" in the
/// design).
pub const RESEARCH_FLAG_LABEL: &str = research_flag_label!();

/// SQL condition, over a task aliased `t`, for an open research flag: an
/// open proposed task carrying [`RESEARCH_FLAG_LABEL`] whose creator has
/// `files_flags` on, and whose title, body, acceptance and labels no other
/// actor has edited. The label alone is not enough, because a held actor
/// can relabel any proposed task without re-proposing it. The edit check
/// stops a held actor without `files_flags` from moving a task out of
/// `attention` by rewriting a flag, or an accepted flag (which a held
/// actor's edit re-proposes). A `task_updated` event that only accepts,
/// declines or changes priority, state, assignee or workstream is not a
/// text edit.
pub(crate) const OPEN_FLAG: &str = concat!(
    "(t.proposed = 1 AND t.state NOT IN ",
    closed_task_states!(),
    " ",
    "AND EXISTS (SELECT 1 FROM task_labels fl WHERE fl.task_id = t.id AND fl.label = '",
    research_flag_label!(),
    "') AND t.created_by IN (SELECT id FROM actors WHERE files_flags = 1) ",
    "AND NOT EXISTS (SELECT 1 FROM events fe WHERE fe.task_id = t.id ",
    "AND fe.kind = 'task_updated' AND fe.actor_id IS NOT t.created_by ",
    "AND (json_extract(fe.data, '$.title') IS NOT NULL ",
    "OR json_extract(fe.data, '$.body') IS NOT NULL ",
    "OR json_extract(fe.data, '$.acceptance') IS NOT NULL ",
    "OR json_extract(fe.data, '$.labels') IS NOT NULL)))"
);

/// What an event is about. `customer_id` is required; the rest narrow it.
#[derive(Default)]
pub(crate) struct EventScope<'a> {
    pub customer_id: &'a str,
    pub project_id: Option<&'a str>,
    pub task_id: Option<&'a str>,
    pub doc_id: Option<&'a str>,
}

/// How long a statement waits for another connection's write lock before
/// it fails with SQLITE_BUSY ("database is locked").
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

impl Service {
    /// Open (creating if needed) the database at `url` and run migrations.
    /// `url` is a sqlx SQLite URL such as `sqlite://autobahn.db` or `sqlite::memory:`.
    pub async fn open(url: &str) -> Result<Self> {
        Self::open_with_clock(url, Clock::System).await
    }

    /// Like [`Service::open`], with `clock` supplying every time decision.
    pub async fn open_with_clock(url: &str, clock: Clock) -> Result<Self> {
        Self::open_with(url, clock, BUSY_TIMEOUT).await
    }

    /// Like [`Service::open_with_clock`], with a busy timeout other than
    /// [`BUSY_TIMEOUT`]. Tests use a short one to reach SQLITE_BUSY.
    pub async fn open_with(url: &str, clock: Clock, busy_timeout: Duration) -> Result<Self> {
        let in_memory = url.contains(":memory:");
        let mut opts = SqliteConnectOptions::from_str(url)?
            .create_if_missing(true)
            .foreign_keys(true)
            .busy_timeout(busy_timeout);
        if !in_memory {
            opts = opts.journal_mode(SqliteJournalMode::Wal);
        }
        // An in-memory database exists per connection, so tests use one connection.
        let max = if in_memory { 1 } else { 8 };
        let pool = SqlitePoolOptions::new()
            .max_connections(max)
            .connect_with(opts)
            .await?;
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .map_err(|e| Error::Other(e.into()))?;
        let svc = Self { pool, clock };
        svc.ensure_doc_sections_indexed().await?;
        Ok(svc)
    }

    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Begin a write transaction. `BEGIN IMMEDIATE` takes the write lock up
    /// front, so two writers wait on `busy_timeout` instead of one failing
    /// with SQLITE_BUSY when it upgrades from a read.
    pub(crate) async fn write_tx(&self) -> Result<sqlx::Transaction<'static, Sqlite>> {
        Ok(self.pool.begin_with("BEGIN IMMEDIATE").await?)
    }

    pub(crate) async fn record(
        &self,
        conn: &mut SqliteConnection,
        actor: Option<&Actor>,
        scope: EventScope<'_>,
        kind: &str,
        data: serde_json::Value,
    ) -> Result<()> {
        self.record_by(conn, actor.map(|a| a.id.as_str()), scope, kind, data)
            .await
    }

    /// [`Service::record`] with the actor given by id.
    pub(crate) async fn record_by(
        &self,
        conn: &mut SqliteConnection,
        actor_id: Option<&str>,
        scope: EventScope<'_>,
        kind: &str,
        data: serde_json::Value,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO events (at, actor_id, customer_id, project_id, task_id, doc_id, kind, data) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(self.clock.now())
        .bind(actor_id)
        .bind(scope.customer_id)
        .bind(scope.project_id)
        .bind(scope.task_id)
        .bind(scope.doc_id)
        .bind(kind)
        .bind(data.to_string())
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    /// Recent events visible to `actor`, newest first. With
    /// `hide_proposed`, events of a task that is proposed when read (open or
    /// declined) are left out before `limit` applies; events with no task
    /// are kept. With no project named, events left on a merged-away
    /// project's row are left out too.
    pub async fn recent_activity(
        &self,
        actor: &Actor,
        customer: Option<&str>,
        project: Option<&str>,
        limit: i64,
        hide_proposed: bool,
    ) -> Result<Vec<Event>> {
        let mut qb = QueryBuilder::<Sqlite>::new(EVENT_SELECT);
        push_visible(&mut qb, actor, "e.customer_id");
        if hide_proposed {
            qb.push(" AND (t.id IS NULL OR t.proposed = 0)");
        }
        if let Some(project) = project {
            let p = self.resolve_project(actor, project).await?;
            qb.push(" AND (e.project_id = ")
                .push_bind(p.id.clone())
                .push(" OR t.project_id = ")
                .push_bind(p.id)
                .push(")");
        } else if let Some(customer) = customer {
            let c = self.resolve_customer(actor, customer).await?;
            qb.push(" AND e.customer_id = ").push_bind(c.id);
        }
        if project.is_none() {
            // As in `catch_up`: what is left of a merged project is in no
            // listing, so activity over every project leaves out the events
            // that stay on its row. Events with no project are kept, and
            // naming its `_MERGED` key still reads them.
            qb.push(
                " AND NOT EXISTS (SELECT 1 FROM projects m \
                 WHERE m.id = COALESCE(t.project_id, e.project_id) \
                 AND m.merged_into IS NOT NULL)",
            );
        }
        qb.push(" ORDER BY e.id DESC LIMIT ")
            .push_bind(limit.clamp(1, 500));
        Ok(qb.build_query_as().fetch_all(&self.pool).await?)
    }

    pub(crate) async fn task_history(&self, task_id: &str) -> Result<Vec<Event>> {
        let mut qb = QueryBuilder::<Sqlite>::new(EVENT_SELECT);
        qb.push(" AND e.task_id = ")
            .push_bind(task_id.to_string())
            .push(" ORDER BY e.id ASC");
        Ok(qb.build_query_as().fetch_all(&self.pool).await?)
    }
}

/// Restrict a query to customers `actor` can see. `customer_col` names the
/// column holding the customer id.
pub(crate) fn push_visible(qb: &mut QueryBuilder<Sqlite>, actor: &Actor, customer_col: &str) {
    if actor.is_admin {
        return;
    }
    qb.push(" AND ")
        .push(customer_col)
        .push(" IN (SELECT customer_id FROM customer_members WHERE user_id = ")
        .push_bind(actor.user_id.clone())
        .push(")");
}

/// Turn free text into an FTS5 query: each word becomes a quoted prefix
/// term, and all terms must match. Quoting means user input cannot produce
/// an FTS5 syntax error.
pub(crate) fn fts_query(text: &str) -> Option<String> {
    let terms: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .map(|w| format!("\"{w}\"*"))
        .collect();
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" "))
    }
}

pub(crate) fn new_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

/// Map a unique-constraint violation to a conflict with `msg`.
pub(crate) fn unique_to_conflict(e: sqlx::Error, msg: impl FnOnce() -> String) -> Error {
    match &e {
        sqlx::Error::Database(db) if db.is_unique_violation() => Error::Conflict(msg()),
        _ => Error::Db(e),
    }
}

#[cfg(test)]
mod closed_states_tests {
    use autobahn_types::TaskState;

    /// AB-5331: the SQL list of closed states names the states
    /// `TaskState::is_closed` calls closed, no more and no fewer.
    #[test]
    fn the_sql_list_is_the_closed_states() {
        let closed: Vec<String> = TaskState::ALL
            .into_iter()
            .filter(|s| s.is_closed())
            .map(|s| format!("'{}'", s.as_str()))
            .collect();
        assert_eq!(closed_task_states!(), format!("({})", closed.join(", ")));
    }
}
