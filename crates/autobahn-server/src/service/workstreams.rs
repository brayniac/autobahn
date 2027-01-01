//! Workstreams (the goal a task serves) and task labels (what kind of change
//! a task is). See docs/design.md, "Workstreams and labels".

use serde_json::json;
use sqlx::{QueryBuilder, Sqlite, SqliteConnection};

use super::{EventScope, Service, new_id, push_visible, unique_to_conflict};
use crate::error::{Error, Result};
use crate::model::{Actor, Workstream, WorkstreamState};

/// `open_tasks` leaves out open proposed tasks, as the brief's counts do.
pub(super) const WORKSTREAM_SELECT: &str = concat!(
    "SELECT w.id, p.key AS project, w.slug, w.name, w.goal, \
    w.done_condition, w.state, \
    (SELECT COUNT(*) FROM tasks t WHERE t.workstream_id = w.id AND t.state NOT IN ",
    closed_task_states!(),
    " AND t.proposed = 0) AS open_tasks, \
    (SELECT COUNT(*) FROM tasks t WHERE t.workstream_id = w.id AND t.state = 'done') AS done_tasks, \
    w.created_at, w.updated_at \
    FROM workstreams w JOIN projects p ON p.id = w.project_id WHERE 1=1"
);

/// Order: active, paused, done, then by name.
pub(super) const WORKSTREAM_ORDER: &str = " ORDER BY CASE w.state WHEN 'active' THEN 0 \
    WHEN 'paused' THEN 1 ELSE 2 END, w.name, w.slug";

/// Most labels a task may carry.
pub const MAX_LABELS: usize = 10;
/// Longest label, in characters.
pub const MAX_LABEL_LEN: usize = 32;

/// A new workstream.
#[derive(Debug, Default, Clone)]
pub struct NewWorkstream {
    pub project: String,
    pub slug: String,
    pub name: String,
    pub goal: String,
    /// None or empty for a standing workstream.
    pub done_condition: Option<String>,
    /// Default active.
    pub state: Option<WorkstreamState>,
}

/// Changes to a workstream. `None` leaves a field unchanged.
#[derive(Debug, Default, Clone)]
pub struct WorkstreamPatch {
    pub name: Option<String>,
    pub goal: Option<String>,
    /// Empty string clears it, making the workstream standing.
    pub done_condition: Option<String>,
    pub state: Option<WorkstreamState>,
}

fn validate_slug(slug: &str) -> Result<()> {
    let ok = !slug.is_empty()
        && slug.len() <= 40
        && slug
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "workstream slug must be 1-40 characters of a-z, 0-9 or '-', starting with a letter or digit: {slug:?}"
        )))
    }
}

/// Trim and lower-case a workstream slug, then check it with
/// `validate_slug`. Every lookup and `create_workstream` go through this, so
/// "Launch" and "launch" name the same workstream.
pub(crate) fn normalize_slug(slug: &str) -> Result<String> {
    let slug = slug.trim().to_ascii_lowercase();
    validate_slug(&slug)?;
    Ok(slug)
}

/// Trim; empty means none.
fn normalize_done(done: Option<&str>) -> Option<String> {
    done.map(str::trim)
        .filter(|d| !d.is_empty())
        .map(str::to_string)
}

/// Trim and lower-case each label, drop duplicates and sort. Each label is
/// 1-32 characters of a-z, 0-9, '-', '_' or '.'; at most 10 per task.
pub(crate) fn normalize_labels(labels: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::with_capacity(labels.len());
    for l in labels {
        let l = l.trim().to_lowercase();
        let ok = !l.is_empty()
            && l.chars().count() <= MAX_LABEL_LEN
            && l.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_.".contains(c));
        if !ok {
            return Err(Error::Invalid(format!(
                "label must be 1-{MAX_LABEL_LEN} characters of a-z, 0-9, '-', '_' or '.': {l:?}"
            )));
        }
        out.push(l);
    }
    out.sort();
    out.dedup();
    if out.len() > MAX_LABELS {
        return Err(Error::Invalid(format!(
            "a task may have at most {MAX_LABELS} labels, got {}",
            out.len()
        )));
    }
    Ok(out)
}

/// Replace a task's labels with `labels` (already normalized).
pub(crate) async fn set_labels(
    conn: &mut SqliteConnection,
    task_id: &str,
    labels: &[String],
) -> Result<()> {
    sqlx::query("DELETE FROM task_labels WHERE task_id = ?")
        .bind(task_id)
        .execute(&mut *conn)
        .await?;
    for l in labels {
        sqlx::query("INSERT INTO task_labels (task_id, label) VALUES (?, ?)")
            .bind(task_id)
            .bind(l)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// The workstream id that `(key, slug)` names in `project_id` because `key`
/// was merged into it, if any. `slug` is already normalized.
pub(crate) async fn workstream_alias(
    conn: &mut SqliteConnection,
    project_id: &str,
    key: &str,
    slug: &str,
) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT a.workstream_id FROM workstream_slug_aliases a \
         JOIN workstreams w ON w.id = a.workstream_id \
         WHERE a.key = ? AND a.slug = ? AND w.project_id = ?",
    )
    .bind(key.to_ascii_uppercase())
    .bind(slug)
    .bind(project_id)
    .fetch_optional(conn)
    .await?)
}

impl Service {
    /// Current slug of the workstream `(key, slug)` names in `project_id`
    /// through `workstream_slug_aliases`, if any. Used by the web UI's
    /// `/p/KEY?ws=SLUG` filter so an old key selects the moved workstream.
    pub async fn resolve_workstream_slug(
        &self,
        project_id: &str,
        key: &str,
        slug: &str,
    ) -> Result<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT w.slug FROM workstream_slug_aliases a \
             JOIN workstreams w ON w.id = a.workstream_id \
             WHERE a.key = ? AND a.slug = ? AND w.project_id = ?",
        )
        .bind(key.to_ascii_uppercase())
        .bind(slug)
        .bind(project_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    async fn fetch_workstream(&self, conn: &mut SqliteConnection, id: &str) -> Result<Workstream> {
        let mut qb = QueryBuilder::<Sqlite>::new(WORKSTREAM_SELECT);
        qb.push(" AND w.id = ").push_bind(id.to_string());
        Ok(qb.build_query_as().fetch_one(conn).await?)
    }

    /// The id of the workstream `slug` in project `project_id`, for setting
    /// a task's workstream. `typed_key` is the project key as the caller gave
    /// it (from `NewTask.project` or the task ref in `update_task`): when it
    /// is a merged key, `workstream_slug_aliases` is checked first, then the
    /// destination's own slugs. A slug that exists only in another project the
    /// actor can see is refused with a message naming that project.
    pub(crate) async fn workstream_for_task(
        &self,
        conn: &mut SqliteConnection,
        actor: &Actor,
        project_id: &str,
        project_key: &str,
        typed_key: &str,
        slug: &str,
    ) -> Result<String> {
        let slug = normalize_slug(slug)?;
        let slug = slug.as_str();
        if let Some(id) = workstream_alias(&mut *conn, project_id, typed_key, slug).await? {
            return Ok(id);
        }
        let id: Option<String> =
            sqlx::query_scalar("SELECT id FROM workstreams WHERE project_id = ? AND slug = ?")
                .bind(project_id)
                .bind(slug)
                .fetch_optional(&mut *conn)
                .await?;
        if let Some(id) = id {
            return Ok(id);
        }
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT p.key FROM workstreams w JOIN projects p ON p.id = w.project_id WHERE w.slug = ",
        );
        qb.push_bind(slug.to_string());
        push_visible(&mut qb, actor, "p.customer_id");
        qb.push(" ORDER BY p.key");
        let elsewhere: Vec<String> = qb.build_query_scalar().fetch_all(&mut *conn).await?;
        if elsewhere.is_empty() {
            Err(Error::NotFound(format!(
                "workstream {slug:?} in project {project_key}"
            )))
        } else {
            Err(Error::Invalid(format!(
                "workstream {slug:?} belongs to project {}, not {project_key}; a task's workstream must be in its own project",
                elsewhere.join(", ")
            )))
        }
    }

    pub async fn create_workstream(&self, actor: &Actor, new: NewWorkstream) -> Result<Workstream> {
        super::projects::refuse_held_project_write(actor, "create_workstream")?;
        let slug = normalize_slug(&new.slug)?;
        let name = new.name.trim();
        if name.is_empty() {
            return Err(Error::Invalid("name is required".into()));
        }
        let done = normalize_done(new.done_condition.as_deref());
        let state = new.state.unwrap_or(WorkstreamState::Active);
        let p = self.resolve_project(actor, &new.project).await?;
        let mut tx = self.write_tx().await?;
        super::projects::refuse_merged(&mut tx, &p.id).await?;
        let id = new_id();
        let now = self.clock.now();
        sqlx::query(
            "INSERT INTO workstreams (id, project_id, slug, name, goal, done_condition, state, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&p.id)
        .bind(&slug)
        .bind(name)
        .bind(new.goal.trim())
        .bind(&done)
        .bind(state.as_str())
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            unique_to_conflict(e, || {
                format!("workstream {slug:?} already exists in this project")
            })
        })?;
        let w = self.fetch_workstream(&mut tx, &id).await?;
        let scope = EventScope {
            customer_id: &p.customer_id,
            project_id: Some(&p.id),
            ..Default::default()
        };
        self.record(
            &mut tx,
            Some(actor),
            scope,
            "workstream_created",
            json!({ "workstream": w.slug, "name": w.name, "state": w.state, "done_condition": w.done_condition }),
        )
        .await?;
        tx.commit().await?;
        Ok(w)
    }

    pub async fn update_workstream(
        &self,
        actor: &Actor,
        project: &str,
        slug: &str,
        patch: WorkstreamPatch,
    ) -> Result<Workstream> {
        super::projects::refuse_held_project_write(actor, "update_workstream")?;
        if let Some(n) = &patch.name
            && n.trim().is_empty()
        {
            return Err(Error::Invalid("name cannot be empty".into()));
        }
        let slug = normalize_slug(slug)?;
        let p = self.resolve_project(actor, project).await?;
        let mut tx = self.write_tx().await?;
        super::projects::refuse_merged(&mut tx, &p.id).await?;
        let id: String = match workstream_alias(&mut tx, &p.id, project, &slug).await? {
            Some(id) => id,
            None => {
                sqlx::query_scalar("SELECT id FROM workstreams WHERE project_id = ? AND slug = ?")
                    .bind(&p.id)
                    .bind(&slug)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or_else(|| {
                        Error::NotFound(format!("workstream {slug:?} in project {}", p.key))
                    })?
            }
        };
        let before = self.fetch_workstream(&mut tx, &id).await?;
        let mut qb = QueryBuilder::<Sqlite>::new("UPDATE workstreams SET updated_at = ");
        qb.push_bind(self.clock.now());
        let mut changed = serde_json::Map::new();
        changed.insert("workstream".into(), json!(before.slug));
        if let Some(v) = &patch.name {
            qb.push(", name = ").push_bind(v.trim().to_string());
            changed.insert("name".into(), json!(v.trim()));
        }
        if let Some(v) = &patch.goal {
            qb.push(", goal = ").push_bind(v.trim().to_string());
            changed.insert("goal".into(), json!(true));
        }
        if let Some(v) = &patch.done_condition {
            let done = normalize_done(Some(v));
            qb.push(", done_condition = ").push_bind(done.clone());
            changed.insert("done_condition".into(), json!(done));
        }
        if let Some(s) = patch.state {
            qb.push(", state = ").push_bind(s.as_str());
            changed.insert(
                "state".into(),
                json!({ "from": before.state, "to": s.as_str() }),
            );
        }
        qb.push(" WHERE id = ").push_bind(id.clone());
        qb.build().execute(&mut *tx).await?;
        let w = self.fetch_workstream(&mut tx, &id).await?;
        let scope = EventScope {
            customer_id: &p.customer_id,
            project_id: Some(&p.id),
            ..Default::default()
        };
        self.record(
            &mut tx,
            Some(actor),
            scope,
            "workstream_updated",
            changed.into(),
        )
        .await?;
        tx.commit().await?;
        Ok(w)
    }

    /// A project's workstreams, active first, then paused, then done, each
    /// by name. `state` narrows to one state.
    pub async fn list_workstreams(
        &self,
        actor: &Actor,
        project: &str,
        state: Option<WorkstreamState>,
    ) -> Result<Vec<Workstream>> {
        let p = self.resolve_project(actor, project).await?;
        let mut qb = QueryBuilder::<Sqlite>::new(WORKSTREAM_SELECT);
        qb.push(" AND w.project_id = ").push_bind(p.id);
        if let Some(s) = state {
            qb.push(" AND w.state = ").push_bind(s.as_str());
        }
        qb.push(WORKSTREAM_ORDER);
        Ok(qb.build_query_as().fetch_all(&self.pool).await?)
    }
}
