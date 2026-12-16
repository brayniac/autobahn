//! Chooses the memories to deliver (docs/memory.md Section 6): which ones
//! apply, in what order, and which of them fit.

use std::cmp::Ordering;
use std::collections::HashMap;

use autobahn_types::memory::{ContextMemory, ContextText, MemoryContext, MemorySurface};
use autobahn_types::repo::normalize_project_repo;
use sqlx::{QueryBuilder, Sqlite, SqliteConnection};

use super::docs::{knowledge_fts_query, knowledge_words};
use super::memories::{
    MEMORY_SELECT, normalize_repo, push_memory_visible, push_stale, stored, suppressed,
};
use super::memory_conflicts::push_list;
use super::projects::{find_project, refuse_merged};
use super::tasks::find_task;
use super::training::{MAX_PROMPT_SOURCES, sha256_hex};
use super::{Service, push_visible};
use crate::error::{Error, Result};
use crate::model::{
    Actor, BriefMemory, Inbox, Memory, MemoryAuthority, MemoryScope, MemoryType, Task, ts,
};

const DEFAULT_MAX_BYTES: i64 = 8192;
const LARGEST_MAX_BYTES: i64 = 16_384;
const DEFAULT_MAX_ITEMS: i64 = 20;
const LARGEST_MAX_ITEMS: i64 = 40;
/// Below this many bytes left, no further memory is tried.
const MIN_LEFT: usize = 256;
/// Memories listed in `project_brief`.
const MAX_BRIEF_MEMORIES: usize = 40;
/// Terms of the query made from a task.
const MAX_TASK_TERMS: usize = 24;

/// The arguments of [`Service::memory_context`].
#[derive(Debug, Clone)]
pub struct MemoryContextQuery {
    pub surface: MemorySurface,
    /// Required for `pickup` and `dispatch`, refused for `sync`.
    pub task: Option<String>,
    /// For `sync`. Needed when more than one visible project has `repo`.
    pub project: Option<String>,
    /// Clone URL or `owner/name`. Default: the project's `repo`.
    pub repo: Option<String>,
    /// Default 8192, at most 16384.
    pub max_bytes: Option<i64>,
    /// Default 20, at most 40.
    pub max_items: Option<i64>,
}

/// How much to deliver.
#[derive(Debug, Clone, Copy)]
pub(super) struct Caps {
    bytes: usize,
    items: usize,
}

impl Default for Caps {
    fn default() -> Self {
        Self::new(None, None)
    }
}

impl Caps {
    fn new(bytes: Option<i64>, items: Option<i64>) -> Self {
        let clamp = |v: Option<i64>, default, max| v.unwrap_or(default).clamp(1, max) as usize;
        Self {
            bytes: clamp(bytes, DEFAULT_MAX_BYTES, LARGEST_MAX_BYTES),
            items: clamp(items, DEFAULT_MAX_ITEMS, LARGEST_MAX_ITEMS),
        }
    }
}

/// Where work happens, which decides the memories that apply.
#[derive(Debug, Clone)]
pub(super) struct Place {
    pub(super) customer_id: String,
    pub(super) project_id: String,
    /// Normalized.
    pub(super) repos: Vec<String>,
}

/// Which `user`-scoped memories apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OfUser {
    All,
    /// The rules the person wrote or approved.
    OwnerRules,
}

impl Place {
    /// Restrict a query over memories `m` to those that apply here. Which of
    /// them `actor` can see is up to [`push_memory_visible`].
    fn push(&self, qb: &mut QueryBuilder<Sqlite>, of_user: OfUser) {
        qb.push(" AND ((m.scope = 'user'");
        if of_user == OfUser::OwnerRules {
            qb.push(" AND m.mem_type = 'feedback' AND m.authority = 'owner'");
        }
        qb.push(") OR (m.customer_id = ")
            .push_bind(self.customer_id.clone())
            .push(" AND (m.scope = 'customer' OR (m.scope = 'project' AND m.project_id = ")
            .push_bind(self.project_id.clone())
            .push(") OR (m.scope = 'repository' AND m.repo_norm IN ");
        push_list(qb, &self.repos);
        qb.push("))))");
    }

    /// [`Place::push`] for a memory that was read already.
    pub(super) fn covers(&self, m: &Memory, of_user: OfUser) -> bool {
        if m.scope == MemoryScope::User.as_str() {
            return of_user == OfUser::All || is_rule(m);
        }
        self.covers_non_user(
            m.customer_id.as_deref(),
            m.project_id.as_deref(),
            m.repo.as_deref(),
        )
    }

    /// Whether a non-`user` memory at `(customer_id, project_id, repo)` applies
    /// at this place.
    pub(super) fn covers_non_user(
        &self,
        customer_id: Option<&str>,
        project_id: Option<&str>,
        repo: Option<&str>,
    ) -> bool {
        customer_id == Some(self.customer_id.as_str())
            && project_id.is_none_or(|p| p == self.project_id)
            && repo.is_none_or(|r| self.repos.iter().any(|known| known == r))
    }
}

/// The active memories that apply at `place` and `actor` can see.
pub(super) async fn applicable(
    conn: &mut SqliteConnection,
    actor: &Actor,
    place: &Place,
    of_user: OfUser,
    now: i64,
) -> Result<Vec<Memory>> {
    let mut qb = QueryBuilder::<Sqlite>::new("SELECT ");
    push_stale(&mut qb, now);
    qb.push(MEMORY_SELECT).push(" AND m.status = 'active'");
    place.push(&mut qb, of_user);
    push_memory_visible(&mut qb, actor);
    Ok(qb.build_query_as().fetch_all(conn).await?)
}

fn is_owner(m: &Memory) -> bool {
    m.authority == MemoryAuthority::Owner.as_str()
}

/// A standing rule, which is delivered whatever the task is about.
pub(super) fn is_rule(m: &Memory) -> bool {
    is_owner(m) && m.mem_type == MemoryType::Feedback.as_str()
}

/// The most specific scope first.
fn scope_rank(m: &Memory) -> usize {
    ["project", "repository", "customer", "user"]
        .iter()
        .position(|s| *s == m.scope)
        .unwrap_or(usize::MAX)
}

/// An owner memory by its age, oldest first, so the time since somebody
/// verified it never decides whether it is delivered. An agent memory by its
/// last verification, newest first. Owner memories come first.
fn by_age(a: &Memory, b: &Memory) -> Ordering {
    is_owner(b)
        .cmp(&is_owner(a))
        .then_with(|| match is_owner(a) {
            true => a.created_at.cmp(&b.created_at),
            false => b.last_verified_at.cmp(&a.last_verified_at),
        })
        .then_with(|| a.id.cmp(&b.id))
}

/// The order without a task: for rules always.
fn by_scope(a: &Memory, b: &Memory) -> Ordering {
    let demoted = |m: &Memory| !is_owner(m) && m.stale;
    scope_rank(a)
        .cmp(&scope_rank(b))
        .then_with(|| is_owner(b).cmp(&is_owner(a)))
        .then_with(|| demoted(a).cmp(&demoted(b)))
        .then_with(|| by_age(a, b))
}

/// How well a memory matches a task: its BM25 score, which is larger for a
/// better match here, weighted.
fn weighted(bm25: f64, m: &Memory) -> f64 {
    let scope = match m.scope.as_str() {
        "project" => 1.5,
        "repository" => 1.3,
        "customer" => 1.0,
        _ => 0.8,
    };
    let authority = if is_owner(m) { 1.4 } else { 1.0 };
    let freshness = if m.stale && !is_owner(m) { 0.5 } else { 1.0 };
    bm25 * scope * authority * freshness
}

/// A memory in delivery order.
pub(super) struct Chosen {
    pub(super) memory: Memory,
    pub(super) tier: u8,
    /// Length of the rendered memory.
    bytes: usize,
    pub(super) fits: bool,
}

/// The memories to deliver, standing rules first. `scores` holds the BM25
/// score of each memory that matches the task, or is None when there is no
/// task. Other memories than rules are left out without a score.
///
/// Rules get up to half of the bytes, and the rest what they leave. A memory
/// that does not fit is skipped whole; the next may still fit.
pub(super) fn choose(
    memories: Vec<Memory>,
    scores: Option<&HashMap<String, f64>>,
    caps: Caps,
) -> Result<Vec<Chosen>> {
    let (mut rules, mut rest): (Vec<_>, Vec<_>) = memories.into_iter().partition(is_rule);
    rules.sort_by(by_scope);
    match scores {
        None => rest.sort_by(by_scope),
        Some(scores) => {
            rest.retain(|m| scores.contains_key(&m.id));
            rest.sort_by(|a, b| {
                let score = |m: &Memory| weighted(scores[&m.id], m);
                score(b).total_cmp(&score(a)).then_with(|| by_age(a, b))
            });
        }
    }
    let mut used = 0;
    let mut items = 0;
    let mut out = Vec::with_capacity(rules.len() + rest.len());
    for (tier, list, budget, min_left) in [
        (1, rules, caps.bytes / 2, 0),
        (2, rest, caps.bytes, MIN_LEFT),
    ] {
        for memory in list {
            let bytes = deliver(&memory, 0, tier)?.bytes;
            let left = budget.saturating_sub(used);
            let fits = items < caps.items && left >= min_left && bytes <= left;
            if fits {
                used += bytes;
                items += 1;
            }
            out.push(Chosen {
                memory,
                tier,
                bytes,
                fits,
            });
        }
    }
    Ok(out)
}

/// The standing rules among `memories` that a task in one of the `repos` of
/// `place` does not get with the default caps. `memories` holds all that
/// apply at `place`. Each task works in one repository, so the rules of two
/// repositories do not compete.
pub(super) fn rules_over_cap<'a>(memories: &'a [Memory], place: &Place) -> Result<Vec<&'a Memory>> {
    let rules: Vec<&Memory> = memories.iter().filter(|m| is_rule(m)).collect();
    let mut repos: Vec<Option<&String>> = place.repos.iter().map(Some).collect();
    if repos.is_empty() {
        repos.push(None);
    }
    let mut over: Vec<&Memory> = Vec::new();
    for repo in repos {
        let here = rules
            .iter()
            .filter(|m| m.repo.is_none() || m.repo.as_ref() == repo)
            .map(|m| (*m).clone())
            .collect();
        for c in choose(here, None, Caps::default())? {
            if !c.fits && !over.iter().any(|m| m.id == c.memory.id) {
                over.extend(rules.iter().find(|m| m.id == c.memory.id));
            }
        }
    }
    Ok(over)
}

/// A memory as the context endpoint returns it.
fn deliver(m: &Memory, position: usize, tier: u8) -> Result<ContextMemory> {
    let mut out = ContextMemory {
        id: m.id.clone(),
        position: position as u32,
        tier,
        scope: stored(MemoryScope::parse, &m.scope)?,
        mem_type: stored(MemoryType::parse, &m.mem_type)?,
        authority: stored(MemoryAuthority::parse, &m.authority)?,
        text: Some(ContextText {
            description: m.description.clone(),
            body: m.body.clone(),
            source_kind: m.source.kind.clone(),
            source_ref: m.source.reference.clone(),
            stale_reason: m.stale_reason.clone(),
        }),
        tainted: m.tainted,
        author: m.author.clone(),
        author_model: m.author_model.clone(),
        created_at: ts::fmt(m.created_at),
        updated_at: ts::fmt(m.updated_at),
        last_verified_at: ts::fmt(m.last_verified_at),
        stale: m.stale,
        bytes: 0,
    };
    out.bytes = out.render().len();
    Ok(out)
}

/// The words of a task that say most about it, for a query: each word counts
/// by the fields it is in, at most three times per field, and an identifier
/// more than a plain word.
fn task_terms(task: &Task, handoff: Option<&str>) -> String {
    let workstream = task.workstream.as_deref().unwrap_or("");
    let labels = task.labels.join(" ");
    let mut weights: HashMap<String, f64> = HashMap::new();
    for (text, weight) in [
        (task.title.as_str(), 4.0),
        (workstream, 4.0),
        (&labels, 4.0),
        (&task.body, 2.0),
        (&task.acceptance, 2.0),
        (handoff.unwrap_or(""), 1.0),
    ] {
        let mut seen: HashMap<String, usize> = HashMap::new();
        for (word, stop) in knowledge_words(text) {
            if stop || word.chars().count() < 3 || is_noise(word) {
                continue;
            }
            let word = word.to_lowercase();
            let n = seen.entry(word.clone()).or_default();
            *n += 1;
            if *n <= 3 {
                let identifier = word.contains('_') || word.chars().any(char::is_numeric);
                *weights.entry(word).or_default() += weight * if identifier { 1.5 } else { 1.0 };
            }
        }
    }
    let mut terms: Vec<(String, f64)> = weights.into_iter().collect();
    terms.sort_by(|(a, x), (b, y)| {
        y.total_cmp(x)
            .then_with(|| b.chars().count().cmp(&a.chars().count()))
            .then_with(|| a.cmp(b))
    });
    terms.truncate(MAX_TASK_TERMS);
    let terms: Vec<String> = terms.into_iter().map(|(t, _)| t).collect();
    terms.join(" ")
}

/// A commit id, which says nothing about what a task is about.
fn is_noise(word: &str) -> bool {
    word.len() >= 7
        && word.bytes().all(|b| b.is_ascii_hexdigit())
        && word.bytes().any(|b| b.is_ascii_digit())
        && word.bytes().any(|b| b.is_ascii_alphabetic())
}

type ProjectRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    sqlx::types::Json<Vec<String>>,
);

/// A project that memories are chosen for.
pub(super) struct ProjectPlace {
    pub(super) key: String,
    pub(super) customer: String,
    /// The project's main repository, normalized.
    repo: Option<String>,
    /// With every repository of the project.
    pub(super) place: Place,
}

/// The visible projects, or the one with `id`. Without `id`, a project that
/// was merged into another is left out: its repositories stay on its row.
pub(super) async fn project_places(
    conn: &mut SqliteConnection,
    actor: &Actor,
    id: Option<&str>,
) -> Result<Vec<ProjectPlace>> {
    let mut qb = QueryBuilder::<Sqlite>::new(
        "SELECT p.id, p.customer_id, p.key, c.slug, p.repo, p.repos FROM projects p \
         JOIN customers c ON c.id = p.customer_id WHERE ",
    );
    match id {
        Some(id) => qb.push("p.id = ").push_bind(id.to_string()),
        None => qb.push("p.merged_into IS NULL"),
    };
    push_visible(&mut qb, actor, "p.customer_id");
    qb.push(" ORDER BY p.key");
    let rows: Vec<ProjectRow> = qb.build_query_as().fetch_all(conn).await?;
    Ok(rows
        .into_iter()
        .map(|(project_id, customer_id, key, customer, repo, listed)| {
            let repo = repo.as_deref().map(normalize_project_repo);
            let mut repos: Vec<String> = repo.iter().cloned().collect();
            for r in &listed.0 {
                let r = normalize_project_repo(r);
                if !repos.contains(&r) {
                    repos.push(r);
                }
            }
            ProjectPlace {
                key,
                customer,
                repo,
                place: Place {
                    customer_id,
                    project_id,
                    repos,
                },
            }
        })
        .collect())
}

/// What `project_brief` says about memories.
#[derive(Default)]
pub(super) struct ProjectMemories {
    pub(super) listed: Vec<BriefMemory>,
    pub(super) total: usize,
    pub(super) over_cap: Vec<String>,
}

impl Service {
    /// The memories of the project with id `project_id` for its brief, and
    /// their counts in `inbox`. Nothing while they are hidden from `actor`.
    pub(super) async fn project_memories(
        &self,
        actor: &Actor,
        project_id: &str,
        inbox: &mut Inbox,
    ) -> Result<ProjectMemories> {
        let mut tx = self.pool.begin().await?;
        let now = self.clock.now();
        if suppressed(&mut tx, actor, now).await? {
            return Ok(ProjectMemories::default());
        }
        let Some(ProjectPlace { place, .. }) = project_places(&mut tx, actor, Some(project_id))
            .await?
            .pop()
        else {
            return Ok(ProjectMemories::default());
        };
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT COUNT(*) FROM memories m WHERE m.status = 'proposed' AND m.scope != 'user'",
        );
        place.push(&mut qb, OfUser::All);
        push_memory_visible(&mut qb, actor);
        inbox.proposed_memories = qb.build_query_scalar().fetch_one(&mut *tx).await?;

        let memories = applicable(&mut tx, actor, &place, OfUser::All, now).await?;
        for m in memories.iter().filter(|m| m.stale && m.scope != "user") {
            match is_owner(m) {
                true => inbox.stale_owner_memories += 1,
                false => inbox.stale_memories += 1,
            }
        }
        let over_cap = rules_over_cap(&memories, &place)?;
        let over_cap = over_cap.iter().map(|m| m.id.clone()).collect();
        let total = memories.len();
        let listed = choose(memories, None, Caps::default())?
            .into_iter()
            .take(MAX_BRIEF_MEMORIES)
            .map(|c| BriefMemory {
                id: c.memory.id,
                scope: c.memory.scope,
                mem_type: c.memory.mem_type,
                authority: c.memory.authority,
                description: c.memory.description,
                stale: c.memory.stale,
                last_verified_at: c.memory.last_verified_at,
                body: c.fits.then_some(c.memory.body),
            })
            .collect();
        Ok(ProjectMemories {
            listed,
            total,
            over_cap,
        })
    }

    /// The memories to deliver to `actor` on a surface: the standing owner
    /// rules, then what matches the task, or without a task the rest, up to
    /// the caps.
    pub async fn memory_context(
        &self,
        actor: &Actor,
        q: &MemoryContextQuery,
    ) -> Result<MemoryContext> {
        let refuse = |why: &str| Err(Error::Invalid(why.into()));
        let repo = q.repo.as_deref().map(normalize_repo).transpose()?;
        let mut tx = self.pool.begin().await?;
        let now = self.clock.now();
        let (project, task) = match (q.surface, &q.task) {
            (MemorySurface::Sync, Some(_)) => {
                return refuse("surface sync takes no task");
            }
            (MemorySurface::Sync, None) => {
                let project = match (&q.project, &repo) {
                    (Some(key), _) => {
                        let p = find_project(&mut tx, actor, key).await?;
                        refuse_merged(&mut tx, &p.id).await?;
                        project_places(&mut tx, actor, Some(&p.id)).await?.pop()
                    }
                    (None, Some(repo)) => {
                        let mut with = project_places(&mut tx, actor, None).await?;
                        with.retain(|p| p.place.repos.contains(repo));
                        if with.len() > 1 {
                            let keys: Vec<&str> = with.iter().map(|p| p.key.as_str()).collect();
                            return Err(Error::Conflict(format!(
                                "repository {repo} belongs to more than one project; pass \
                                 project, one of: {}",
                                keys.join(", ")
                            )));
                        }
                        with.pop()
                    }
                    (None, None) => return refuse("surface sync requires project or repo"),
                };
                let project = project.ok_or_else(|| {
                    let repo = repo.as_deref().unwrap_or("");
                    Error::NotFound(format!("a project with repository {repo:?}"))
                })?;
                (project, None)
            }
            (_, None) => return refuse("surface pickup and dispatch require task"),
            (_, Some(_)) if q.project.is_some() => {
                return refuse("project is for surface sync; a task is in one project");
            }
            (_, Some(reference)) => {
                let task = find_task(&mut tx, actor, reference).await?;
                let project = project_places(&mut tx, actor, Some(&task.project_id))
                    .await?
                    .pop()
                    .ok_or_else(|| Error::NotFound(format!("project {:?}", task.project)))?;
                (project, Some(task))
            }
        };
        let repo_norm = repo.or(project.repo);
        let place = Place {
            repos: repo_norm.iter().cloned().collect(),
            ..project.place
        };
        let of_user = match q.surface {
            MemorySurface::Dispatch => OfUser::OwnerRules,
            MemorySurface::Pickup | MemorySurface::Sync => OfUser::All,
        };
        // The dispatcher calls this with the worker's token and records what
        // the worker would have got, so the selection is made all the same.
        let hidden = suppressed(&mut tx, actor, now).await?;
        let memories = applicable(&mut tx, actor, &place, of_user, now).await?;
        let scores = match &task {
            None => None,
            Some(task) => {
                // Only the task's current handoff, as in `get_task`.
                let handoff: Option<String> = sqlx::query_scalar(
                    "SELECT body FROM handoffs WHERE task_id = ? AND group_id IS NULL \
                     ORDER BY created_at DESC, id DESC LIMIT 1",
                )
                .bind(&task.id)
                .fetch_optional(&mut *tx)
                .await?;
                let terms = task_terms(task, handoff.as_deref());
                let mut scores = HashMap::new();
                if let Some(fts) = knowledge_fts_query(&terms) {
                    // The weights cover every column, so `memory_id` takes
                    // one too. SQLite's score is smaller for a better match.
                    let mut qb = QueryBuilder::<Sqlite>::new(
                        "SELECT m.id, -bm25(memories_fts, 0.0, 2.0, 1.0) FROM memories_fts \
                         JOIN memories m ON m.id = memories_fts.memory_id \
                         WHERE m.status = 'active' AND memories_fts MATCH ",
                    );
                    qb.push_bind(fts);
                    place.push(&mut qb, of_user);
                    push_memory_visible(&mut qb, actor);
                    let rows: Vec<(String, f64)> = qb.build_query_as().fetch_all(&mut *tx).await?;
                    scores.extend(rows);
                }
                Some(scores)
            }
        };
        let chosen = choose(
            memories,
            scores.as_ref(),
            Caps::new(q.max_bytes, q.max_items),
        )?;

        let omitted: Vec<&Chosen> = chosen.iter().filter(|c| !c.fits).collect();
        let omitted_count = omitted.len();
        let omitted_owner_rule_ids: Vec<String> = omitted
            .iter()
            .filter(|c| c.tier == 1)
            .map(|c| c.memory.id.clone())
            .collect();
        let mut version = format!(
            "{hidden} {omitted_count} {}",
            omitted_owner_rule_ids.join(" ")
        );
        let (mut owner_rules, mut agent_memories) = (Vec::new(), Vec::new());
        for (position, c) in chosen.iter().filter(|c| c.fits).enumerate() {
            let mut m = deliver(&c.memory, position, c.tier)?;
            debug_assert_eq!(m.bytes, c.bytes);
            if hidden {
                m.text = None;
            }
            // `stale` changes with time alone, and a task's order with the
            // task.
            version.push_str(&format!("\n{} {} {}", m.id, c.memory.updated_at, m.stale));
            match m.authority {
                MemoryAuthority::Owner => owner_rules.push(m),
                MemoryAuthority::Agent => agent_memories.push(m),
            }
        }
        Ok(MemoryContext {
            project: project.key,
            customer: project.customer,
            repo_norm,
            max_prompt_sources: MAX_PROMPT_SOURCES,
            owner_rules,
            agent_memories,
            omitted_owner_rule_ids,
            omitted_count,
            suppressed: hidden,
            etag: sha256_hex(&version),
        })
    }
}
