//! The items of `attention` about memories (docs/memory.md Sections 3, 5 and
//! 6): proposals to review, owner rules that do not fit, and owner memories
//! due for a check.

use std::collections::BTreeMap;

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
        for ProjectPlace { key, place, .. } in places {
            let here: Vec<Memory> = all
                .iter()
                .filter(|m| m.status == "active" && place.covers(m, OfUser::All))
                .cloned()
                .collect();
            let over = rules_over_cap(&here, &place)?;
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
                project: key,
                since,
                memories: ids(&over),
                ..Default::default()
            });
        }
        Ok(items)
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
