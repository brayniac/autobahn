//! Customers and projects.

use std::collections::BTreeMap;

use serde_json::json;
use sqlx::{QueryBuilder, Sqlite};

use super::{EventScope, Service, TaskFilter, new_id, push_visible, unique_to_conflict};
use crate::error::{Error, Result};
use crate::model::{Actor, Customer, Project, ProjectBrief, ProjectStatus};

const PROJECT_SELECT: &str = "SELECT p.id, c.slug AS customer, p.key, p.name, p.summary, p.repo, p.status, \
    (SELECT COUNT(*) FROM tasks t WHERE t.project_id = p.id AND t.state NOT IN ('done', 'canceled')) AS open_tasks, \
    p.created_at, p.updated_at \
    FROM projects p JOIN customers c ON c.id = p.customer_id WHERE 1=1";

/// Ids needed to scope a query or an event to a project.
#[derive(Debug, Clone)]
pub(crate) struct ProjectRef {
    pub id: String,
    pub customer_id: String,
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

impl Service {
    /// Create a customer. `actor` is `None` for CLI bootstrap; otherwise it
    /// must be an admin.
    pub async fn create_customer(
        &self,
        actor: Option<&Actor>,
        slug: &str,
        name: &str,
    ) -> Result<Customer> {
        if let Some(a) = actor
            && !a.is_admin
        {
            return Err(Error::Forbidden("only admins can create customers".into()));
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
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT c.id, c.slug, c.name, c.created_at FROM customers c WHERE c.slug = ",
        );
        qb.push_bind(slug.to_string());
        push_visible(&mut qb, actor, "c.id");
        qb.build_query_as()
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| Error::NotFound(format!("customer {slug:?}")))
    }

    pub(crate) async fn resolve_project(&self, actor: &Actor, key: &str) -> Result<ProjectRef> {
        let key = key.to_ascii_uppercase();
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT p.id, p.customer_id FROM projects p WHERE p.key = ",
        );
        qb.push_bind(key.clone());
        push_visible(&mut qb, actor, "p.customer_id");
        let row: Option<(String, String)> = qb.build_query_as().fetch_optional(&self.pool).await?;
        row.map(|(id, customer_id)| ProjectRef { id, customer_id })
            .ok_or_else(|| Error::NotFound(format!("project {key:?}")))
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
        let key = key.to_ascii_uppercase();
        validate_key(&key)?;
        let repo = normalize_repo(repo)?;
        let c = self.resolve_customer(actor, customer).await?;
        let mut tx = self.write_tx().await?;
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
        self.get_project(actor, &key).await
    }

    pub async fn update_project(
        &self,
        actor: &Actor,
        key: &str,
        name: Option<&str>,
        summary: Option<&str>,
        status: Option<ProjectStatus>,
        repo: Option<&str>,
    ) -> Result<Project> {
        let p = self.resolve_project(actor, key).await?;
        // Some("") clears the repo; None leaves it unchanged.
        let new_repo = match repo {
            None => None,
            Some(r) => Some(normalize_repo(Some(r))?),
        };
        let mut tx = self.write_tx().await?;
        sqlx::query(
            "UPDATE projects SET name = COALESCE(?, name), summary = COALESCE(?, summary), \
             status = COALESCE(?, status), repo = CASE WHEN ? THEN ? ELSE repo END, \
             updated_at = ? WHERE id = ?",
        )
        .bind(name)
        .bind(summary)
        .bind(status.map(ProjectStatus::as_str))
        .bind(new_repo.is_some())
        .bind(new_repo.clone().flatten())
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
        self.get_project(actor, key).await
    }

    pub async fn list_projects(
        &self,
        actor: &Actor,
        customer: Option<&str>,
        include_inactive: bool,
    ) -> Result<Vec<Project>> {
        let mut qb = QueryBuilder::<Sqlite>::new(PROJECT_SELECT);
        push_visible(&mut qb, actor, "p.customer_id");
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
        let counts: Vec<(String, i64)> =
            sqlx::query_as("SELECT state, COUNT(*) FROM tasks WHERE project_id = ? GROUP BY state")
                .bind(&project.id)
                .fetch_all(&self.pool)
                .await?;
        let open_tasks = self
            .search_tasks(
                actor,
                &TaskFilter {
                    project: Some(project.key.clone()),
                    open_only: true,
                    limit: Some(100),
                    ..Default::default()
                },
            )
            .await?;
        let recent_events = self
            .recent_activity(actor, None, Some(&project.key), 20)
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
        Ok(ProjectBrief {
            counts: counts.into_iter().collect::<BTreeMap<_, _>>(),
            project,
            open_tasks,
            recent_events,
            docs,
        })
    }
}
