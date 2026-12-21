//! Shared memories: write, review and read. See docs/memory.md Sections 2 to
//! 4 for the rules, and docs/design.md, "Shared memory: service".
//!
//! Each method makes its checks and its change in one transaction, and reads
//! the actor's kind and intake settings there, so a worker whose
//! `can_accept` was cleared after it authenticated is refused.

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use sqlx::{QueryBuilder, Sqlite, SqliteConnection};

use super::memory_conflicts::{Conflicts, Except, recorded_reason};
use super::memory_lint::{Identifier, SearchText, check_text, has_injection_phrase};
use super::projects::{find_customer, find_project, refuse_merged};
use super::tasks::{fetch_task, find_task};
use super::{Service, new_id, push_visible};
use crate::error::{Error, Result};
use crate::model::{
    Actor, INTAKE_TRUSTED, Memory, MemoryAck, MemoryAuthority, MemoryDetail, MemoryEvent,
    MemoryLink, MemoryReviewAck, MemoryScope, MemorySourceKind, MemoryType, Task, ts,
};

const MAX_DESCRIPTION: usize = 160;
const MAX_BODY: usize = 4096;
const MAX_SOURCE_REF: usize = 256;
const MAX_REPO: usize = 256;
const MAX_MODEL: usize = 256;
pub(super) const MAX_REASON: usize = 1024;
/// How many proposed memories of one worker or held actor may wait for a
/// reviewer.
const MAX_OPEN_PROPOSALS: i64 = 20;
/// Keeps `reverify_after_days * 86_400_000` far from overflow.
const MAX_REVERIFY_DAYS: i64 = 3650;

/// For how many days a memory of each type stays fresh without its own
/// `reverify_after_days`.
const FRESH_DAYS: [(MemoryType, i64); 4] = [
    (MemoryType::Project, 30),
    (MemoryType::Reference, 60),
    (MemoryType::Feedback, 180),
    (MemoryType::User, 365),
];

/// Follows `SELECT` and the expression of [`push_stale`].
pub(super) const MEMORY_SELECT: &str = " AS stale, m.id, m.scope, m.user_id, m.customer_id, m.project_id, \
    c.slug AS customer, p.key AS project, m.repo_norm AS repo, m.mem_type, m.authority, m.status, \
    m.description, m.body, m.source_kind, m.source_ref, m.source_task_id, \
    m.expires_with_source_task, m.tainted, an.display AS author, m.author_model, m.created_at, \
    m.updated_at, m.last_verified_at, vn.display AS verified_by, m.reverify_after_days, \
    m.needs_verification, m.stale_reason, m.supersedes_id, m.superseded_by, m.retracted_reason, \
    rn.display AS retracted_by, m.retracted_at \
    FROM memories m \
    LEFT JOIN customers c ON c.id = m.customer_id \
    LEFT JOIN projects p ON p.id = m.project_id \
    JOIN actor_names an ON an.id = m.author_actor_id \
    JOIN actor_names vn ON vn.id = m.verified_by_actor_id \
    LEFT JOIN actor_names rn ON rn.id = m.retracted_by_actor_id \
    WHERE 1=1";

/// Whether the memory `m` is stale at `now`: it is active, and was flagged or
/// was last verified too long ago.
pub(super) fn push_stale(qb: &mut QueryBuilder<Sqlite>, now: i64) {
    qb.push("(m.status = 'active' AND (m.needs_verification = 1 OR ")
        .push_bind(now)
        .push(" - m.last_verified_at > 86400000 * COALESCE(m.reverify_after_days, CASE m.mem_type");
    for (mem_type, days) in FRESH_DAYS {
        qb.push(format!(" WHEN '{}' THEN {days}", mem_type.as_str()));
    }
    qb.push(" END)))");
}

/// When the stale memory `m` became so: when it was flagged, or when it was
/// last verified too long ago, whichever is known to be first. `updated_at`
/// stands for the time of the flag.
pub(super) fn stale_since(m: &Memory) -> i64 {
    let days = m.reverify_after_days.unwrap_or_else(|| {
        let of_type = FRESH_DAYS.iter().find(|(t, _)| t.as_str() == m.mem_type);
        of_type.map_or(0, |(_, days)| *days)
    });
    let aged = m.last_verified_at + days * 86_400_000;
    match m.needs_verification {
        true => aged.min(m.updated_at),
        false => aged,
    }
}

/// Where a memory applies, as a reader names it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct MemoryTarget {
    pub(super) project: Option<String>,
    customer: Option<String>,
    repo: Option<String>,
}

impl MemoryTarget {
    /// Of a `user`-scoped memory, only its user can see it, so the target
    /// names nobody.
    pub(super) fn of(m: &Memory) -> Self {
        Self::from_parts(m.project.clone(), m.customer.clone(), m.repo.clone())
    }

    pub(super) fn from_parts(
        project: Option<String>,
        customer: Option<String>,
        repo: Option<String>,
    ) -> Self {
        Self {
            project,
            customer,
            repo,
        }
    }
}

impl std::fmt::Display for MemoryTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.project, &self.repo, &self.customer) {
            (Some(project), _, _) => write!(f, "project {project}"),
            (None, Some(repo), Some(customer)) => {
                write!(f, "repository {repo} of customer {customer}")
            }
            (None, _, Some(customer)) => write!(f, "customer {customer}"),
            (None, _, None) => write!(f, "you, in every customer"),
        }
    }
}

/// How a request reached the service. Recorded on `memory_activated`, for
/// the audit notice of docs/memory.md Section 3.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MemoryRoute {
    #[default]
    Api,
    /// `autobahn-admin` on the server host.
    Admin,
}

impl MemoryRoute {
    fn as_str(self) -> &'static str {
        match self {
            MemoryRoute::Api => "api",
            MemoryRoute::Admin => "autobahn-admin",
        }
    }
}

/// The arguments of [`Service::write_memory`].
#[derive(Debug, Clone)]
pub struct NewMemory {
    pub scope: MemoryScope,
    /// Customer slug. Required at `customer` and `repository` scope, refused
    /// at the others.
    pub customer: Option<String>,
    /// Project key, current or former. Required at `project` scope, refused
    /// at the others.
    pub project: Option<String>,
    /// Clone URL or `owner/name`. Required at `repository` scope, refused at
    /// the others.
    pub repo: Option<String>,
    pub mem_type: MemoryType,
    /// Default: `owner` for a human actor, `agent` for an agent.
    pub authority: Option<MemoryAuthority>,
    pub description: String,
    pub body: String,
    pub source_kind: MemorySourceKind,
    /// A task reference when `source_kind` is `task`.
    pub source_ref: String,
    /// The task the memory came from, when `source_kind` is not `task`.
    pub task: Option<String>,
    pub expires_with_source_task: bool,
    /// Model of the agent that wrote it.
    pub model: Option<String>,
    pub reverify_after_days: Option<i64>,
    /// The active memory this one replaces.
    pub supersedes_id: Option<String>,
    /// Required to replace an `owner` memory.
    pub confirm_supersede_owner: bool,
    /// Write it although it is nearly the same as an active memory. With
    /// `distinct_reason`, also although it seems to contradict one or repeats
    /// a retracted one.
    pub allow_similar: bool,
    /// Why both memories hold, such as "staging, not production". Needs
    /// `allow_similar`.
    pub distinct_reason: Option<String>,
    pub route: MemoryRoute,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemoryReviewAction {
    /// Activate a proposed memory.
    Accept,
    /// Remove an active memory, or decline a proposed one.
    Retract,
    /// Confirm that an active memory still holds.
    Verify,
    /// Mark an active memory as possibly outdated. It stays active.
    FlagStale,
}

impl MemoryReviewAction {
    fn as_str(self) -> &'static str {
        match self {
            MemoryReviewAction::Accept => "accept",
            MemoryReviewAction::Retract => "retract",
            MemoryReviewAction::Verify => "verify",
            MemoryReviewAction::FlagStale => "flag_stale",
        }
    }
}

/// The arguments of [`Service::review_memory`].
#[derive(Debug, Clone)]
pub struct MemoryReview {
    pub id: String,
    pub action: MemoryReviewAction,
    /// `updated_at` as `get_memory` returned it (RFC 3339), checked to the
    /// second. Required for `accept`; checked on the others when given.
    pub updated_at: Option<String>,
    /// Required for `retract` and `flag_stale`, refused for the others.
    pub reason: Option<String>,
    // The rest are for `accept`: most change the memory as it is accepted.
    pub scope: Option<MemoryScope>,
    pub customer: Option<String>,
    pub project: Option<String>,
    pub repo: Option<String>,
    pub mem_type: Option<MemoryType>,
    pub authority: Option<MemoryAuthority>,
    pub description: Option<String>,
    pub body: Option<String>,
    pub reverify_after_days: Option<i64>,
    pub expires_with_source_task: Option<bool>,
    /// Required to accept a memory that replaces an `owner` memory.
    pub confirm_supersede_owner: bool,
    /// As in [`NewMemory`], for a conflict the author did not override or
    /// that a change made here creates.
    pub allow_similar: bool,
    pub distinct_reason: Option<String>,
    pub route: MemoryRoute,
}

impl MemoryReview {
    /// A review with no reason and no changes.
    pub fn new(id: &str, action: MemoryReviewAction) -> Self {
        Self {
            id: id.into(),
            action,
            updated_at: None,
            reason: None,
            scope: None,
            customer: None,
            project: None,
            repo: None,
            mem_type: None,
            authority: None,
            description: None,
            body: None,
            reverify_after_days: None,
            expires_with_source_task: None,
            confirm_supersede_owner: false,
            allow_similar: false,
            distinct_reason: None,
            route: MemoryRoute::default(),
        }
    }

    fn has_changes(&self) -> bool {
        self.retargets()
            || self.mem_type.is_some()
            || self.authority.is_some()
            || self.description.is_some()
            || self.body.is_some()
            || self.reverify_after_days.is_some()
            || self.expires_with_source_task.is_some()
            || self.confirm_supersede_owner
            || self.allow_similar
            || self.distinct_reason.is_some()
    }

    fn retargets(&self) -> bool {
        self.scope.is_some()
            || self.customer.is_some()
            || self.project.is_some()
            || self.repo.is_some()
    }
}

/// The actor tiers of docs/memory.md Section 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tier {
    /// A trusted, accepting person.
    Owner,
    /// A trusted, accepting agent: an interactive session or a lead.
    Lead,
    /// Trusted, but may not accept: a headless worker.
    Worker,
    Held,
}

impl Tier {
    pub(super) async fn read(conn: &mut SqliteConnection, actor: &Actor) -> Result<Self> {
        let row: Option<(String, String, bool)> =
            sqlx::query_as("SELECT kind, intake, can_accept FROM actors WHERE id = ?")
                .bind(&actor.id)
                .fetch_optional(conn)
                .await?;
        let Some((kind, intake, can_accept)) = row else {
            return Err(Error::Forbidden(format!(
                "{} cannot write memories",
                actor.display
            )));
        };
        Ok(if intake != INTAKE_TRUSTED {
            Tier::Held
        } else if !can_accept {
            Tier::Worker
        } else if kind == "human" {
            Tier::Owner
        } else {
            Tier::Lead
        })
    }
}

/// Where a memory applies, as stored.
pub(super) struct Target {
    pub(super) scope: MemoryScope,
    pub(super) user_id: Option<String>,
    pub(super) customer_id: Option<String>,
    pub(super) project_id: Option<String>,
    pub(super) repo_norm: Option<String>,
}

impl Target {
    /// Resolve the target `scope` and its arguments name, for a write.
    /// `repo` is already normalized. An argument the scope does not use is
    /// refused: ignoring it would store the memory somewhere the caller did
    /// not mean.
    async fn resolve(
        conn: &mut SqliteConnection,
        actor: &Actor,
        scope: MemoryScope,
        customer: Option<&str>,
        project: Option<&str>,
        repo: Option<String>,
    ) -> Result<Self> {
        let (wants_customer, wants_project, wants_repo) = match scope {
            MemoryScope::User => (false, false, false),
            MemoryScope::Customer => (true, false, false),
            MemoryScope::Project => (false, true, false),
            MemoryScope::Repository => (true, false, true),
        };
        for (name, given, wanted) in [
            ("customer", customer.is_some(), wants_customer),
            ("project", project.is_some(), wants_project),
            ("repo", repo.is_some(), wants_repo),
        ] {
            if given != wanted {
                return Err(Error::Invalid(format!(
                    "scope {} {} {name}",
                    scope.as_str(),
                    if wanted { "requires" } else { "does not take" }
                )));
            }
        }
        let mut target = Target {
            scope,
            user_id: None,
            customer_id: None,
            project_id: None,
            repo_norm: repo,
        };
        if scope == MemoryScope::User {
            target.user_id = Some(actor.user_id.clone());
        }
        if let Some(slug) = customer {
            target.customer_id = Some(find_customer(conn, actor, slug).await?.id);
        }
        if let Some(key) = project {
            let p = find_project(conn, actor, key).await?;
            refuse_merged(conn, &p.id).await?;
            target.customer_id = Some(p.customer_id);
            target.project_id = Some(p.id);
        }
        Ok(target)
    }

    fn of(m: &Memory) -> Result<Self> {
        Ok(Target {
            scope: stored(MemoryScope::parse, &m.scope)?,
            user_id: m.user_id.clone(),
            customer_id: m.customer_id.clone(),
            project_id: m.project_id.clone(),
            repo_norm: m.repo.clone(),
        })
    }

    /// The target of accepting `m` with the changes in `r`. What `r` leaves
    /// out is kept where the new scope still uses it.
    async fn of_review(
        conn: &mut SqliteConnection,
        actor: &Actor,
        m: &Memory,
        r: &MemoryReview,
    ) -> Result<Self> {
        let old = Self::of(m)?;
        if !r.retargets() {
            return Ok(old);
        }
        let scope = r.scope.unwrap_or(old.scope);
        let uses_customer = matches!(scope, MemoryScope::Customer | MemoryScope::Repository);
        let customer = r
            .customer
            .clone()
            .or_else(|| m.customer.clone().filter(|_| uses_customer));
        let project = r
            .project
            .clone()
            .or_else(|| m.project.clone().filter(|_| scope == MemoryScope::Project));
        let repo = match &r.repo {
            Some(repo) => Some(normalize_repo(repo)?),
            None => m.repo.clone().filter(|_| scope == MemoryScope::Repository),
        };
        let new = Self::resolve(
            conn,
            actor,
            scope,
            customer.as_deref(),
            project.as_deref(),
            repo,
        )
        .await?;
        // The text was written for the first customer's members.
        if old.customer_id.is_some()
            && new.customer_id.is_some()
            && old.customer_id != new.customer_id
        {
            return Err(Error::Invalid(
                "a review cannot move a memory to another customer; retract it, and write a new \
                 one for that customer if the fact holds there"
                    .into(),
            ));
        }
        Ok(new)
    }

    /// Whether a memory here may replace `old`.
    fn same_owner(&self, old: &Memory) -> bool {
        self.user_id == old.user_id && self.customer_id == old.customer_id
    }
}

/// Parse a value the schema's `CHECK` constrains.
pub(super) fn stored<T>(parse: fn(&str) -> Option<T>, text: &str) -> Result<T> {
    parse(text).ok_or_else(|| Error::Other(anyhow::anyhow!("unknown stored value {text:?}")))
}

pub(super) fn normalize_repo(raw: &str) -> Result<String> {
    let repo = autobahn_types::repo::normalize_project_repo(raw);
    check_text("repo", &repo, MAX_REPO, false)?;
    if !repo.contains('/') || repo.chars().any(char::is_whitespace) {
        return Err(Error::Invalid(
            "repo must be a clone URL or owner/name".into(),
        ));
    }
    Ok(repo)
}

/// The content rules that need no database: what a scope accepts, and the
/// size and characters of each text.
struct Content<'a> {
    scope: MemoryScope,
    mem_type: MemoryType,
    source_kind: MemorySourceKind,
    has_task: bool,
    expires_with_source_task: bool,
    reverify_after_days: Option<i64>,
    description: &'a str,
    body: &'a str,
}

impl Content<'_> {
    fn check(&self) -> Result<()> {
        let refuse = |why: &str| Err(Error::Invalid(why.into()));
        if self.scope == MemoryScope::User {
            if !matches!(self.mem_type, MemoryType::User | MemoryType::Feedback) {
                return refuse(
                    "scope user accepts only mem_type user or feedback; write a project fact or a \
                     reference at customer, project or repository scope",
                );
            }
            if self.has_task
                || matches!(
                    self.source_kind,
                    MemorySourceKind::Task
                        | MemorySourceKind::Handoff
                        | MemorySourceKind::Review
                        | MemorySourceKind::Doc
                )
            {
                return refuse(
                    "a user-scoped memory cannot come from a task, handoff, review or doc, which \
                     belong to one customer; write it at that customer's scope",
                );
            }
        }
        if self.expires_with_source_task && !self.has_task {
            return refuse("expires_with_source_task requires a source task");
        }
        if self
            .reverify_after_days
            .is_some_and(|d| !(1..=MAX_REVERIFY_DAYS).contains(&d))
        {
            return Err(Error::Invalid(format!(
                "reverify_after_days must be 1 to {MAX_REVERIFY_DAYS}"
            )));
        }
        check_text("description", self.description, MAX_DESCRIPTION, false)?;
        check_text("body", self.body, MAX_BODY, true)
    }
}

/// Restrict a query over memories `m` to those `actor` can see. A
/// user-scoped memory is seen by its own user only: an admin is not exempt.
pub(super) fn push_memory_visible(qb: &mut QueryBuilder<Sqlite>, actor: &Actor) {
    qb.push(" AND ((m.scope = 'user' AND m.user_id = ")
        .push_bind(actor.user_id.clone())
        .push(") OR (m.scope != 'user'");
    push_visible(qb, actor, "m.customer_id");
    qb.push("))");
}

/// Whether memories are hidden from `actor`: it holds a live lease taken with
/// `suppress_memories`, or, with a job token, that job does. Every method that
/// returns a memory's text must check this.
pub(super) async fn suppressed(
    conn: &mut SqliteConnection,
    actor: &Actor,
    now: i64,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM tasks WHERE lease_actor_id = ?1 \
         AND lease_suppress_memories = 1 AND lease_expires_at > ?2 \
         AND (?3 IS NULL OR lease_session_id = ?3))",
    )
    .bind(&actor.id)
    .bind(now)
    .bind(actor.token_job())
    .fetch_one(conn)
    .await?)
}

/// Answer as if no memory existed while they are hidden from `actor`.
async fn refuse_suppressed(
    conn: &mut SqliteConnection,
    actor: &Actor,
    id: &str,
    now: i64,
) -> Result<()> {
    match suppressed(conn, actor, now).await? {
        true => Err(Error::NotFound(format!("memory {id:?}"))),
        false => Ok(()),
    }
}

async fn find_visible(
    conn: &mut SqliteConnection,
    actor: &Actor,
    id: &str,
    now: i64,
) -> Result<Option<Memory>> {
    let mut qb = QueryBuilder::<Sqlite>::new("SELECT ");
    push_stale(&mut qb, now);
    qb.push(MEMORY_SELECT)
        .push(" AND m.id = ")
        .push_bind(id.to_string());
    push_memory_visible(&mut qb, actor);
    Ok(qb.build_query_as().fetch_optional(conn).await?)
}

/// The memory, or the same `NotFound` for one that is hidden from `actor` as
/// for one that does not exist.
async fn fetch_visible(
    conn: &mut SqliteConnection,
    actor: &Actor,
    id: &str,
    now: i64,
) -> Result<Memory> {
    find_visible(conn, actor, id, now)
        .await?
        .ok_or_else(|| Error::NotFound(format!("memory {id:?}")))
}

/// Refuse `fields` (name, text) if one names a customer other than the
/// target's; at `user` scope, any customer. Only customers `actor` can see
/// are checked, so the error discloses none that are hidden. Advisory: text
/// that describes a customer without naming it passes.
async fn check_identifiers(
    conn: &mut SqliteConnection,
    actor: &Actor,
    target: &Target,
    fields: &[(&str, &str)],
) -> Result<()> {
    let mut qb =
        QueryBuilder::<Sqlite>::new("SELECT c.id, c.slug, c.name FROM customers c WHERE 1=1");
    push_visible(&mut qb, actor, "c.id");
    let customers: Vec<(String, String, String)> =
        qb.build_query_as().fetch_all(&mut *conn).await?;
    // Includes projects merged into another. Their former keys belong to the
    // destination now, which has the same customer; their repositories are
    // still on their own rows.
    let mut qb = QueryBuilder::<Sqlite>::new(
        "SELECT p.customer_id, p.key, p.repo, p.repos, \
         (SELECT json_group_array(a.key) FROM project_key_aliases a WHERE a.project_id = p.id) \
         FROM projects p WHERE 1=1",
    );
    push_visible(&mut qb, actor, "p.customer_id");
    type ProjectNames = (
        String,
        String,
        Option<String>,
        sqlx::types::Json<Vec<String>>,
        sqlx::types::Json<Vec<String>>,
    );
    let projects: Vec<ProjectNames> = qb.build_query_as().fetch_all(&mut *conn).await?;

    // (customer id, what the identifier is, identifier)
    let mut names: Vec<(&str, String, Identifier)> = Vec::new();
    for (id, slug, name) in &customers {
        for text in [slug, name] {
            names.push((id, "its name".into(), Identifier::word(text)));
        }
    }
    for (customer, key, repo, repos, aliases) in &projects {
        for k in std::iter::once(key).chain(&aliases.0) {
            names.push((
                customer,
                format!("project {key}"),
                Identifier::Key(k.clone()),
            ));
        }
        for r in repo.iter().chain(&repos.0) {
            let norm = autobahn_types::repo::normalize_project_repo(r);
            for ident in Identifier::of_repo(&norm) {
                names.push((customer, format!("a repository of project {key}"), ident));
            }
        }
    }
    // A name the target customer also has discloses nothing: two customers
    // can share an upstream repository or a display name.
    let own: Vec<String> = names
        .iter()
        .filter(|(c, _, _)| target.customer_id.as_deref() == Some(c))
        .map(|(_, _, i)| i.text().to_lowercase())
        .collect();
    let texts: Vec<(&str, SearchText)> = fields
        .iter()
        .map(|(field, text)| (*field, SearchText::new(text)))
        .collect();
    for (customer, what, ident) in &names {
        if target.customer_id.as_deref() == Some(customer)
            || own.contains(&ident.text().to_lowercase())
        {
            continue;
        }
        if let Some((field, _)) = texts.iter().find(|(_, t)| t.names(ident)) {
            let slug = customers
                .iter()
                .find(|(id, _, _)| id == customer)
                .map_or("", |(_, slug, _)| slug);
            return Err(Error::Invalid(format!(
                "{field} names customer {slug} ({what}: {:?}); write it at that customer's scope \
                 instead, or take the name out",
                ident.text()
            )));
        }
    }
    Ok(())
}

/// Check that a memory at `target` may replace `old_id`, and return the
/// replaced memory. The checks on who may replace it are in
/// [`check_replace_owner`], which applies once the new memory is activated.
async fn check_replaced(
    conn: &mut SqliteConnection,
    actor: &Actor,
    target: &Target,
    old_id: &str,
    now: i64,
) -> Result<Memory> {
    let old = fetch_visible(conn, actor, old_id, now).await?;
    if !target.same_owner(&old) {
        return Err(Error::Invalid(format!(
            "memory {old_id} belongs to another customer, or to a user rather than a customer; a \
             replacement must belong to the same one"
        )));
    }
    match (old.status.as_str(), &old.superseded_by) {
        ("active", _) => Ok(old),
        (_, Some(by)) => Err(Error::Conflict(format!(
            "memory {old_id} was already superseded by {by}; read that one and replace it instead"
        ))),
        (status, None) => Err(Error::Conflict(format!(
            "memory {old_id} is {status}; only an active memory can be replaced"
        ))),
    }
}

/// Who may activate a replacement of `old`, whose text is left out of the
/// refusal when memories are `hidden`.
fn check_replace_owner(tier: Tier, old: &Memory, confirmed: bool, hidden: bool) -> Result<()> {
    if old.authority != MemoryAuthority::Owner.as_str() {
        return Ok(());
    }
    if tier != Tier::Owner {
        return Err(Error::Forbidden(
            "replacing an owner memory requires a human actor".into(),
        ));
    }
    if !confirmed {
        let text = match hidden {
            true => String::new(),
            false => format!(": {:?}: {:?}", old.description, old.body),
        };
        return Err(Error::Conflict(format!(
            "memory {} is an owner rule by {}{text}; pass confirm_supersede_owner to replace it",
            old.id, old.author
        )));
    }
    Ok(())
}

/// Mark `old_id` replaced by `new_id`, which must be active already: a
/// trigger refuses a proposed replacement.
async fn supersede(
    conn: &mut SqliteConnection,
    actor: &Actor,
    old_id: &str,
    new_id: &str,
    now: i64,
) -> Result<()> {
    sqlx::query(
        "UPDATE memories SET status = 'superseded', superseded_by = ?, \
         updated_at = MAX(updated_at, ?) WHERE id = ?",
    )
    .bind(new_id)
    .bind(now)
    .bind(old_id)
    .execute(&mut *conn)
    .await?;
    record(
        conn,
        actor,
        old_id,
        "memory_superseded",
        json!({ "superseded_by": new_id }),
        now,
    )
    .await
}

/// Append to `memory_events`. `data` holds ids, flags and field names: an
/// accepted memory can change scope, and its events go with it. The one text
/// in it is a `distinct_reason`, which the identifier check covers when the
/// memory is written and again when it is accepted.
pub(super) async fn record(
    conn: &mut SqliteConnection,
    actor: &Actor,
    memory_id: &str,
    kind: &str,
    data: serde_json::Value,
    now: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO memory_events (memory_id, at, actor_id, kind, data) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(memory_id)
    .bind(now)
    .bind(&actor.id)
    .bind(kind)
    .bind(data.to_string())
    .execute(conn)
    .await?;
    Ok(())
}

async fn insert_fts(conn: &mut SqliteConnection, id: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO memories_fts (memory_id, description, body) \
         SELECT id, description, body FROM memories WHERE id = ?",
    )
    .bind(id)
    .execute(conn)
    .await?;
    Ok(())
}

async fn reindex_fts(conn: &mut SqliteConnection, id: &str) -> Result<()> {
    sqlx::query("DELETE FROM memories_fts WHERE memory_id = ?")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    insert_fts(conn, id).await
}

fn refuse_tier(tier: Tier, n: &NewMemory, authority: MemoryAuthority) -> Result<()> {
    let who = match tier {
        Tier::Owner | Tier::Lead => return Ok(()),
        Tier::Worker => "a worker actor",
        Tier::Held => "a held actor",
    };
    let what = if n.scope == MemoryScope::User {
        "a user-scoped memory"
    } else if authority == MemoryAuthority::Owner {
        "an owner memory"
    } else if n.mem_type == MemoryType::User {
        "a memory of type user"
    } else if tier == Tier::Held && n.mem_type == MemoryType::Feedback {
        "a memory of type feedback"
    } else {
        return Ok(());
    };
    Err(Error::Forbidden(format!("{who} cannot write {what}")))
}

/// Refuse a review by `tier` that `what` ("activating", "retracting")
/// requires a person for.
fn refuse_agent(tier: Tier, what: &str, user_scope: bool, owner: bool) -> Result<()> {
    if tier == Tier::Owner || !(user_scope || owner) {
        return Ok(());
    }
    let which = if user_scope {
        "a user-scoped memory"
    } else {
        "an owner memory"
    };
    Err(Error::Forbidden(format!(
        "{what} {which} requires a human actor"
    )))
}

/// The guard of `accept_task`: the caller read the memory as it is now.
fn check_unchanged(m: &Memory, updated_at: &str) -> Result<()> {
    let read = chrono::DateTime::parse_from_rfc3339(updated_at)
        .map_err(|e| {
            Error::Invalid(format!(
                "updated_at must be the memory's updated_at as you read it (RFC 3339): {e}"
            ))
        })?
        .timestamp_millis();
    if m.updated_at.div_euclid(1000) != read.div_euclid(1000) {
        return Err(Error::Conflict(format!(
            "memory {} changed since you read it (updated_at is {}, you read {}); read it again \
             with get_memory and review what it says now",
            m.id,
            ts::fmt(m.updated_at),
            ts::fmt(read)
        )));
    }
    Ok(())
}

/// The override arguments: a reason, trimmed and checked, only together with
/// `allow_similar`.
fn check_distinct_reason(allow_similar: bool, reason: Option<&str>) -> Result<Option<&str>> {
    let Some(reason) = reason.map(str::trim) else {
        return Ok(None);
    };
    if !allow_similar {
        return Err(Error::Invalid(
            "distinct_reason requires allow_similar".into(),
        ));
    }
    check_text("distinct_reason", reason, MAX_REASON, true)?;
    Ok(Some(reason))
}

fn is_closed(task: &Task) -> bool {
    matches!(task.state.as_str(), "done" | "canceled")
}

/// Mark the active memories that expire with `task` as stale, if it was moved
/// from the state `before` to a closed one. Call this from every method that
/// can move a task to `done` or `canceled`.
pub(super) async fn source_task_closed(
    conn: &mut SqliteConnection,
    actor: &Actor,
    before: &str,
    task: &Task,
    now: i64,
) -> Result<()> {
    if !is_closed(task) || before == task.state {
        return Ok(());
    }
    // One that is flagged already keeps its reason.
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM memories WHERE source_task_id = ? AND expires_with_source_task = 1 \
         AND status = 'active' AND needs_verification = 0 ORDER BY id",
    )
    .bind(&task.id)
    .fetch_all(&mut *conn)
    .await?;
    for id in ids {
        expire(conn, actor, &id, task, now).await?;
    }
    Ok(())
}

/// Mark `id` as stale because its source task `task` is closed.
async fn expire(
    conn: &mut SqliteConnection,
    actor: &Actor,
    id: &str,
    task: &Task,
    now: i64,
) -> Result<()> {
    let reason = format!("source task {} moved to {}", task.reference, task.state);
    flag(conn, id, &reason, now).await?;
    let data = json!({ "source_task_state": task.state });
    record(conn, actor, id, "memory_flagged_stale", data, now).await
}

async fn flag(conn: &mut SqliteConnection, id: &str, reason: &str, now: i64) -> Result<()> {
    sqlx::query(
        "UPDATE memories SET needs_verification = 1, stale_reason = ?, \
         updated_at = MAX(updated_at, ?) WHERE id = ?",
    )
    .bind(reason)
    .bind(now)
    .bind(id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Refuse `action`, which is for active memories only.
fn refuse_inactive(m: &Memory, action: MemoryReviewAction) -> Result<()> {
    let hint = match (m.status.as_str(), &m.superseded_by) {
        ("active", _) => return Ok(()),
        ("proposed", _) => "; accept or retract it".into(),
        (_, Some(by)) => format!(" by {by}"),
        _ => String::new(),
    };
    Err(Error::Conflict(format!(
        "memory {} is {}{hint}; {} is for an active memory",
        m.id,
        m.status,
        action.as_str()
    )))
}

async fn verify_memory(
    conn: &mut SqliteConnection,
    actor: &Actor,
    tier: Tier,
    m: &Memory,
    r: &MemoryReview,
    now: i64,
) -> Result<()> {
    refuse_agent(
        tier,
        "verifying",
        m.scope == MemoryScope::User.as_str(),
        m.authority == MemoryAuthority::Owner.as_str(),
    )?;
    if r.reason.is_some() || r.has_changes() {
        return Err(Error::Invalid(
            "verify takes no reason and no changes; to change an active memory, write a \
             replacement with supersedes_id"
                .into(),
        ));
    }
    refuse_inactive(m, r.action)?;
    if let Some(updated_at) = &r.updated_at {
        check_unchanged(m, updated_at)?;
    }
    sqlx::query(
        "UPDATE memories SET last_verified_at = ?, verified_by_actor_id = ?, \
         needs_verification = 0, stale_reason = NULL, updated_at = MAX(updated_at, ?) \
         WHERE id = ?",
    )
    .bind(now)
    .bind(&actor.id)
    .bind(now)
    .bind(&m.id)
    .execute(&mut *conn)
    .await?;
    let data = json!({ "was_stale": m.stale });
    record(conn, actor, &m.id, "memory_verified", data, now).await
}

/// Open to an agent for an `owner` or `user`-scoped memory too: it only asks
/// for a check.
async fn flag_stale_memory(
    conn: &mut SqliteConnection,
    actor: &Actor,
    m: &Memory,
    r: &MemoryReview,
    now: i64,
) -> Result<()> {
    if r.has_changes() {
        return Err(Error::Invalid(
            "flag_stale takes a reason only; the other fields are for accept".into(),
        ));
    }
    refuse_inactive(m, r.action)?;
    if let Some(updated_at) = &r.updated_at {
        check_unchanged(m, updated_at)?;
    }
    let reason = r.reason.as_deref().unwrap_or("").trim();
    check_text("reason", reason, MAX_REASON, true)?;
    // The reason is delivered with the memory: at `user` scope in every
    // customer, and nobody reviews it first.
    if has_injection_phrase(reason) {
        return Err(Error::Invalid(
            "reason has a phrase that reads as an instruction override; describe what changed \
             without it"
                .into(),
        ));
    }
    check_identifiers(conn, actor, &Target::of(m)?, &[("reason", reason)]).await?;
    flag(conn, &m.id, reason, now).await?;
    record(conn, actor, &m.id, "memory_flagged_stale", json!({}), now).await
}

impl Service {
    /// Create a memory. It is `active` at once when a person writes it, or a
    /// trusted accepting agent writes an untainted `agent` memory outside
    /// `user` scope that does not replace an `owner` one. Otherwise it is
    /// `proposed` until [`Service::review_memory`] accepts it. Refused when it
    /// is nearly the same as another memory, seems to contradict one or
    /// repeats a retracted one, unless the caller overrides that.
    pub async fn write_memory(&self, actor: &Actor, new: NewMemory) -> Result<MemoryAck> {
        let description = new.description.trim();
        Content {
            scope: new.scope,
            mem_type: new.mem_type,
            source_kind: new.source_kind,
            has_task: new.task.is_some() || new.source_kind == MemorySourceKind::Task,
            expires_with_source_task: new.expires_with_source_task,
            reverify_after_days: new.reverify_after_days,
            description,
            body: &new.body,
        }
        .check()?;
        check_text("source_ref", &new.source_ref, MAX_SOURCE_REF, false)?;
        if let Some(model) = &new.model {
            check_text("model", model, MAX_MODEL, false)?;
        }
        let distinct = check_distinct_reason(new.allow_similar, new.distinct_reason.as_deref())?;
        let repo = new.repo.as_deref().map(normalize_repo).transpose()?;
        let is_agent = actor.kind != "human";
        let authority = new.authority.unwrap_or(if is_agent {
            MemoryAuthority::Agent
        } else {
            MemoryAuthority::Owner
        });

        let mut tx = self.write_tx().await?;
        let now = self.clock.now();
        let tier = Tier::read(&mut tx, actor).await?;
        refuse_tier(tier, &new, authority)?;
        let target = Target::resolve(
            &mut tx,
            actor,
            new.scope,
            new.customer.as_deref(),
            new.project.as_deref(),
            repo,
        )
        .await?;

        let mut source_ref = new.source_ref.trim().to_string();
        let mut source_task_id = None;
        if new.source_kind == MemorySourceKind::Task {
            let t = find_task(&mut tx, actor, &source_ref).await?;
            actor.check_job_task(&t)?;
            // The task's present ref: its project may have been renamed or
            // merged since the caller's was current.
            source_ref = t.reference.clone();
            source_task_id = Some(t);
        }
        if let Some(reference) = &new.task {
            let t = find_task(&mut tx, actor, reference).await?;
            actor.check_job_task(&t)?;
            if source_task_id.as_ref().is_some_and(|s| s.id != t.id) {
                return Err(Error::Invalid(
                    "task and source_ref name different tasks".into(),
                ));
            }
            source_task_id = Some(t);
        }
        if let Some(t) = &source_task_id
            && target.customer_id.as_ref() != Some(&t.customer_id)
        {
            let slug = |id: Option<String>| {
                sqlx::query_scalar::<_, String>("SELECT slug FROM customers WHERE id = ?").bind(id)
            };
            let of_task = slug(Some(t.customer_id.clone()))
                .fetch_one(&mut *tx)
                .await?;
            let of_target = slug(target.customer_id.clone()).fetch_one(&mut *tx).await?;
            return Err(Error::Invalid(format!(
                "source task {} belongs to customer {of_task}, not {of_target}",
                t.reference
            )));
        }
        check_identifiers(
            &mut tx,
            actor,
            &target,
            &[
                ("description", description),
                ("body", &new.body),
                ("source_ref", &source_ref),
                ("repo", target.repo_norm.as_deref().unwrap_or("")),
                ("distinct_reason", distinct.unwrap_or("")),
            ],
        )
        .await?;

        let replaced = match &new.supersedes_id {
            Some(id) => Some(check_replaced(&mut tx, actor, &target, id, now).await?),
            None => None,
        };
        let replaces_owner = replaced
            .as_ref()
            .is_some_and(|m| m.authority == MemoryAuthority::Owner.as_str());
        if replaces_owner && tier == Tier::Held {
            return Err(Error::Forbidden(
                "a held actor cannot propose a replacement for an owner memory".into(),
            ));
        }

        let except = Except {
            active: new.supersedes_id.iter().cloned().collect(),
            ..Except::default()
        };
        let hidden = suppressed(&mut tx, actor, now).await?;
        let conflicts =
            Conflicts::find(&mut tx, actor, &target, description, &new.body, &except).await?;
        conflicts.check(new.allow_similar, distinct, false, hidden)?;

        let phrase = [description, &new.body, distinct.unwrap_or("")]
            .into_iter()
            .any(has_injection_phrase);
        let tainted =
            tier == Tier::Held || phrase || (is_agent && new.source_kind == MemorySourceKind::Url);
        let active = match tier {
            Tier::Owner => true,
            Tier::Lead => {
                authority == MemoryAuthority::Agent
                    && new.scope != MemoryScope::User
                    && !tainted
                    && !replaces_owner
                    && !conflicts.matches_retracted()
            }
            Tier::Worker | Tier::Held => false,
        };
        if active && let Some(old) = &replaced {
            check_replace_owner(tier, old, new.confirm_supersede_owner, hidden)?;
        }
        if !active && matches!(tier, Tier::Worker | Tier::Held) {
            let open: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM memories WHERE author_actor_id = ? AND status = 'proposed'",
            )
            .bind(&actor.id)
            .fetch_one(&mut *tx)
            .await?;
            if open >= MAX_OPEN_PROPOSALS {
                return Err(Error::Conflict(format!(
                    "{} has {open} proposed memories waiting for a reviewer, the most it may \
                     have; a trusted actor accepts or retracts them with review_memory",
                    actor.display
                )));
            }
        }

        let id = new_id();
        sqlx::query(
            "INSERT INTO memories (id, scope, user_id, customer_id, project_id, repo_norm, \
             mem_type, authority, status, description, body, source_kind, source_ref, \
             source_task_id, expires_with_source_task, tainted, author_actor_id, author_model, \
             created_at, updated_at, last_verified_at, verified_by_actor_id, reverify_after_days, \
             supersedes_id) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(target.scope.as_str())
        .bind(&target.user_id)
        .bind(&target.customer_id)
        .bind(&target.project_id)
        .bind(&target.repo_norm)
        .bind(new.mem_type.as_str())
        .bind(authority.as_str())
        .bind(if active { "active" } else { "proposed" })
        .bind(description)
        .bind(&new.body)
        .bind(new.source_kind.as_str())
        .bind(&source_ref)
        .bind(source_task_id.as_ref().map(|t| &t.id))
        .bind(new.expires_with_source_task)
        .bind(tainted)
        .bind(&actor.id)
        .bind(&new.model)
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(&actor.id)
        .bind(new.reverify_after_days)
        .bind(&new.supersedes_id)
        .execute(&mut *tx)
        .await?;
        insert_fts(&mut tx, &id).await?;
        let mut data = serde_json::Map::new();
        if phrase {
            data.insert("injection_pattern_matched".into(), json!(true));
        }
        if replaces_owner {
            data.insert("supersedes_owner".into(), json!(true));
        }
        conflicts.record(distinct, &mut data);
        record(&mut tx, actor, &id, "memory_created", data.into(), now).await?;
        if active {
            let data = json!({ "route": new.route.as_str() });
            record(&mut tx, actor, &id, "memory_activated", data, now).await?;
            if let Some(old) = &replaced {
                supersede(&mut tx, actor, &old.id, &id, now).await?;
            }
            if new.expires_with_source_task
                && let Some(task) = source_task_id.as_ref().filter(|t| is_closed(t))
            {
                expire(&mut tx, actor, &id, task, now).await?;
            }
        }
        let m = fetch_visible(&mut tx, actor, &id, now).await?;
        tx.commit().await?;
        Ok(MemoryAck {
            id: m.id,
            scope: m.scope,
            customer: m.customer,
            project: m.project,
            repo: m.repo,
            mem_type: m.mem_type,
            authority: m.authority,
            status: m.status,
            description: m.description,
            tainted: m.tainted,
            supersedes_id: m.supersedes_id,
            updated_at: m.updated_at,
            possible_conflicts: match hidden {
                true => Vec::new(),
                false => conflicts.possible(),
            },
        })
    }

    /// Accept a proposed memory, optionally changing it, retract a proposed
    /// or active one, or verify or flag an active one. Needs a trusted
    /// accepting actor, and a person, except to flag, when the memory is, or
    /// would become, an `owner` or `user`-scoped one.
    pub async fn review_memory(
        &self,
        actor: &Actor,
        review: MemoryReview,
    ) -> Result<MemoryReviewAck> {
        let mut tx = self.write_tx().await?;
        let now = self.clock.now();
        let tier = Tier::read(&mut tx, actor).await?;
        if matches!(tier, Tier::Worker | Tier::Held) {
            return Err(Error::Forbidden(format!(
                "{} cannot review memories; a trusted actor that may accept tasks must",
                actor.display
            )));
        }
        refuse_suppressed(&mut tx, actor, &review.id, now).await?;
        let m = fetch_visible(&mut tx, actor, &review.id, now).await?;
        let mut superseded_id = None;
        let mut previously_superseded_id = None;
        match review.action {
            MemoryReviewAction::Accept => {
                superseded_id = Self::accept_memory(&mut tx, actor, tier, &m, &review, now).await?;
            }
            MemoryReviewAction::Retract => {
                previously_superseded_id =
                    Self::retract_memory(&mut tx, actor, tier, &m, &review, now).await?;
            }
            MemoryReviewAction::Verify => {
                verify_memory(&mut tx, actor, tier, &m, &review, now).await?;
            }
            MemoryReviewAction::FlagStale => {
                flag_stale_memory(&mut tx, actor, &m, &review, now).await?;
            }
        }
        let m = fetch_visible(&mut tx, actor, &review.id, now).await?;
        tx.commit().await?;
        Ok(MemoryReviewAck {
            id: m.id,
            status: m.status,
            scope: m.scope,
            customer: m.customer,
            project: m.project,
            repo: m.repo,
            authority: m.authority,
            last_verified_at: m.last_verified_at,
            needs_verification: m.needs_verification,
            superseded_id,
            previously_superseded_id,
            updated_at: m.updated_at,
        })
    }

    /// Returns the id of the memory `m` replaced, if it names one.
    async fn accept_memory(
        conn: &mut SqliteConnection,
        actor: &Actor,
        tier: Tier,
        m: &Memory,
        r: &MemoryReview,
        now: i64,
    ) -> Result<Option<String>> {
        let user = MemoryScope::User;
        let owner = MemoryAuthority::Owner;
        refuse_agent(
            tier,
            "activating",
            m.scope == user.as_str() || r.scope == Some(user),
            m.authority == owner.as_str() || r.authority == Some(owner),
        )?;
        if r.reason.is_some() {
            return Err(Error::Invalid(
                "reason is for retract or flag_stale only".into(),
            ));
        }
        if m.status != "proposed" {
            return Err(Error::Conflict(format!(
                "memory {} is {}, not proposed; nothing to accept",
                m.id, m.status
            )));
        }
        let updated_at = r.updated_at.as_deref().ok_or_else(|| {
            Error::Invalid("accept requires updated_at, as get_memory returned it".into())
        })?;
        check_unchanged(m, updated_at)?;

        let distinct = check_distinct_reason(r.allow_similar, r.distinct_reason.as_deref())?;

        let target = Target::of_review(conn, actor, m, r).await?;
        let mem_type = match r.mem_type {
            Some(t) => t,
            None => stored(MemoryType::parse, &m.mem_type)?,
        };
        let authority = match r.authority {
            Some(a) => a,
            None => stored(MemoryAuthority::parse, &m.authority)?,
        };
        let description = r.description.as_deref().unwrap_or(&m.description).trim();
        let body = r.body.as_deref().unwrap_or(&m.body);
        let expires = r
            .expires_with_source_task
            .unwrap_or(m.source.expires_with_source_task);
        let reverify = r.reverify_after_days.or(m.reverify_after_days);
        Content {
            scope: target.scope,
            mem_type,
            source_kind: stored(MemorySourceKind::parse, &m.source.kind)?,
            has_task: m.source.task_id.is_some(),
            expires_with_source_task: expires,
            reverify_after_days: reverify,
            description,
            body,
        }
        .check()?;
        let created: sqlx::types::Json<serde_json::Value> = sqlx::query_scalar(
            "SELECT data FROM memory_events WHERE memory_id = ? AND kind = 'memory_created'",
        )
        .bind(&m.id)
        .fetch_one(&mut *conn)
        .await?;
        // Also for an unchanged memory: the reviewer may see a customer its
        // author could not.
        check_identifiers(
            conn,
            actor,
            &target,
            &[
                ("description", description),
                ("body", body),
                ("source_ref", &m.source.reference),
                ("repo", target.repo_norm.as_deref().unwrap_or("")),
                ("distinct_reason", distinct.unwrap_or("")),
                (
                    "the distinct_reason it was written with",
                    recorded_reason(&created).unwrap_or(""),
                ),
            ],
        )
        .await?;
        let replaced = match &m.supersedes_id {
            Some(id) => {
                let old = check_replaced(conn, actor, &target, id, now).await?;
                check_replace_owner(tier, &old, r.confirm_supersede_owner, false)?;
                Some(old.id)
            }
            None => None,
        };

        // Also for an unchanged memory: proposals are not compared with each
        // other, so one accepted since may say the same. What the author
        // declared different counts only for the text they wrote.
        let mut except = if description == m.description && body == m.body {
            Except::overridden(&created)
        } else {
            Except::default()
        };
        except.active.extend(m.supersedes_id.clone());
        let conflicts = Conflicts::find(conn, actor, &target, description, body, &except).await?;
        conflicts.check(r.allow_similar, distinct, true, false)?;

        let phrase = [description, body, distinct.unwrap_or("")]
            .into_iter()
            .any(has_injection_phrase);
        sqlx::query(
            "UPDATE memories SET status = 'active', scope = ?, user_id = ?, customer_id = ?, \
             project_id = ?, repo_norm = ?, mem_type = ?, authority = ?, description = ?, \
             body = ?, expires_with_source_task = ?, reverify_after_days = ?, \
             tainted = MAX(tainted, ?), verified_by_actor_id = ?, last_verified_at = ?, \
             needs_verification = 0, stale_reason = NULL, updated_at = MAX(updated_at, ?) \
             WHERE id = ?",
        )
        .bind(target.scope.as_str())
        .bind(&target.user_id)
        .bind(&target.customer_id)
        .bind(&target.project_id)
        .bind(&target.repo_norm)
        .bind(mem_type.as_str())
        .bind(authority.as_str())
        .bind(description)
        .bind(body)
        .bind(expires)
        .bind(reverify)
        .bind(phrase)
        .bind(&actor.id)
        .bind(now)
        .bind(now)
        .bind(&m.id)
        .execute(&mut *conn)
        .await?;
        if description != m.description || body != m.body {
            reindex_fts(conn, &m.id).await?;
        }
        let changed: Vec<&str> = [
            ("scope", target.scope.as_str() != m.scope),
            (
                "target",
                target.customer_id != m.customer_id
                    || target.project_id != m.project_id
                    || target.repo_norm != m.repo,
            ),
            ("mem_type", mem_type.as_str() != m.mem_type),
            ("authority", authority.as_str() != m.authority),
            ("description", description != m.description),
            ("body", body != m.body),
            ("reverify_after_days", reverify != m.reverify_after_days),
            (
                "expires_with_source_task",
                expires != m.source.expires_with_source_task,
            ),
        ]
        .into_iter()
        .filter_map(|(field, differs)| differs.then_some(field))
        .collect();
        let mut data = serde_json::Map::new();
        data.insert("changed".into(), json!(changed));
        conflicts.record(distinct, &mut data);
        record(conn, actor, &m.id, "memory_accepted", data.into(), now).await?;
        let data = json!({ "route": r.route.as_str() });
        record(conn, actor, &m.id, "memory_activated", data, now).await?;
        if let Some(old) = &replaced {
            supersede(conn, actor, old, &m.id, now).await?;
        }
        // The task usually closes before its worker's proposals are reviewed.
        if expires && let Some(task) = &m.source.task_id {
            let task = fetch_task(conn, task).await?;
            if is_closed(&task) {
                expire(conn, actor, &m.id, &task, now).await?;
            }
        }
        Ok(replaced)
    }

    /// Returns the id of the memory `m` had replaced, if any. That one stays
    /// superseded: it may have been replaced because it was wrong too.
    async fn retract_memory(
        conn: &mut SqliteConnection,
        actor: &Actor,
        tier: Tier,
        m: &Memory,
        r: &MemoryReview,
        now: i64,
    ) -> Result<Option<String>> {
        refuse_agent(
            tier,
            "retracting",
            m.scope == MemoryScope::User.as_str(),
            m.authority == MemoryAuthority::Owner.as_str(),
        )?;
        if r.has_changes() {
            return Err(Error::Invalid(
                "retract takes a reason only; the other fields are for accept".into(),
            ));
        }
        if let Some(by) = &m.superseded_by {
            return Err(Error::Conflict(format!(
                "memory {} is already superseded by {by}; retract {by} instead if the current \
                 fact is wrong",
                m.id
            )));
        }
        if m.status == "retracted" {
            return Err(Error::Conflict(format!(
                "memory {} is already retracted",
                m.id
            )));
        }
        if let Some(updated_at) = &r.updated_at {
            check_unchanged(m, updated_at)?;
        }
        let reason = r.reason.as_deref().unwrap_or("").trim();
        check_text("reason", reason, MAX_REASON, true)?;
        // The customer's members read the reason. At user scope only its own
        // user does, and the customer is often why it is retracted.
        let target = Target::of(m)?;
        if target.scope != MemoryScope::User {
            check_identifiers(conn, actor, &target, &[("reason", reason)]).await?;
        }
        let previous: Option<String> =
            sqlx::query_scalar("SELECT id FROM memories WHERE superseded_by = ?")
                .bind(&m.id)
                .fetch_optional(&mut *conn)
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
        .bind(&m.id)
        .execute(&mut *conn)
        .await?;
        let data = json!({ "from": m.status, "previously_superseded_id": previous });
        record(conn, actor, &m.id, "memory_retracted", data, now).await?;
        Ok(previous)
    }

    /// One memory with its neighbours in the supersession chain and its
    /// history.
    pub async fn get_memory(&self, actor: &Actor, id: &str) -> Result<MemoryDetail> {
        let mut tx = self.pool.begin().await?;
        let now = self.clock.now();
        refuse_suppressed(&mut tx, actor, id, now).await?;
        let memory = fetch_visible(&mut tx, actor, id, now).await?;
        let mut qb = QueryBuilder::<Sqlite>::new(
            "WITH RECURSIVE chain (id, status, superseded_by) AS ( \
             SELECT id, status, superseded_by FROM memories WHERE id = ",
        );
        qb.push_bind(id.to_string()).push(
            " UNION SELECT m.id, m.status, m.superseded_by FROM chain \
             JOIN memories m ON m.id = chain.superseded_by WHERE 1=1",
        );
        push_memory_visible(&mut qb, actor);
        qb.push(") SELECT id FROM chain WHERE status = 'active'");
        let current_id: Option<String> = qb.build_query_scalar().fetch_optional(&mut *tx).await?;
        let mut links = [None, None];
        for (link, id) in links
            .iter_mut()
            .zip([&memory.supersedes_id, &memory.superseded_by])
        {
            if let Some(id) = id {
                *link = find_visible(&mut tx, actor, id, now)
                    .await?
                    .map(|m| MemoryLink {
                        id: m.id,
                        status: m.status,
                        authority: m.authority,
                        description: m.description,
                    });
            }
        }
        let [supersedes, replacement] = links;
        let events: Vec<MemoryEvent> = sqlx::query_as(
            "SELECT e.id, e.at, an.display AS actor, e.kind, e.data FROM memory_events e \
             LEFT JOIN actor_names an ON an.id = e.actor_id WHERE e.memory_id = ? ORDER BY e.id",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        Ok(MemoryDetail {
            memory,
            current_id,
            supersedes,
            replacement,
            events,
        })
    }
}
