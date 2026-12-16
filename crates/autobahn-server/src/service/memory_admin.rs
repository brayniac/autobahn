//! Server-host admin operations on memories (docs/memory.md Section 4):
//! bulk retraction of one actor's memories since a timestamp, and downstream
//! impact auditing of a memory across attempts and second-order memories.

use serde::Serialize;
use serde_json::json;
use sqlx::{QueryBuilder, Sqlite};

use super::Service;
use super::memories::{MAX_REASON, Tier, record};
use super::memory_conflicts::push_list;
use super::memory_lint::check_text;
use crate::error::{Error, Result};
use crate::model::{Actor, ts};

/// One memory retracted by [`Service::retract_memories_by_actor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetractedMemory {
    pub id: String,
    pub from_status: String,
    pub scope: String,
    pub description: String,
    pub previously_superseded_id: Option<String>,
}

/// One `superseded` memory authored by the target actor, reported without
/// mutating its `superseded_by` chain link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SupersededActorMemory {
    pub id: String,
    pub scope: String,
    pub description: String,
    pub superseded_by: String,
}

/// The result of [`Service::retract_memories_by_actor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetractActorReport {
    pub target_actor: String,
    pub retracted: Vec<RetractedMemory>,
    pub superseded: Vec<SupersededActorMemory>,
}

/// One attempt that received the audited memory (`delivered = 1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct ImpactAttempt {
    pub attempt_id: String,
    #[serde(skip)]
    pub task_id: String,
    pub task_ref: String,
    #[serde(skip)]
    pub actor_id: String,
    pub actor: String,
    pub worker: Option<String>,
    pub model: Option<String>,
    pub outcome: String,
    pub verdict: Option<String>,
    pub training_eligible: bool,
    #[serde(serialize_with = "ts::ser")]
    pub created_at: i64,
    #[serde(serialize_with = "ts::ser")]
    pub started_at: i64,
}

/// One downstream memory written at or after the first affected attempt's
/// start time from an affected task or affected attempt actor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct ImpactMemory {
    pub id: String,
    pub scope: String,
    pub status: String,
    pub authority: String,
    pub author: String,
    pub source_task_ref: Option<String>,
    pub description: String,
    #[serde(serialize_with = "ts::ser")]
    pub created_at: i64,
}

/// The result of [`Service::memory_impact`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemoryImpact {
    pub id: String,
    pub scope: String,
    pub status: String,
    pub authority: String,
    pub description: String,
    pub superseded_by: Option<String>,
    pub retracted_reason: Option<String>,
    pub attempts: Vec<ImpactAttempt>,
    pub second_order_memories: Vec<ImpactMemory>,
}

#[derive(sqlx::FromRow)]
struct ActorMemoryRow {
    id: String,
    scope: String,
    status: String,
    description: String,
    superseded_by: Option<String>,
}

#[derive(sqlx::FromRow)]
struct ImpactHead {
    id: String,
    scope: String,
    status: String,
    authority: String,
    description: String,
    superseded_by: Option<String>,
    retracted_reason: Option<String>,
}

impl Service {
    /// Retract every `active` and `proposed` memory authored by
    /// `(target_handle, target_agent)` created at or after `since_ms` in one
    /// transaction, and list any `superseded` memories authored by that actor
    /// since `since_ms` without mutating their `superseded_by` chain links
    /// (docs/memory.md Section 4).
    ///
    /// Requires a trusted, accepting human `actor`.
    pub async fn retract_memories_by_actor(
        &self,
        actor: &Actor,
        target_handle: &str,
        target_agent: Option<&str>,
        since_ms: i64,
        reason: &str,
    ) -> Result<RetractActorReport> {
        let reason = reason.trim();
        check_text("reason", reason, MAX_REASON, true)?;
        let mut tx = self.write_tx().await?;
        let now = self.clock.now();
        let tier = Tier::read(&mut tx, actor).await?;
        if tier != Tier::Owner {
            return Err(Error::Forbidden(format!(
                "{} cannot run memory-retract-actor; a trusted human actor must",
                actor.display
            )));
        }
        let (kind, name) = match target_agent {
            Some(a) => ("agent", a),
            None => ("human", target_handle),
        };
        let target: Option<(String, String)> = sqlx::query_as(
            "SELECT a.id, an.display \
             FROM actors a \
             JOIN users u ON u.id = a.user_id \
             JOIN actor_names an ON an.id = a.id \
             WHERE u.handle = ? AND a.kind = ? AND a.name = ?",
        )
        .bind(target_handle)
        .bind(kind)
        .bind(name)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((target_actor_id, target_actor)) = target else {
            return Err(match target_agent {
                Some(a) => Error::NotFound(format!("agent {a:?} of user {target_handle:?}")),
                None => Error::NotFound(format!("user {target_handle:?}")),
            });
        };

        let rows: Vec<ActorMemoryRow> = sqlx::query_as(
            "SELECT id, scope, status, description, superseded_by \
             FROM memories \
             WHERE author_actor_id = ? \
               AND created_at >= ? \
               AND status IN ('active', 'proposed', 'superseded') \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(&target_actor_id)
        .bind(since_ms)
        .fetch_all(&mut *tx)
        .await?;

        let mut retracted = Vec::new();
        let mut superseded = Vec::new();
        for row in rows {
            if row.status == "superseded" {
                if let Some(by) = row.superseded_by {
                    superseded.push(SupersededActorMemory {
                        id: row.id,
                        scope: row.scope,
                        description: row.description,
                        superseded_by: by,
                    });
                }
                continue;
            }
            let previous: Option<String> =
                sqlx::query_scalar("SELECT id FROM memories WHERE superseded_by = ?")
                    .bind(&row.id)
                    .fetch_optional(&mut *tx)
                    .await?;
            sqlx::query(
                "UPDATE memories SET status = 'retracted', retracted_reason = ?, \
                 retracted_by_actor_id = ?, retracted_at = ?, updated_at = MAX(updated_at, ?) \
                 WHERE id = ?",
            )
            .bind(reason)
            .bind(&actor.id)
            .bind(now)
            .bind(now)
            .bind(&row.id)
            .execute(&mut *tx)
            .await?;
            let data = json!({
                "from": row.status,
                "previously_superseded_id": previous,
                "bulk_actor": target_actor,
            });
            record(&mut tx, actor, &row.id, "memory_retracted", data, now).await?;
            retracted.push(RetractedMemory {
                id: row.id,
                from_status: row.status,
                scope: row.scope,
                description: row.description,
                previously_superseded_id: previous,
            });
        }

        tx.commit().await?;
        Ok(RetractActorReport {
            target_actor,
            retracted,
            superseded,
        })
    }

    /// Audit the downstream impact of memory `id` in any status (`active`,
    /// `proposed`, `superseded`, `retracted`):
    /// 1. Every attempt that received `id` (`attempt_memories.delivered = 1`),
    ///    with task ref, worker, model, latest review verdict, and whether
    ///    `attempts.prompt IS NOT NULL` (`training_eligible`).
    /// 2. Second-order memories created at or after the first affected
    ///    attempt's start time whose `source_task_id` matches an affected task
    ///    or whose `author_actor_id` matches an affected attempt's actor.
    pub async fn memory_impact(&self, id: &str) -> Result<MemoryImpact> {
        let mut tx = self.pool.begin().await?;
        let head: Option<ImpactHead> = sqlx::query_as(
            "SELECT id, scope, status, authority, description, superseded_by, retracted_reason \
             FROM memories WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(head) = head else {
            return Err(Error::NotFound(format!("memory {id:?}")));
        };

        let attempts: Vec<ImpactAttempt> = sqlx::query_as(
            "SELECT a.id AS attempt_id, a.task_id, p.key || '-' || t.number AS task_ref, \
             a.actor_id, an.display AS actor, a.worker, a.model, a.outcome, \
             (SELECT r.verdict FROM reviews r WHERE r.attempt_id = a.id \
              ORDER BY r.created_at DESC, r.id DESC LIMIT 1) AS verdict, \
             (a.prompt IS NOT NULL) AS training_eligible, \
             a.created_at, \
             a.created_at - CASE WHEN a.duration_ms > 0 THEN a.duration_ms ELSE 0 END AS started_at \
             FROM attempt_memories am \
             JOIN attempts a ON a.id = am.attempt_id \
             JOIN tasks t ON t.id = a.task_id \
             JOIN projects p ON p.id = t.project_id \
             JOIN actor_names an ON an.id = a.actor_id \
             WHERE am.memory_id = ? AND am.delivered = 1 \
             ORDER BY started_at ASC, a.created_at ASC, a.id ASC",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;

        let second_order_memories = if attempts.is_empty() {
            Vec::new()
        } else {
            let first_start = attempts.iter().map(|a| a.started_at).min().unwrap_or(0);
            let mut task_ids: Vec<String> = Vec::new();
            let mut actor_ids: Vec<String> = Vec::new();
            for a in &attempts {
                if !task_ids.contains(&a.task_id) {
                    task_ids.push(a.task_id.clone());
                }
                if !actor_ids.contains(&a.actor_id) {
                    actor_ids.push(a.actor_id.clone());
                }
            }
            let mut qb = QueryBuilder::<Sqlite>::new(
                "SELECT m.id, m.scope, m.status, m.authority, an.display AS author, \
                 CASE WHEN t.id IS NULL THEN NULL ELSE p.key || '-' || t.number END AS source_task_ref, \
                 m.description, m.created_at \
                 FROM memories m \
                 JOIN actor_names an ON an.id = m.author_actor_id \
                 LEFT JOIN tasks t ON t.id = m.source_task_id \
                 LEFT JOIN projects p ON p.id = t.project_id \
                 WHERE m.id != ",
            );
            qb.push_bind(id.to_string())
                .push(" AND m.created_at >= ")
                .push_bind(first_start)
                .push(" AND (m.source_task_id IN ");
            push_list(&mut qb, &task_ids);
            qb.push(" OR m.author_actor_id IN ");
            push_list(&mut qb, &actor_ids);
            qb.push(") ORDER BY m.created_at ASC, m.id ASC");
            qb.build_query_as().fetch_all(&mut *tx).await?
        };

        Ok(MemoryImpact {
            id: head.id,
            scope: head.scope,
            status: head.status,
            authority: head.authority,
            description: head.description,
            superseded_by: head.superseded_by,
            retracted_reason: head.retracted_reason,
            attempts,
            second_order_memories,
        })
    }
}
