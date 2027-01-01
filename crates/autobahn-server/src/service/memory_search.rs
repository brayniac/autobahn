//! The memory half of [`Service::search`](super::Service::search): which
//! memories match, and the hits made of them.

use std::collections::HashMap;

use sqlx::{QueryBuilder, Sqlite, SqliteConnection};

use super::docs::{DocScope, ResolvedScope};
use super::memories::{MEMORY_SELECT, Target, normalize_repo, push_memory_visible, push_stale};
use super::memory_conflicts::{Domain, push_list};
use crate::brief::{EXCERPT_CHARS, excerpt};
use crate::error::{Error, Result};
use crate::model::{
    Actor, Detail, DocHit, KnowledgeSource, Memory, MemoryHit, MemoryScope, MemoryStatus,
    MemoryType, ts,
};

/// Which memories a search returns. The default is every active one.
#[derive(Debug, Clone, Default)]
pub struct MemoryFilter {
    pub scope: Option<MemoryScope>,
    /// Clone URL or `owner/name`: only that repository's memories.
    pub repo: Option<String>,
    pub mem_type: Option<MemoryType>,
    /// Empty: `active` only.
    pub status: Vec<MemoryStatus>,
    /// Display name of the actor that wrote it, such as `alice/claude-code`.
    pub author: Option<String>,
    pub tainted: Option<bool>,
    pub stale_only: bool,
}

impl MemoryFilter {
    pub(super) fn is_set(&self) -> bool {
        self.scope.is_some()
            || self.repo.is_some()
            || self.mem_type.is_some()
            || !self.status.is_empty()
            || self.author.is_some()
            || self.tainted.is_some()
            || self.stale_only
    }

    /// Refuse combinations that no memory can match, and return the
    /// normalized `repo`.
    pub(super) fn check(&self, within: &DocScope) -> Result<Option<String>> {
        if self.repo.is_some() && self.scope.is_some_and(|s| s != MemoryScope::Repository) {
            return Err(Error::Invalid(
                "repo selects repository-scoped memories; leave scope out or pass repository"
                    .into(),
            ));
        }
        if self.scope == Some(MemoryScope::User)
            && within.customer.is_some()
            && within.project.is_none()
        {
            return Err(Error::Invalid(
                "a user-scoped memory belongs to no customer; leave customer out".into(),
            ));
        }
        self.repo.as_deref().map(normalize_repo).transpose()
    }
}

/// The ids of the first `limit` memories that match, best first: by BM25 with
/// the description weighted above the body, or by last change when there is
/// no query.
///
/// In a project they are the memories that apply there: the project's, its
/// repositories', its customer's and the actor's own `user`-scoped ones. In a
/// customer, all that belong to it.
#[allow(clippy::too_many_arguments)]
pub(super) async fn find(
    conn: &mut SqliteConnection,
    actor: &Actor,
    fts: Option<&str>,
    within: Option<&ResolvedScope>,
    filter: &MemoryFilter,
    repo: Option<&str>,
    limit: usize,
    now: i64,
) -> Result<Vec<String>> {
    let mut qb = QueryBuilder::<Sqlite>::new("SELECT m.id FROM ");
    match fts {
        Some(q) => qb
            .push(
                "memories_fts JOIN memories m ON m.id = memories_fts.memory_id \
                 JOIN actor_names an ON an.id = m.author_actor_id \
                 WHERE memories_fts MATCH ",
            )
            .push_bind(q.to_string()),
        None => qb.push("memories m JOIN actor_names an ON an.id = m.author_actor_id WHERE 1=1"),
    };
    push_memory_visible(&mut qb, actor);
    if let Some(s) = within {
        let target = Target {
            scope: if s.project_id.is_some() {
                MemoryScope::Project
            } else {
                MemoryScope::Customer
            },
            user_id: None,
            customer_id: Some(s.customer_id.clone()),
            project_id: s.project_id.clone(),
            repo_norm: None,
        };
        let domain = Domain::of(conn, &target).await?;
        if s.project_id.is_some() {
            qb.push(" AND (m.scope = 'user' OR (1=1");
            domain.push(&mut qb);
            qb.push("))");
        } else {
            domain.push(&mut qb);
        }
    }
    let active = [MemoryStatus::Active];
    let status = if filter.status.is_empty() {
        &active[..]
    } else {
        &filter.status
    };
    let status: Vec<String> = status.iter().map(|s| s.as_str().to_string()).collect();
    qb.push(" AND m.status IN ");
    push_list(&mut qb, &status);
    if let Some(scope) = filter.scope {
        qb.push(" AND m.scope = ").push_bind(scope.as_str());
    }
    if let Some(repo) = repo {
        qb.push(" AND m.repo_norm = ").push_bind(repo.to_string());
    }
    if let Some(mem_type) = filter.mem_type {
        qb.push(" AND m.mem_type = ").push_bind(mem_type.as_str());
    }
    if let Some(author) = &filter.author {
        qb.push(" AND an.display = ").push_bind(author.clone());
    }
    if let Some(tainted) = filter.tainted {
        qb.push(" AND m.tainted = ").push_bind(tainted);
    }
    if filter.stale_only {
        qb.push(" AND ");
        push_stale(&mut qb, now);
    }
    // The weights cover every column, so `memory_id` takes one too.
    qb.push(match fts {
        Some(_) => " ORDER BY bm25(memories_fts, 0.0, 2.0, 1.0), m.id LIMIT ",
        None => " ORDER BY m.updated_at DESC, m.id DESC LIMIT ",
    })
    .push_bind(limit as i64);
    Ok(qb.build_query_scalar().fetch_all(conn).await?)
}

/// The hits for `ids`, in that order.
pub(super) async fn load(
    conn: &mut SqliteConnection,
    actor: &Actor,
    ids: &[String],
    fts: Option<&str>,
    detail: Detail,
    now: i64,
) -> Result<Vec<DocHit>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut qb = QueryBuilder::<Sqlite>::new("SELECT ");
    push_stale(&mut qb, now);
    qb.push(MEMORY_SELECT).push(" AND m.id IN ");
    push_list(&mut qb, ids);
    push_memory_visible(&mut qb, actor);
    let rows: Vec<Memory> = qb.build_query_as().fetch_all(&mut *conn).await?;
    let mut snippets: HashMap<String, String> = HashMap::new();
    if let Some(q) = fts {
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT memory_id, snippet(memories_fts, 2, '[', ']', '…', 16) FROM memories_fts \
             WHERE memories_fts MATCH ",
        );
        qb.push_bind(q.to_string()).push(" AND memory_id IN ");
        push_list(&mut qb, ids);
        let found: Vec<(String, String)> = qb.build_query_as().fetch_all(&mut *conn).await?;
        snippets.extend(found);
    }
    let mut rows: HashMap<String, Memory> = rows.into_iter().map(|m| (m.id.clone(), m)).collect();
    Ok(ids
        .iter()
        .filter_map(|id| {
            let m = rows.remove(id)?;
            let snippet = snippets
                .remove(id)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| excerpt(&m.body, EXCERPT_CHARS));
            Some(hit(m, snippet, detail))
        })
        .collect())
}

fn hit(m: Memory, snippet: String, detail: Detail) -> DocHit {
    DocHit {
        source: KnowledgeSource::Memory,
        customer: m.customer.unwrap_or_default(),
        project: m.project,
        path: String::new(),
        title: m.description,
        task: None,
        task_state: None,
        author: Some(m.author),
        created_at: Some(ts::fmt(m.created_at)),
        commit: None,
        status: None,
        snippet,
        section_heading: None,
        section_text: String::new(),
        section_truncated: false,
        verdict: None,
        memory: Some(MemoryHit {
            id: m.id,
            scope: m.scope,
            repo: m.repo,
            mem_type: m.mem_type,
            authority: m.authority,
            status: m.status,
            tainted: m.tainted,
            stale: m.stale,
            stale_reason: m.stale_reason,
            last_verified_at: m.last_verified_at,
            superseded_by: m.superseded_by,
            retracted_reason: m.retracted_reason,
            body: (detail == Detail::Full).then_some(m.body),
        }),
    }
}
