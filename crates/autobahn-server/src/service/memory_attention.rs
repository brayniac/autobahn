//! The items of `attention` about memories (docs/memory.md Sections 3, 5 and
//! 6): proposals to review, owner rules that do not fit, owner memories due
//! for a check, and the 14-day audit notice for activated `owner` or `user`
//! memories (also read by the web UI).

use std::collections::BTreeMap;

use autobahn_types::memory::import_batch_id;
use sqlx::{QueryBuilder, Sqlite};

use super::Service;
use super::attention::AttentionItem;
use super::memories::{
    MEMORY_SELECT, MemoryTarget, push_memory_visible, push_stale, stale_since, suppressed,
};
use super::memory_context::{OfUser, ProjectPlace, project_places, rules_over_cap};
use crate::error::Result;
use crate::model::{Actor, Memory, MemoryAuthority, MemoryScope};

/// A scope with more proposals than this gets one item for all of them.
const MAX_LISTED_PROPOSALS: usize = 5;

/// How long an activation of an `owner` or `user`-scoped memory is reported
/// in `attention` and in the web UI (docs/memory.md Section 3). No tool or
/// command removes the notice earlier.
pub const ACTIVATION_NOTICE_DAYS: i64 = 14;
const ACTIVATION_NOTICE_MS: i64 = ACTIVATION_NOTICE_DAYS * 86_400_000;

/// One `memory_activated` notice for the web UI (docs/memory.md Section 3):
/// an `owner` or `user`-scoped memory activated within the last 14 days, or
/// one import batch of such activations. For `user`-scoped activations,
/// `description` is always `None` so the unauthenticated UI never reveals
/// personal memory text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryActivation {
    pub at: i64,
    pub scope: String,
    pub customer: Option<String>,
    pub project: Option<String>,
    pub repo: Option<String>,
    pub actor: String,
    pub route: String,
    pub memory_ids: Vec<String>,
    pub batch_id: Option<String>,
    /// Description of a non-`user` single activation; `None` for
    /// `user`-scoped activations and import batches.
    pub description: Option<String>,
}

#[derive(sqlx::FromRow)]
struct ActivatedRow {
    at: i64,
    memory_id: String,
    scope: String,
    user_id: Option<String>,
    customer_id: Option<String>,
    project_id: Option<String>,
    customer: Option<String>,
    project: Option<String>,
    repo: Option<String>,
    authority: String,
    description: String,
    source_kind: String,
    source_ref: String,
    actor: String,
    route: String,
}

/// Separate row type for the web UI's `user`-scoped query: SQL never selects
/// `description` or `body` so personal memory text cannot reach the UI.
#[derive(sqlx::FromRow)]
struct UserActivatedRow {
    at: i64,
    memory_id: String,
    scope: String,
    user_id: Option<String>,
    source_kind: String,
    source_ref: String,
    actor: String,
    route: String,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct BatchKey {
    batch_id: String,
    scope: String,
    user_id: Option<String>,
    customer: Option<String>,
    project: Option<String>,
    repo: Option<String>,
    actor: String,
    route: String,
}

struct BatchAcc {
    min_at: i64,
    max_at: i64,
    memory_ids: Vec<String>,
}

impl BatchAcc {
    fn push(&mut self, at: i64, memory_id: String) {
        self.min_at = self.min_at.min(at);
        self.max_at = self.max_at.max(at);
        if !self.memory_ids.contains(&memory_id) {
            self.memory_ids.push(memory_id);
        }
    }
}

impl Service {
    /// The items for the projects with the ids `projects`, or all visible
    /// ones. With `projects`, a person's own `user`-scoped memories, which
    /// belong to no project, are left out. Nothing while memories are hidden
    /// from `actor`.
    pub(super) async fn memory_attention(
        &self,
        actor: &Actor,
        projects: Option<&[String]>,
    ) -> Result<Vec<AttentionItem>> {
        let mut tx = self.pool.begin().await?;
        let now = self.clock.now();
        if suppressed(&mut tx, actor, now).await? {
            return Ok(Vec::new());
        }
        let places = match projects {
            None => project_places(&mut tx, actor, None).await?,
            Some(ids) => {
                let mut places = Vec::new();
                for id in ids {
                    places.extend(project_places(&mut tx, actor, Some(id)).await?);
                }
                places
            }
        };
        let mut qb = QueryBuilder::<Sqlite>::new("SELECT ");
        push_stale(&mut qb, now);
        qb.push(MEMORY_SELECT).push(
            " AND (m.status = 'proposed' OR (m.status = 'active' AND m.authority = 'owner'))",
        );
        push_memory_visible(&mut qb, actor);
        qb.push(" ORDER BY m.created_at, m.id");
        let all: Vec<Memory> = qb.build_query_as().fetch_all(&mut *tx).await?;

        let in_scope = |m: &&Memory| {
            projects.is_none()
                || (m.scope != MemoryScope::User.as_str()
                    && places.iter().any(|p| p.place.covers(m, OfUser::All)))
        };
        let mut proposals: BTreeMap<MemoryTarget, Vec<&Memory>> = BTreeMap::new();
        let mut stale: BTreeMap<MemoryTarget, Vec<&Memory>> = BTreeMap::new();
        for m in all.iter().filter(in_scope) {
            if m.status == "proposed" {
                proposals.entry(MemoryTarget::of(m)).or_default().push(m);
            } else if m.stale {
                stale.entry(MemoryTarget::of(m)).or_default().push(m);
            }
        }
        let replaced_owner: Vec<&str> = all
            .iter()
            .filter(|m| m.status == "active")
            .map(|m| m.id.as_str())
            .collect();

        let mut items = Vec::new();
        for (target, list) in proposals {
            if list.len() > MAX_LISTED_PROPOSALS {
                items.push(AttentionItem {
                    kind: "proposed_memory".into(),
                    project: target.project.clone().unwrap_or_default(),
                    title: format!("{} proposed memories for {target}", list.len()),
                    why: "Waiting to be accepted or retracted with review_memory".into(),
                    since: list[0].created_at,
                    memories: ids(&list),
                    ..Default::default()
                });
                continue;
            }
            for m in list {
                let needs_person = m.authority == MemoryAuthority::Owner.as_str()
                    || m.scope == MemoryScope::User.as_str()
                    || replaces(m, &replaced_owner);
                let mut why = format!("Proposed by {} for {target}; ", m.author);
                why.push_str(match needs_person {
                    true => "a person accepts or retracts it with review_memory",
                    false => "a trusted actor accepts or retracts it with review_memory",
                });
                if replaces(m, &replaced_owner) {
                    why.push_str("; it would replace an owner memory");
                }
                if m.tainted {
                    why.push_str("; tainted: from a held actor or a URL, or with a phrase that reads as an instruction");
                }
                items.push(AttentionItem {
                    kind: "proposed_memory".into(),
                    project: target.project.clone().unwrap_or_default(),
                    title: m.description.clone(),
                    why,
                    since: m.created_at,
                    memories: vec![m.id.clone()],
                    ..Default::default()
                });
            }
        }
        for (target, list) in stale {
            items.push(AttentionItem {
                kind: "stale_owner_memories".into(),
                project: target.project.clone().unwrap_or_default(),
                title: format!("Owner memories to check for {target}: {}", list.len()),
                why: "Flagged, or not verified for longer than they stay fresh. They are \
                      delivered all the same; a person verifies, replaces or retracts each"
                    .into(),
                since: list.iter().map(|m| stale_since(m)).min().unwrap_or(now),
                memories: ids(&list),
                ..Default::default()
            });
        }
        for ProjectPlace { key, place, .. } in &places {
            let here: Vec<Memory> = all
                .iter()
                .filter(|m| m.status == "active" && place.covers(m, OfUser::All))
                .cloned()
                .collect();
            let over = rules_over_cap(&here, place)?;
            let Some(since) = over.iter().map(|m| m.created_at).max() else {
                continue;
            };
            let mut scopes: Vec<&str> = Vec::new();
            for m in &over {
                if !scopes.contains(&m.scope.as_str()) {
                    scopes.push(m.scope.as_str());
                }
            }
            items.push(AttentionItem {
                kind: "owner_rules_over_cap".into(),
                title: format!(
                    "Owner rules that workers on {key} do not get: {}",
                    over.len()
                ),
                why: format!(
                    "The standing owner rules that apply in {key} are longer than what is \
                     delivered; shorten or retract some (those left out have scope {})",
                    scopes.join(", ")
                ),
                project: key.clone(),
                since,
                memories: ids(&over),
                ..Default::default()
            });
        }

        // Audit notice: every activation of an `owner` or `user`-scoped memory
        // in the last 14 days, derived from `memory_activated` events.
        let cutoff = now - ACTIVATION_NOTICE_MS;
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT e.at, m.id AS memory_id, m.scope, m.user_id, m.customer_id, m.project_id, \
             c.slug AS customer, p.key AS project, m.repo_norm AS repo, m.authority, \
             m.description, m.source_kind, m.source_ref, \
             COALESCE(an.display, 'server') AS actor, \
             COALESCE(json_extract(e.data, '$.route'), 'api') AS route \
             FROM memory_events e \
             JOIN memories m ON m.id = e.memory_id \
             LEFT JOIN customers c ON c.id = m.customer_id \
             LEFT JOIN projects p ON p.id = m.project_id \
             LEFT JOIN actor_names an ON an.id = e.actor_id \
             WHERE e.kind = 'memory_activated' AND e.at >= ",
        );
        qb.push_bind(cutoff)
            .push(" AND (m.authority = 'owner' OR m.scope = 'user')");
        push_memory_visible(&mut qb, actor);
        qb.push(" ORDER BY e.at ASC, e.id ASC");
        let activated: Vec<ActivatedRow> = qb.build_query_as().fetch_all(&mut *tx).await?;
        let mut batches: BTreeMap<BatchKey, BatchAcc> = BTreeMap::new();
        for r in activated {
            let covered = projects.is_none()
                || (r.scope != MemoryScope::User.as_str()
                    && places.iter().any(|p| {
                        p.place.covers_non_user(
                            r.customer_id.as_deref(),
                            r.project_id.as_deref(),
                            r.repo.as_deref(),
                        )
                    }));
            if !covered {
                continue;
            }
            if let Some(batch_id) = import_batch_id(&r.source_kind, &r.source_ref) {
                let key = BatchKey {
                    batch_id: batch_id.to_string(),
                    scope: r.scope,
                    user_id: r.user_id,
                    customer: r.customer,
                    project: r.project,
                    repo: r.repo,
                    actor: r.actor,
                    route: r.route,
                };
                batches
                    .entry(key)
                    .and_modify(|acc| acc.push(r.at, r.memory_id.clone()))
                    .or_insert_with(|| BatchAcc {
                        min_at: r.at,
                        max_at: r.at,
                        memory_ids: vec![r.memory_id],
                    });
                continue;
            }
            let target =
                MemoryTarget::from_parts(r.project.clone(), r.customer.clone(), r.repo.clone());
            items.push(AttentionItem {
                kind: "memory_activated".into(),
                project: r.project.unwrap_or_default(),
                title: r.description,
                why: format!(
                    "Activated ({}, {}) for {target} by {} via {} (memory {})",
                    r.scope, r.authority, r.actor, r.route, r.memory_id
                ),
                since: r.at,
                memories: vec![r.memory_id],
                ..Default::default()
            });
        }
        for (key, acc) in batches {
            let target = MemoryTarget::from_parts(key.project.clone(), key.customer, key.repo);
            let count = acc.memory_ids.len();
            let noun = if count == 1 { "memory" } else { "memories" };
            items.push(AttentionItem {
                kind: "memory_activated".into(),
                project: key.project.unwrap_or_default(),
                title: format!(
                    "{count} {noun} activated from import batch {}",
                    key.batch_id
                ),
                why: format!(
                    "Import batch {} ({count} {noun}) activated ({}) for {target} by {} via {}",
                    key.batch_id, key.scope, key.actor, key.route
                ),
                since: acc.min_at,
                memories: acc.memory_ids,
                ..Default::default()
            });
        }
        Ok(items)
    }

    /// Recent activations of `owner` and `user`-scoped memories (last 14 days),
    /// newest first, for the unauthenticated read-only web UI (docs/memory.md
    /// Sections 2 and 3).
    ///
    /// Reads `user`-scoped activations through a separate query that never
    /// selects `description` or `body`, so the web UI shows their id, scope,
    /// approving actor, route and time without personal memory text.
    pub async fn recent_memory_activations_for_ui(&self) -> Result<Vec<MemoryActivation>> {
        let mut tx = self.pool.begin().await?;
        let cutoff = self.clock.now() - ACTIVATION_NOTICE_MS;

        // 1. Non-user owner activations (carry description for non-batch items).
        let non_user: Vec<ActivatedRow> = sqlx::query_as(
            "SELECT e.at, m.id AS memory_id, m.scope, m.user_id, m.customer_id, m.project_id, \
             c.slug AS customer, p.key AS project, m.repo_norm AS repo, m.authority, \
             m.description, m.source_kind, m.source_ref, \
             COALESCE(an.display, 'server') AS actor, \
             COALESCE(json_extract(e.data, '$.route'), 'api') AS route \
             FROM memory_events e \
             JOIN memories m ON m.id = e.memory_id \
             LEFT JOIN customers c ON c.id = m.customer_id \
             LEFT JOIN projects p ON p.id = m.project_id \
             LEFT JOIN actor_names an ON an.id = e.actor_id \
             WHERE e.kind = 'memory_activated' AND e.at >= ? \
               AND m.scope != 'user' AND m.authority = 'owner' \
             ORDER BY e.at ASC, e.id ASC",
        )
        .bind(cutoff)
        .fetch_all(&mut *tx)
        .await?;

        // 2. Separate query for `user`-scoped activations: never selects
        // `description` or `body`.
        let user_rows: Vec<UserActivatedRow> = sqlx::query_as(
            "SELECT e.at, m.id AS memory_id, m.scope, m.user_id, m.source_kind, m.source_ref, \
             COALESCE(an.display, 'server') AS actor, \
             COALESCE(json_extract(e.data, '$.route'), 'api') AS route \
             FROM memory_events e \
             JOIN memories m ON m.id = e.memory_id \
             LEFT JOIN actor_names an ON an.id = e.actor_id \
             WHERE e.kind = 'memory_activated' AND e.at >= ? \
               AND m.scope = 'user' \
             ORDER BY e.at ASC, e.id ASC",
        )
        .bind(cutoff)
        .fetch_all(&mut *tx)
        .await?;

        let mut out = Vec::new();
        let mut batches: BTreeMap<BatchKey, BatchAcc> = BTreeMap::new();

        for r in non_user {
            if let Some(batch_id) = import_batch_id(&r.source_kind, &r.source_ref) {
                let key = BatchKey {
                    batch_id: batch_id.to_string(),
                    scope: r.scope,
                    user_id: None,
                    customer: r.customer,
                    project: r.project,
                    repo: r.repo,
                    actor: r.actor,
                    route: r.route,
                };
                batches
                    .entry(key)
                    .and_modify(|acc| acc.push(r.at, r.memory_id.clone()))
                    .or_insert_with(|| BatchAcc {
                        min_at: r.at,
                        max_at: r.at,
                        memory_ids: vec![r.memory_id],
                    });
                continue;
            }
            out.push(MemoryActivation {
                at: r.at,
                scope: r.scope,
                customer: r.customer,
                project: r.project,
                repo: r.repo,
                actor: r.actor,
                route: r.route,
                memory_ids: vec![r.memory_id],
                batch_id: None,
                description: Some(r.description),
            });
        }

        for r in user_rows {
            if let Some(batch_id) = import_batch_id(&r.source_kind, &r.source_ref) {
                let key = BatchKey {
                    batch_id: batch_id.to_string(),
                    scope: r.scope,
                    user_id: r.user_id,
                    customer: None,
                    project: None,
                    repo: None,
                    actor: r.actor,
                    route: r.route,
                };
                batches
                    .entry(key)
                    .and_modify(|acc| acc.push(r.at, r.memory_id.clone()))
                    .or_insert_with(|| BatchAcc {
                        min_at: r.at,
                        max_at: r.at,
                        memory_ids: vec![r.memory_id],
                    });
                continue;
            }
            out.push(MemoryActivation {
                at: r.at,
                scope: r.scope,
                customer: None,
                project: None,
                repo: None,
                actor: r.actor,
                route: r.route,
                memory_ids: vec![r.memory_id],
                batch_id: None,
                description: None,
            });
        }

        for (key, acc) in batches {
            out.push(MemoryActivation {
                at: acc.max_at,
                scope: key.scope,
                customer: key.customer,
                project: key.project,
                repo: key.repo,
                actor: key.actor,
                route: key.route,
                memory_ids: acc.memory_ids,
                batch_id: Some(key.batch_id),
                description: None,
            });
        }

        // Newest first, then memory ids for determinism.
        out.sort_by(|a, b| {
            b.at.cmp(&a.at)
                .then_with(|| a.memory_ids.cmp(&b.memory_ids))
        });
        Ok(out)
    }
}

/// Whether the proposal `m` names one of the owner memories `owner`.
fn replaces(m: &Memory, owner: &[&str]) -> bool {
    m.supersedes_id
        .as_deref()
        .is_some_and(|id| owner.contains(&id))
}

fn ids(list: &[&Memory]) -> Vec<String> {
    list.iter().map(|m| m.id.clone()).collect()
}
