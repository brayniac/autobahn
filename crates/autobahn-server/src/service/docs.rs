//! Knowledge docs: versioned markdown scoped to a customer or a project.

use serde_json::json;
use sqlx::{QueryBuilder, Sqlite, SqliteConnection};

use super::{EventScope, Service, fts_query, new_id, push_visible};
use crate::error::{Error, Result};
use crate::model::{Actor, Doc, DocHit, DocSummary};

const DOC_SELECT: &str = "SELECT c.slug AS customer, p.key AS project, d.path, d.title, \
    d.current_version AS version, an.display AS updated_by, d.updated_at \
    FROM docs d JOIN customers c ON c.id = d.customer_id LEFT JOIN projects p ON p.id = d.project_id \
    JOIN doc_versions v ON v.doc_id = d.id AND v.version = d.current_version \
    JOIN actor_names an ON an.id = v.actor_id WHERE 1=1";

/// Where a doc lives. If `project` is set the doc belongs to that project
/// (and its customer); otherwise `customer` is required.
#[derive(Debug, Clone, Default)]
pub struct DocScope {
    pub customer: Option<String>,
    pub project: Option<String>,
}

struct ResolvedScope {
    customer_id: String,
    project_id: Option<String>,
    /// Set when the project was named by a key merged into it: where that
    /// project's docs are now.
    doc_prefix: Option<String>,
}

/// Paths are lowercase segments of a-z, 0-9, '-', '_' joined by '/'. They
/// become file paths in `autobahn export`, so nothing else is allowed.
pub(crate) fn validate_path(path: &str) -> Result<()> {
    let ok = !path.is_empty()
        && path.len() <= 200
        && path.split('/').all(|seg| {
            !seg.is_empty()
                && seg
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        });
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "doc path must be '/'-separated segments of a-z, 0-9, '-' or '_', e.g. \"architecture/overview\": {path:?}"
        )))
    }
}

impl Service {
    async fn resolve_scope(&self, actor: &Actor, scope: &DocScope) -> Result<ResolvedScope> {
        if let Some(key) = &scope.project {
            let p = self.resolve_project(actor, key).await?;
            let doc_prefix: Option<String> = sqlx::query_scalar(
                "SELECT doc_prefix FROM project_key_aliases WHERE key = ? AND merged = 1",
            )
            .bind(key.to_ascii_uppercase())
            .fetch_optional(&self.pool)
            .await?;
            Ok(ResolvedScope {
                customer_id: p.customer_id,
                project_id: Some(p.id),
                doc_prefix,
            })
        } else if let Some(slug) = &scope.customer {
            let c = self.resolve_customer(actor, slug).await?;
            Ok(ResolvedScope {
                customer_id: c.id,
                project_id: None,
                doc_prefix: None,
            })
        } else {
            Err(Error::Invalid(
                "give a project key or a customer slug".into(),
            ))
        }
    }

    fn push_scope(qb: &mut QueryBuilder<Sqlite>, s: &ResolvedScope) {
        qb.push(" AND d.customer_id = ")
            .push_bind(s.customer_id.clone());
        match &s.project_id {
            Some(p) => qb.push(" AND d.project_id = ").push_bind(p.clone()),
            None => qb.push(" AND d.project_id IS NULL"),
        };
    }

    /// Docs in a scope, or every visible doc if neither field is set.
    pub async fn list_docs(&self, actor: &Actor, scope: &DocScope) -> Result<Vec<DocSummary>> {
        let mut qb = QueryBuilder::<Sqlite>::new(DOC_SELECT);
        push_visible(&mut qb, actor, "d.customer_id");
        if scope.customer.is_some() || scope.project.is_some() {
            let s = self.resolve_scope(actor, scope).await?;
            Self::push_scope(&mut qb, &s);
        }
        qb.push(" ORDER BY c.slug, p.key, d.path");
        Ok(qb.build_query_as().fetch_all(&self.pool).await?)
    }

    /// The path of the doc `path` means in scope `s`. Under a merged
    /// project's key that is the doc at the prefix its docs moved to, or
    /// `None` if there is none there. Otherwise `path` itself.
    async fn moved_path(
        conn: &mut SqliteConnection,
        s: &ResolvedScope,
        path: &str,
    ) -> Result<Option<String>> {
        let Some(prefix) = &s.doc_prefix else {
            return Ok(Some(path.to_string()));
        };
        Ok(
            sqlx::query_scalar("SELECT path FROM docs WHERE project_id = ? AND path = ?")
                .bind(&s.project_id)
                .bind(format!("{prefix}/{path}"))
                .fetch_optional(conn)
                .await?,
        )
    }

    /// Read a doc at its current version, or at `version`. With a merged
    /// project's key, `path` is first taken as a path in that project, then
    /// as one in the project it was merged into.
    pub async fn read_doc(
        &self,
        actor: &Actor,
        scope: &DocScope,
        path: &str,
        version: Option<i64>,
    ) -> Result<Doc> {
        let s = self.resolve_scope(actor, scope).await?;
        let mut conn = self.pool.acquire().await?;
        let at = Self::moved_path(&mut conn, &s, path)
            .await?
            .unwrap_or_else(|| path.to_string());
        drop(conn);
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT c.slug AS customer, p.key AS project, d.path, v.title, v.version, an.display AS updated_by, \
             v.created_at AS updated_at, v.body \
             FROM docs d JOIN customers c ON c.id = d.customer_id LEFT JOIN projects p ON p.id = d.project_id \
             JOIN doc_versions v ON v.doc_id = d.id \
             JOIN actor_names an ON an.id = v.actor_id WHERE d.path = ",
        );
        qb.push_bind(at);
        Self::push_scope(&mut qb, &s);
        match version {
            Some(n) => qb.push(" AND v.version = ").push_bind(n),
            None => qb.push(" AND v.version = d.current_version"),
        };
        qb.build_query_as()
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| Error::NotFound(format!("doc {path:?}")))
    }

    /// Create or update a doc. If `base_version` is given it must equal the
    /// current version (0 for a new doc), or the write fails with a conflict.
    /// With a merged project's key, `path` is a path in that project, so the
    /// doc is written at the prefix its docs moved to, unless `path` already
    /// starts with it.
    #[allow(clippy::too_many_arguments)]
    pub async fn write_doc(
        &self,
        actor: &Actor,
        scope: &DocScope,
        path: &str,
        title: &str,
        body: &str,
        message: &str,
        base_version: Option<i64>,
    ) -> Result<DocSummary> {
        validate_path(path)?;
        if title.trim().is_empty() {
            return Err(Error::Invalid("title is required".into()));
        }
        let s = self.resolve_scope(actor, scope).await?;
        let mut tx = self.write_tx().await?;
        if let Some(id) = &s.project_id {
            super::projects::refuse_merged(&mut tx, id).await?;
        }
        let at = match (Self::moved_path(&mut tx, &s, path).await?, &s.doc_prefix) {
            (Some(at), _) => at,
            (None, Some(prefix)) if !path.starts_with(&format!("{prefix}/")) => {
                format!("{prefix}/{path}")
            }
            (None, _) => path.to_string(),
        };
        let path = at.as_str();
        validate_path(path)?;
        let existing: Option<(String, i64)> = sqlx::query_as(
            "SELECT id, current_version FROM docs WHERE customer_id = ?1 AND path = ?2 \
             AND ((?3 IS NULL AND project_id IS NULL) OR project_id = ?3)",
        )
        .bind(&s.customer_id)
        .bind(path)
        .bind(&s.project_id)
        .fetch_optional(&mut *tx)
        .await?;
        let current = existing.as_ref().map_or(0, |e| e.1);
        if let Some(base) = base_version
            && base != current
        {
            return Err(Error::Conflict(format!(
                "doc {path:?} is at version {current}, not {base}; re-read it and merge your change"
            )));
        }
        let now = self.clock.now();
        let version = current + 1;
        let doc_id = match existing {
            Some((id, _)) => {
                sqlx::query(
                    "UPDATE docs SET title = ?, current_version = ?, updated_at = ? WHERE id = ?",
                )
                .bind(title)
                .bind(version)
                .bind(now)
                .bind(&id)
                .execute(&mut *tx)
                .await?;
                id
            }
            None => {
                let id = new_id();
                sqlx::query(
                    "INSERT INTO docs (id, customer_id, project_id, path, title, current_version, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(&s.customer_id)
                .bind(&s.project_id)
                .bind(path)
                .bind(title)
                .bind(version)
                .bind(now)
                .bind(now)
                .execute(&mut *tx)
                .await?;
                id
            }
        };
        sqlx::query(
            "INSERT INTO doc_versions (doc_id, version, title, body, message, actor_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&doc_id)
        .bind(version)
        .bind(title)
        .bind(body)
        .bind(message)
        .bind(&actor.id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM docs_fts WHERE doc_id = ?")
            .bind(&doc_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO docs_fts (doc_id, title, body) VALUES (?, ?, ?)")
            .bind(&doc_id)
            .bind(title)
            .bind(body)
            .execute(&mut *tx)
            .await?;
        let scope = EventScope {
            customer_id: &s.customer_id,
            project_id: s.project_id.as_deref(),
            task_id: None,
            doc_id: Some(&doc_id),
        };
        self.record(
            &mut tx,
            Some(actor),
            scope,
            "doc_written",
            json!({ "version": version, "message": message }),
        )
        .await?;
        let mut qb = QueryBuilder::<Sqlite>::new(DOC_SELECT);
        qb.push(" AND d.id = ").push_bind(doc_id);
        let summary = qb.build_query_as().fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(summary)
    }

    /// Full-text search over docs visible to `actor`, best match first.
    pub async fn search_knowledge(
        &self,
        actor: &Actor,
        query: &str,
        scope: &DocScope,
        limit: i64,
    ) -> Result<Vec<DocHit>> {
        let Some(q) = fts_query(query) else {
            return Err(Error::Invalid("query has no searchable words".into()));
        };
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT c.slug AS customer, p.key AS project, d.path, d.title, \
             snippet(docs_fts, 2, '[', ']', '…', 16) AS snippet \
             FROM docs_fts JOIN docs d ON d.id = docs_fts.doc_id \
             JOIN customers c ON c.id = d.customer_id LEFT JOIN projects p ON p.id = d.project_id \
             WHERE docs_fts MATCH ",
        );
        qb.push_bind(q);
        push_visible(&mut qb, actor, "d.customer_id");
        if scope.project.is_some() {
            let s = self.resolve_scope(actor, scope).await?;
            Self::push_scope(&mut qb, &s);
        } else if let Some(slug) = &scope.customer {
            // Customer scope searches the customer's own docs and all its projects' docs.
            let c = self.resolve_customer(actor, slug).await?;
            qb.push(" AND d.customer_id = ").push_bind(c.id);
        }
        qb.push(" ORDER BY rank LIMIT ")
            .push_bind(limit.clamp(1, 100));
        Ok(qb.build_query_as().fetch_all(&self.pool).await?)
    }

    /// Every doc's current version, for export. Not access-checked; CLI only.
    pub async fn all_docs_for_export(
        &self,
    ) -> Result<Vec<(String, Option<String>, String, String, i64, String)>> {
        Ok(sqlx::query_as(
            "SELECT c.slug, p.key, d.path, v.title, v.version, v.body FROM docs d \
             JOIN customers c ON c.id = d.customer_id LEFT JOIN projects p ON p.id = d.project_id \
             JOIN doc_versions v ON v.doc_id = d.id AND v.version = d.current_version \
             ORDER BY c.slug, p.key, d.path",
        )
        .fetch_all(&self.pool)
        .await?)
    }
}
