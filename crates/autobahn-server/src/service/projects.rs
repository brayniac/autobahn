//! Customers and projects.

use std::collections::BTreeMap;

use serde_json::json;
use sqlx::{QueryBuilder, Sqlite, SqliteConnection};

use super::clients::{LeadSettingsUpdate, MAX_REQUIRED_TAGS, normalize_tags};
use super::{
    EventScope, OPEN_FLAG, OPEN_PROPOSED, Service, TaskFilter, new_id, push_visible,
    unique_to_conflict,
};
use crate::error::{Error, Result, after_commit};
use crate::model::{
    Actor, Customer, Inbox, Project, ProjectBrief, ProjectRename, ProjectStatus, Task, Workstream,
    WorkstreamTasks,
};

/// `open_tasks` leaves out open proposed tasks, which wait in the inbox.
pub(super) const PROJECT_SELECT: &str = concat!(
    "SELECT p.id, c.slug AS customer, p.key, p.name, p.summary, p.repo, p.repos, p.status, \
    (SELECT COUNT(*) FROM tasks t WHERE t.project_id = p.id AND t.state NOT IN ",
    closed_task_states!(),
    " AND t.proposed = 0) AS open_tasks, \
    p.created_at, p.updated_at, \
    COALESCE(p.training, c.training_opt_in) != 0 AS training, \
    CASE WHEN p.training IS NULL THEN 'customer' ELSE 'project' END AS training_source, \
    json_object('enabled', json(CASE WHEN p.lead_enabled THEN 'true' ELSE 'false' END), \
    'requires', json(p.lead_requires), \
    'allow_merge', json(CASE WHEN p.lead_allow_merge THEN 'true' ELSE 'false' END), \
    'allow_release', json(CASE WHEN p.lead_allow_release THEN 'true' ELSE 'false' END)) AS lead \
    FROM projects p JOIN customers c ON c.id = p.customer_id WHERE 1=1"
);

/// Push a condition matching the project whose current key, or one of whose
/// former keys (project_key_aliases), is `key`. `key` must be upper-case.
/// The rename keeps a key out of both tables at once, so at most one project
/// matches.
pub(crate) fn push_key_match(qb: &mut QueryBuilder<Sqlite>, key: &str) {
    qb.push("(p.key = ")
        .push_bind(key.to_string())
        .push(" OR p.id IN (SELECT project_id FROM project_key_aliases WHERE key = ")
        .push_bind(key.to_string())
        .push("))");
}

/// Refuse a write to a project that was merged into another. Called inside
/// the write transaction, because a merge can commit between a request's
/// `resolve_project` and its transaction. Follows `merged_into` to the last
/// project so a chain of merges names the live destination, not an
/// intermediate `<KEY>_MERGED` row.
pub(super) async fn refuse_merged(conn: &mut SqliteConnection, project_id: &str) -> Result<()> {
    let into: Option<(String, String)> = sqlx::query_as(
        "WITH RECURSIVE chain (id, key, merged_into) AS ( \
           SELECT d.id, d.key, d.merged_into \
           FROM projects p JOIN projects d ON d.id = p.merged_into \
           WHERE p.id = ?1 \
           UNION \
           SELECT d.id, d.key, d.merged_into \
           FROM chain c JOIN projects d ON d.id = c.merged_into) \
         SELECT (SELECT key FROM projects WHERE id = ?1), key \
         FROM chain WHERE merged_into IS NULL",
    )
    .bind(project_id)
    .fetch_optional(conn)
    .await?;
    match into {
        None => Ok(()),
        Some((key, into)) => Err(Error::Conflict(format!(
            "{key} was merged into {into} and takes no writes; send this again with project {into}"
        ))),
    }
}

/// Ids needed to scope a query or an event to a project.
#[derive(Debug, Clone)]
pub(crate) struct ProjectRef {
    pub id: String,
    pub customer_id: String,
    /// The project's current key, even when it was resolved by an alias.
    pub key: String,
}

pub fn validate_key(key: &str) -> Result<()> {
    let mut chars = key.chars();
    let ok = (2..=10).contains(&key.len())
        && chars.next().is_some_and(|c| c.is_ascii_uppercase())
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "project key must be 2-10 characters, A-Z then A-Z or 0-9: {key:?}"
        )))
    }
}

fn validate_slug(slug: &str) -> Result<()> {
    let ok = !slug.is_empty()
        && slug.len() <= 40
        && slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "customer slug must be 1-40 characters of a-z, 0-9 or '-': {slug:?}"
        )))
    }
}

/// Trim a repository URL; empty means none. Rejects whitespace inside it.
pub(crate) fn normalize_repo(repo: Option<&str>) -> Result<Option<String>> {
    match repo.map(str::trim) {
        None | Some("") => Ok(None),
        Some(r) if r.chars().any(char::is_whitespace) => Err(Error::Invalid(format!(
            "repo must not contain whitespace: {r:?}"
        ))),
        Some(r) => Ok(Some(r.to_string())),
    }
}

/// Check and normalize the maintainer's repository list: each entry is a
/// GitHub `owner/name` (letters, digits, '-', '_' and '.'), trimmed; a
/// `https://github.com/` prefix and a `.git` suffix are removed. Duplicates
/// are dropped and the order kept.
pub(crate) fn normalize_repos(repos: &[String]) -> Result<Vec<String>> {
    const MAX_REPOS: usize = 20;
    let mut out: Vec<String> = Vec::with_capacity(repos.len());
    for r in repos {
        let t = r.trim();
        let t = t
            .strip_prefix("https://github.com/")
            .or_else(|| t.strip_prefix("git@github.com:"))
            .unwrap_or(t);
        let t = t.strip_suffix(".git").unwrap_or(t).trim_end_matches('/');
        let part_ok = |p: &str| {
            !p.is_empty()
                && p.len() <= 100
                && p != "."
                && p != ".."
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        };
        let ok = matches!(t.split_once('/'), Some((o, n)) if part_ok(o) && part_ok(n));
        if !ok {
            return Err(Error::Invalid(format!(
                "repos entries must be GitHub owner/name: {r:?}"
            )));
        }
        if !out.iter().any(|x| x.eq_ignore_ascii_case(t)) {
            out.push(t.to_string());
        }
    }
    if out.len() > MAX_REPOS {
        return Err(Error::Invalid(format!(
            "a project may list at most {MAX_REPOS} repos, got {}",
            out.len()
        )));
    }
    Ok(out)
}

/// The project id `key` is a former key of, if any.
async fn alias_owner(conn: &mut SqliteConnection, key: &str) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT project_id FROM project_key_aliases WHERE key = ?")
            .bind(key)
            .fetch_optional(conn)
            .await?,
    )
}

/// Group the refs of a project's open tasks into the brief's two lists.
/// `workstreams` is in `list_workstreams` order (active, paused, done, each
/// by name) and `tasks` in `search_tasks` order, which each group keeps. The
/// first list
/// holds every active workstream, then each done workstream with an open
/// task, then the tasks with no workstream (omitted if there are none). The
/// second holds every paused workstream.
fn group_by_workstream(
    workstreams: Vec<Workstream>,
    tasks: &[Task],
) -> (Vec<WorkstreamTasks>, Vec<WorkstreamTasks>) {
    let mut tasks_of: BTreeMap<Option<String>, Vec<String>> = BTreeMap::new();
    for t in tasks {
        tasks_of
            .entry(t.workstream.clone())
            .or_default()
            .push(t.reference.clone());
    }
    let mut active = Vec::new();
    let mut paused = Vec::new();
    for w in workstreams {
        let tasks = tasks_of.remove(&Some(w.slug.clone())).unwrap_or_default();
        match w.state.as_str() {
            "paused" => paused.push(WorkstreamTasks {
                workstream: Some(w),
                tasks,
            }),
            "done" if tasks.is_empty() => {}
            _ => active.push(WorkstreamTasks {
                workstream: Some(w),
                tasks,
            }),
        }
    }
    if let Some(tasks) = tasks_of.remove(&None) {
        active.push(WorkstreamTasks {
            workstream: None,
            tasks,
        });
    }
    (active, paused)
}

/// A held actor cannot write a project or workstream row: the summary is
/// shown first by `project_brief` to every lead and worker, and `repos`
/// decides what `maintain` sweeps.
pub(super) fn refuse_held_project_write(actor: &Actor, tool: &str) -> Result<()> {
    if actor.is_held() {
        return Err(Error::Forbidden(format!(
            "{} is held and cannot call {tool}: project and workstream writes need a trusted actor",
            actor.display
        )));
    }
    Ok(())
}

/// [`Service::resolve_customer`] on a connection the caller holds, such as an
/// open transaction.
pub(super) async fn find_customer(
    conn: &mut SqliteConnection,
    actor: &Actor,
    slug: &str,
) -> Result<Customer> {
    let mut qb = QueryBuilder::<Sqlite>::new(
        "SELECT c.id, c.slug, c.name, c.created_at FROM customers c WHERE c.slug = ",
    );
    qb.push_bind(slug.to_string());
    push_visible(&mut qb, actor, "c.id");
    qb.build_query_as()
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| Error::NotFound(format!("customer {slug:?}")))
}

/// [`Service::resolve_project`] on a connection the caller holds.
pub(super) async fn find_project(
    conn: &mut SqliteConnection,
    actor: &Actor,
    key: &str,
) -> Result<ProjectRef> {
    let key = key.to_ascii_uppercase();
    let mut qb =
        QueryBuilder::<Sqlite>::new("SELECT p.id, p.customer_id, p.key FROM projects p WHERE ");
    push_key_match(&mut qb, &key);
    push_visible(&mut qb, actor, "p.customer_id");
    let row: Option<(String, String, String)> = qb.build_query_as().fetch_optional(conn).await?;
    row.map(|(id, customer_id, key)| ProjectRef {
        id,
        customer_id,
        key,
    })
    .ok_or_else(|| Error::NotFound(format!("project {key:?}")))
}

impl Service {
    /// Create a customer. `actor` is `None` for CLI bootstrap; otherwise it
    /// must be an admin.
    pub async fn create_customer(
        &self,
        actor: Option<&Actor>,
        slug: &str,
        name: &str,
    ) -> Result<Customer> {
        if let Some(a) = actor {
            refuse_held_project_write(a, "create_customer")?;
            if !a.is_admin {
                return Err(Error::Forbidden("only admins can create customers".into()));
            }
        }
        validate_slug(slug)?;
        let mut tx = self.write_tx().await?;
        let id = new_id();
        sqlx::query("INSERT INTO customers (id, slug, name, created_at) VALUES (?, ?, ?, ?)")
            .bind(&id)
            .bind(slug)
            .bind(name)
            .bind(self.clock.now())
            .execute(&mut *tx)
            .await
            .map_err(|e| unique_to_conflict(e, || format!("customer {slug:?} already exists")))?;
        let scope = EventScope {
            customer_id: &id,
            ..Default::default()
        };
        self.record(
            &mut tx,
            actor,
            scope,
            "customer_created",
            json!({ "slug": slug, "name": name }),
        )
        .await?;
        let customer =
            sqlx::query_as("SELECT id, slug, name, created_at FROM customers WHERE id = ?")
                .bind(&id)
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(customer)
    }

    /// Look up a customer by slug. A customer the actor cannot see is reported
    /// as not found, so its existence is not disclosed.
    pub async fn resolve_customer(&self, actor: &Actor, slug: &str) -> Result<Customer> {
        find_customer(&mut *self.pool.acquire().await?, actor, slug).await
    }

    pub(crate) async fn resolve_project(&self, actor: &Actor, key: &str) -> Result<ProjectRef> {
        find_project(&mut *self.pool.acquire().await?, actor, key).await
    }

    pub async fn get_project(&self, actor: &Actor, key: &str) -> Result<Project> {
        let p = self.resolve_project(actor, key).await?;
        let mut qb = QueryBuilder::<Sqlite>::new(PROJECT_SELECT);
        qb.push(" AND p.id = ").push_bind(p.id);
        Ok(qb.build_query_as().fetch_one(&self.pool).await?)
    }

    pub async fn create_project(
        &self,
        actor: &Actor,
        customer: &str,
        key: &str,
        name: &str,
        summary: &str,
        repo: Option<&str>,
    ) -> Result<Project> {
        refuse_held_project_write(actor, "create_project")?;
        let key = key.to_ascii_uppercase();
        validate_key(&key)?;
        let repo = normalize_repo(repo)?;
        let c = self.resolve_customer(actor, customer).await?;
        let mut tx = self.write_tx().await?;
        if alias_owner(&mut tx, &key).await?.is_some() {
            return Err(Error::Conflict(format!(
                "project key {key:?} is taken (the former key of a renamed or merged project)"
            )));
        }
        let id = new_id();
        let now = self.clock.now();
        sqlx::query(
            "INSERT INTO projects (id, customer_id, key, name, summary, repo, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&c.id)
        .bind(&key)
        .bind(name)
        .bind(summary)
        .bind(&repo)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| unique_to_conflict(e, || format!("project key {key:?} is taken")))?;
        let scope = EventScope {
            customer_id: &c.id,
            project_id: Some(&id),
            ..Default::default()
        };
        self.record(
            &mut tx,
            Some(actor),
            scope,
            "project_created",
            json!({ "key": key, "name": name }),
        )
        .await?;
        tx.commit().await?;
        after_commit(self.get_project(actor, &key).await)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_project(
        &self,
        actor: &Actor,
        key: &str,
        name: Option<&str>,
        summary: Option<&str>,
        status: Option<ProjectStatus>,
        repo: Option<&str>,
        repos: Option<&[String]>,
        lead: Option<&LeadSettingsUpdate>,
    ) -> Result<Project> {
        refuse_held_project_write(actor, "update_project")?;
        let p = self.resolve_project(actor, key).await?;
        let new_repos = repos.map(normalize_repos).transpose()?;
        let lead_requires = lead
            .and_then(|l| l.requires.as_deref())
            .map(|r| normalize_tags(r, MAX_REQUIRED_TAGS, "lead.requires"))
            .transpose()?;
        // Some("") clears the repo; None leaves it unchanged.
        let new_repo = match repo {
            None => None,
            Some(r) => Some(normalize_repo(Some(r))?),
        };
        let mut tx = self.write_tx().await?;
        refuse_merged(&mut tx, &p.id).await?;
        sqlx::query(
            "UPDATE projects SET name = COALESCE(?, name), summary = COALESCE(?, summary), \
             status = COALESCE(?, status), repo = CASE WHEN ? THEN ? ELSE repo END, \
             repos = COALESCE(?, repos), lead_enabled = COALESCE(?, lead_enabled), \
             lead_requires = COALESCE(?, lead_requires), \
             lead_allow_merge = COALESCE(?, lead_allow_merge), \
             lead_allow_release = COALESCE(?, lead_allow_release), updated_at = ? WHERE id = ?",
        )
        .bind(name)
        .bind(summary)
        .bind(status.map(ProjectStatus::as_str))
        .bind(new_repo.is_some())
        .bind(new_repo.clone().flatten())
        .bind(
            new_repos
                .as_ref()
                .map(|r| serde_json::to_string(r).expect("a list of strings serializes")),
        )
        .bind(lead.and_then(|l| l.enabled))
        .bind(
            lead_requires
                .as_ref()
                .map(|r| serde_json::to_string(r).expect("a list of strings serializes")),
        )
        .bind(lead.and_then(|l| l.allow_merge))
        .bind(lead.and_then(|l| l.allow_release))
        .bind(self.clock.now())
        .bind(&p.id)
        .execute(&mut *tx)
        .await?;
        let mut changed = serde_json::Map::new();
        if let Some(n) = name {
            changed.insert("name".into(), json!(n));
        }
        if summary.is_some() {
            changed.insert("summary".into(), json!(true));
        }
        if let Some(s) = status {
            changed.insert("status".into(), json!(s.as_str()));
        }
        if let Some(r) = &new_repo {
            changed.insert("repo".into(), json!(r));
        }
        if let Some(r) = &new_repos {
            changed.insert("repos".into(), json!(r));
        }
        if let Some(e) = lead.and_then(|l| l.enabled) {
            changed.insert("lead.enabled".into(), json!(e));
        }
        if let Some(r) = &lead_requires {
            changed.insert("lead.requires".into(), json!(r));
        }
        if let Some(m) = lead.and_then(|l| l.allow_merge) {
            changed.insert("lead.allow_merge".into(), json!(m));
        }
        if let Some(r) = lead.and_then(|l| l.allow_release) {
            changed.insert("lead.allow_release".into(), json!(r));
        }
        let scope = EventScope {
            customer_id: &p.customer_id,
            project_id: Some(&p.id),
            ..Default::default()
        };
        self.record(
            &mut tx,
            Some(actor),
            scope,
            "project_updated",
            changed.into(),
        )
        .await?;
        tx.commit().await?;
        after_commit(self.get_project(actor, key).await)
    }

    /// Projects never include what is left of a merged project
    /// (`merged_into` set), even with `include_inactive`: the leftover is
    /// only an alias anchor, and no person or agent should see it listed. It
    /// can still be read by its exact `<KEY>_MERGED` key through
    /// `get_project`. A caller that must account for every project row, such
    /// as the overview deciding what an exclusion hides, uses
    /// [`Service::list_projects_with_merged`] instead.
    pub async fn list_projects(
        &self,
        actor: &Actor,
        customer: Option<&str>,
        include_inactive: bool,
    ) -> Result<Vec<Project>> {
        self.list_projects_where(actor, customer, include_inactive, false)
            .await
    }

    /// Every project `actor` can see, active or not, merged-away leftovers
    /// included. Not a listing: a merged source keeps its `repo` and `repos`
    /// on its leftover row, so a check of which repositories belong to a
    /// project must read that row too.
    pub(crate) async fn list_projects_with_merged(&self, actor: &Actor) -> Result<Vec<Project>> {
        self.list_projects_where(actor, None, true, true).await
    }

    async fn list_projects_where(
        &self,
        actor: &Actor,
        customer: Option<&str>,
        include_inactive: bool,
        include_merged: bool,
    ) -> Result<Vec<Project>> {
        let mut qb = QueryBuilder::<Sqlite>::new(PROJECT_SELECT);
        push_visible(&mut qb, actor, "p.customer_id");
        if !include_merged {
            qb.push(" AND p.merged_into IS NULL");
        }
        if let Some(slug) = customer {
            let c = self.resolve_customer(actor, slug).await?;
            qb.push(" AND p.customer_id = ").push_bind(c.id);
        }
        if !include_inactive {
            qb.push(" AND p.status = 'active'");
        }
        qb.push(" ORDER BY c.slug, p.key");
        Ok(qb.build_query_as().fetch_all(&self.pool).await?)
    }

    /// Everything an agent or person needs to orient on a project in one call.
    pub async fn project_brief(&self, actor: &Actor, key: &str) -> Result<ProjectBrief> {
        let project = self.get_project(actor, key).await?;
        // Open proposed tasks wait in the inbox: they are not counted with
        // the work, and are counted in `inbox` instead.
        let counts: Vec<(String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT t.state, COUNT(*) FROM tasks t WHERE t.project_id = ? \
             AND NOT {OPEN_PROPOSED} GROUP BY t.state"
        )))
        .bind(&project.id)
        .fetch_all(&self.pool)
        .await?;
        let mut inbox = self.inbox_of(&project.id).await?;
        let memories = self
            .project_memories(actor, &project.id, &mut inbox)
            .await?;
        let mut open_tasks = self
            .search_tasks(
                actor,
                &TaskFilter {
                    project: Some(project.key.clone()),
                    open_only: true,
                    proposed: Some(false),
                    limit: Some(100),
                    ..Default::default()
                },
            )
            .await?;
        // The brief returns only `stage` and `needs_owner`, without the
        // detail, for size (docs/pipeline.md section 3).
        for t in &mut open_tasks {
            t.stage_detail = None;
        }
        let recent_events = self
            .recent_activity(actor, None, Some(&project.key), 20, true)
            .await?;
        let docs = self
            .list_docs(
                actor,
                &super::DocScope {
                    customer: None,
                    project: Some(project.key.clone()),
                },
            )
            .await?;
        let workstreams = self.list_workstreams(actor, &project.key, None).await?;
        let (by_workstream, paused_workstreams) = group_by_workstream(workstreams, &open_tasks);
        Ok(ProjectBrief {
            counts: counts.into_iter().collect::<BTreeMap<_, _>>(),
            inbox,
            project,
            open_tasks,
            by_workstream,
            paused_workstreams,
            recent_events,
            docs,
            memories: memories.listed,
            memories_total: memories.total,
            owner_rules_over_cap: memories.over_cap,
        })
    }

    /// The open proposed tasks of the project with id `project_id`, and
    /// how many of them are research flags. The memory counts are left 0.
    async fn inbox_of(&self, project_id: &str) -> Result<Inbox> {
        let (tasks, oldest_task, flags, oldest_flag): (i64, Option<i64>, i64, Option<i64>) =
            sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT COUNT(*), MIN(t.created_at), \
                 COALESCE(SUM(CASE WHEN {OPEN_FLAG} THEN 1 ELSE 0 END), 0), \
                 MIN(CASE WHEN {OPEN_FLAG} THEN t.created_at END) \
                 FROM tasks t WHERE t.project_id = ? AND {OPEN_PROPOSED}"
            )))
            .bind(project_id)
            .fetch_one(&self.pool)
            .await?;
        Ok(Inbox {
            tasks,
            oldest_task,
            flags,
            oldest_flag,
            ..Default::default()
        })
    }

    /// Open research flags per project, for the web UI's Inbox page:
    /// `(project key, count, created_at of the oldest)` for every project
    /// `actor` can see that has one, by key.
    pub async fn open_flags_by_project(&self, actor: &Actor) -> Result<Vec<(String, i64, i64)>> {
        let mut qb = QueryBuilder::<Sqlite>::new(format!(
            "SELECT p.key, COUNT(*), MIN(t.created_at) FROM tasks t \
             JOIN projects p ON p.id = t.project_id WHERE {OPEN_FLAG}"
        ));
        push_visible(&mut qb, actor, "p.customer_id");
        qb.push(" GROUP BY p.key ORDER BY p.key");
        Ok(qb.build_query_as().fetch_all(&self.pool).await?)
    }

    /// Change a project's key from `old` to `new`. Admin CLI only: there is
    /// no MCP tool or HTTP route for it, so it takes no actor.
    ///
    /// `old` may be the current key or a former one. `new` follows the
    /// creation rules and must not be another project's key or former key.
    /// The current key becomes a former key, so `OLD` and `OLD-N` keep
    /// resolving; renaming back to a former key removes that alias. Refused
    /// while a task in the project holds a live lease unless `force`.
    /// Records `project_renamed` with `{from, to, forced, leased}`.
    pub async fn rename_project(&self, old: &str, new: &str, force: bool) -> Result<ProjectRename> {
        let old = old.to_ascii_uppercase();
        let new = new.to_ascii_uppercase();
        validate_key(&new)?;
        let mut tx = self.write_tx().await?;
        let mut qb =
            QueryBuilder::<Sqlite>::new("SELECT p.id, p.customer_id, p.key FROM projects p WHERE ");
        push_key_match(&mut qb, &old);
        let (id, customer_id, from): (String, String, String) = qb
            .build_query_as()
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| Error::NotFound(format!("project {old:?}")))?;
        refuse_merged(&mut tx, &id).await?;
        if new == from {
            return Err(Error::Invalid(format!("project key is already {new:?}")));
        }
        let key_owner: Option<String> = sqlx::query_scalar("SELECT id FROM projects WHERE key = ?")
            .bind(&new)
            .fetch_optional(&mut *tx)
            .await?;
        if key_owner.is_some() {
            return Err(Error::Conflict(format!(
                "project key {new:?} is taken by another project"
            )));
        }
        if let Some(owner) = alias_owner(&mut tx, &new).await?
            && owner != id
        {
            return Err(Error::Conflict(format!(
                "project key {new:?} is a former key of another project"
            )));
        }
        // The project would number its own tasks under a key whose refs
        // already name other tasks.
        let merged: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM project_key_aliases WHERE key = ? AND merged = 1")
                .bind(&new)
                .fetch_optional(&mut *tx)
                .await?;
        if merged.is_some() {
            return Err(Error::Conflict(format!(
                "project key {new:?} belongs to a project merged into {from}; its refs name merged \
                 tasks"
            )));
        }
        let leased: Vec<String> = sqlx::query_scalar(
            "SELECT ? || '-' || number FROM tasks WHERE project_id = ? \
             AND lease_actor_id IS NOT NULL AND lease_expires_at > ? ORDER BY number",
        )
        .bind(&from)
        .bind(&id)
        .bind(self.clock.now())
        .fetch_all(&mut *tx)
        .await?;
        if !leased.is_empty() && !force {
            return Err(Error::Conflict(format!(
                "tasks with a live lease: {}; wait for them to be released, or pass --force",
                leased.join(", ")
            )));
        }
        let now = self.clock.now();
        // A key the project is returning to stops being an alias; the key it
        // leaves becomes one.
        sqlx::query("DELETE FROM project_key_aliases WHERE key = ?")
            .bind(&new)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE projects SET key = ?, updated_at = ? WHERE id = ?")
            .bind(&new)
            .bind(now)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO project_key_aliases (key, project_id, created_at) VALUES (?, ?, ?)",
        )
        .bind(&from)
        .bind(&id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let scope = EventScope {
            customer_id: &customer_id,
            project_id: Some(&id),
            ..Default::default()
        };
        self.record(
            &mut tx,
            None,
            scope,
            "project_renamed",
            json!({ "from": from, "to": new, "forced": force, "leased": leased }),
        )
        .await?;
        let aliases: Vec<String> = sqlx::query_scalar(
            "SELECT key FROM project_key_aliases WHERE project_id = ? ORDER BY key",
        )
        .bind(&id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(ProjectRename {
            from,
            to: new,
            aliases,
            leased,
            forced: force,
        })
    }
}
