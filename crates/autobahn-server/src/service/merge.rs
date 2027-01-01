//! Merging one project into another. See docs/design.md, "Merging a project
//! into another".

use std::collections::BTreeSet;

use serde_json::json;
use sqlx::{QueryBuilder, Sqlite, SqliteConnection};

use super::docs::validate_path;
use super::projects::push_key_match;
use super::workstreams::normalize_slug;
use super::{EventScope, Service};
use crate::error::{Error, Result};
use crate::model::{EffectiveTraining, ProjectMerge, RefRun, SlugChange, ts};

/// Appended to a merged project's key. `validate_key` allows no `_`, so no
/// other project can have such a key.
const MERGED_SUFFIX: &str = "_MERGED";

/// Events about the project's own row, which stay with it. Every other event
/// of the project moves.
const OWN_EVENTS: &str = "('project_created', 'project_updated', 'project_renamed', \
    'project_merged', 'training_changed')";

/// The options of [`Service::merge_project`].
#[derive(Debug, Clone, Default)]
pub struct MergeOptions {
    /// Workstream, by slug in the destination after the move, for moved
    /// tasks that have none.
    pub workstream: Option<String>,
    /// Path prefix for moved docs. Default: the source's key in lower case.
    pub doc_prefix: Option<String>,
    /// Merge even though the effective training settings differ.
    pub force_training: bool,
    /// Make every check and change, report, then roll back.
    pub dry_run: bool,
}

#[derive(sqlx::FromRow)]
struct Side {
    id: String,
    customer_id: String,
    key: String,
    repo: Option<String>,
    next_number: i64,
    summary: String,
    merged_into: Option<String>,
    training: bool,
    own_setting: bool,
}

impl Side {
    fn training(&self) -> EffectiveTraining {
        EffectiveTraining {
            project: self.key.clone(),
            training: self.training,
            source: if self.own_setting {
                "project"
            } else {
                "customer"
            }
            .into(),
        }
    }
}

async fn side(conn: &mut SqliteConnection, key: &str) -> Result<Side> {
    let key = key.to_ascii_uppercase();
    let mut qb = QueryBuilder::<Sqlite>::new(
        "SELECT p.id, p.customer_id, p.key, p.repo, p.next_number, p.summary, p.merged_into, \
         COALESCE(p.training, c.training_opt_in) != 0 AS training, \
         p.training IS NOT NULL AS own_setting \
         FROM projects p JOIN customers c ON c.id = p.customer_id WHERE ",
    );
    push_key_match(&mut qb, &key);
    let s: Side = qb
        .build_query_as()
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| Error::NotFound(format!("project {key:?}")))?;
    if s.merged_into.is_some() {
        return Err(Error::Conflict(format!(
            "{} is what is left of a merged project; it cannot be merged again",
            s.key
        )));
    }
    Ok(s)
}

/// `moves` as runs of consecutive numbers.
fn runs(from: &str, to: &str, moves: &[(String, i64, i64)]) -> Vec<RefRun> {
    let mut out: Vec<(i64, i64, i64)> = Vec::new();
    for &(_, old, new) in moves {
        match out.last_mut() {
            Some((o, n, count)) if *o + *count == old && *n + *count == new => *count += 1,
            _ => out.push((old, new, 1)),
        }
    }
    out.into_iter()
        .map(|(o, n, count)| RefRun {
            from: format!("{from}-{o}"),
            to: format!("{to}-{n}"),
            from_last: format!("{from}-{}", o + count - 1),
            to_last: format!("{to}-{}", n + count - 1),
            count,
        })
        .collect()
}

impl Service {
    /// Move every task, doc, workstream and lead-usage window of `source`
    /// into `dest`, and leave `source` empty and `done` under the key
    /// `<SOURCE>_MERGED`. Admin CLI only, so it takes no actor. The module's
    /// design section says what each table gets and what is refused.
    pub async fn merge_project(
        &self,
        source: &str,
        dest: &str,
        opts: &MergeOptions,
    ) -> Result<ProjectMerge> {
        let now = self.clock.now();
        let mut tx = self.write_tx().await?;

        let typed = source.to_ascii_uppercase();
        let merged_already: Option<String> = sqlx::query_scalar(
            "SELECT p.key FROM project_key_aliases a JOIN projects p ON p.id = a.project_id \
             WHERE a.key = ? AND a.merged = 1",
        )
        .bind(&typed)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(into) = merged_already {
            return Err(Error::Conflict(format!(
                "{typed} was already merged into {into}; to merge {into}, name it"
            )));
        }
        let src = side(&mut tx, source).await?;
        let dst = side(&mut tx, dest).await?;
        if src.id == dst.id {
            return Err(Error::Invalid(format!(
                "source and destination are the same project, {}",
                src.key
            )));
        }
        if src.customer_id != dst.customer_id {
            return Err(Error::Conflict(format!(
                "{} and {} belong to different customers; a merge would show one customer's work \
                 to the other's members",
                src.key, dst.key
            )));
        }
        let lower = src.key.to_ascii_lowercase();
        let prefix = opts.doc_prefix.clone().unwrap_or_else(|| lower.clone());
        validate_path(&prefix)?;

        let leased: Vec<String> = sqlx::query_scalar(
            "SELECT ? || '-' || number FROM tasks WHERE project_id = ? \
             AND lease_actor_id IS NOT NULL AND lease_expires_at > ? ORDER BY number",
        )
        .bind(&src.key)
        .bind(&src.id)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        if !leased.is_empty() {
            return Err(Error::Conflict(format!(
                "tasks with a live lease: {}; wait for them to be released",
                leased.join(", ")
            )));
        }
        // A finished group without a selection can be reopened by
        // add_group_jobs while its task is open.
        let groups: Vec<String> = sqlx::query_scalar(concat!(
            "SELECT g.id || ' (' || ? || '-' || t.number || ', ' || g.state || ')' \
             FROM attempt_groups g JOIN tasks t ON t.id = g.task_id WHERE t.project_id = ? \
             AND (g.state IN ('open', 'abandoning') OR (g.state = 'finished' \
               AND t.state NOT IN ",
            closed_task_states!(),
            " AND NOT EXISTS (SELECT 1 FROM group_selections s WHERE s.group_id = g.id))) \
             ORDER BY t.number, g.id",
        ))
        .bind(&src.key)
        .bind(&src.id)
        .fetch_all(&mut *tx)
        .await?;
        if !groups.is_empty() {
            return Err(Error::Conflict(format!(
                "attempt groups that can still run jobs: {}; select an attempt or abandon them \
                 first, because their prompt names the task's present ref",
                groups.join(", ")
            )));
        }
        if src.training != dst.training && !opts.force_training {
            return Err(Error::Conflict(format!(
                "training settings differ: {}; {}. Pass --force-training to merge anyway",
                src.training(),
                dst.training()
            )));
        }

        // Former refs, before the numbers change. A key merged into the
        // source earlier needs no row for the source's present tasks: a ref
        // names a number that project had, and its own merge wrote the rows
        // for the numbers it had.
        let renamed_from: Vec<String> = sqlx::query_scalar(
            "SELECT key FROM project_key_aliases WHERE project_id = ? AND merged = 0 ORDER BY key",
        )
        .bind(&src.id)
        .fetch_all(&mut *tx)
        .await?;
        let mut ref_aliases = 0;
        for key in std::iter::once(&src.key).chain(&renamed_from) {
            ref_aliases += sqlx::query(
                "INSERT INTO task_ref_aliases (key, number, task_id) \
                 SELECT ?, number, id FROM tasks WHERE project_id = ?",
            )
            .bind(key)
            .bind(&src.id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }

        // Former workstream slugs, before any colliding slug is renamed.
        // Every workstream that moves gets a row, renamed or not, because a
        // later merge can rename a slug that did not collide here.
        //
        // Every key the source's projects had, those merged into it earlier
        // included. Their merges wrote rows for the workstreams they had then,
        // but not for a slug the source has since: without a row here the key
        // names the destination's own workstream of that slug, which is a
        // different one. A key whose row for a slug already exists keeps it:
        // that row already names the key's original workstream (moved by id
        // here), whereas the source's own workstream of that slug can be a
        // different one after an earlier collision.
        let merged_from: Vec<String> = sqlx::query_scalar(
            "SELECT key FROM project_key_aliases WHERE project_id = ? AND merged = 1 ORDER BY key",
        )
        .bind(&src.id)
        .fetch_all(&mut *tx)
        .await?;
        let mut workstream_slug_aliases = 0;
        for key in std::iter::once(&src.key)
            .chain(&renamed_from)
            .chain(&merged_from)
        {
            workstream_slug_aliases += sqlx::query(
                "INSERT OR IGNORE INTO workstream_slug_aliases (key, slug, workstream_id) \
                 SELECT ?, slug, id FROM workstreams WHERE project_id = ?",
            )
            .bind(key)
            .bind(&src.id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }

        // Workstreams before tasks: a trigger refuses a task whose
        // workstream is in another project.
        let (workstreams, renamed_workstreams) =
            move_workstreams(&mut tx, &src, &dst, &lower).await?;

        let tasks: Vec<(String, i64)> =
            sqlx::query_as("SELECT id, number FROM tasks WHERE project_id = ? ORDER BY number")
                .bind(&src.id)
                .fetch_all(&mut *tx)
                .await?;
        let moves: Vec<(String, i64, i64)> = tasks
            .into_iter()
            .zip(dst.next_number..)
            .map(|((id, old), new)| (id, old, new))
            .collect();
        for (id, _, new) in &moves {
            sqlx::query(
                "UPDATE tasks SET project_id = ?, number = ?, \
                 training_withheld = MAX(training_withheld, ?) WHERE id = ?",
            )
            .bind(&dst.id)
            .bind(new)
            .bind(!src.training)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }

        let workstream = opts.workstream.as_deref().map(normalize_slug).transpose()?;
        let mut workstream_set = 0;
        if let Some(slug) = &workstream {
            let ws: String =
                sqlx::query_scalar("SELECT id FROM workstreams WHERE project_id = ? AND slug = ?")
                    .bind(&dst.id)
                    .bind(slug)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or_else(|| {
                        Error::NotFound(format!("workstream {slug:?} in project {}", dst.key))
                    })?;
            for (id, _, _) in &moves {
                workstream_set += sqlx::query(
                    "UPDATE tasks SET workstream_id = ? WHERE id = ? AND workstream_id IS NULL",
                )
                .bind(&ws)
                .bind(id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            }
        }

        let docs = move_docs(&mut tx, &src, &dst, &prefix).await?;

        let events = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE events SET project_id = ? WHERE project_id = ? AND kind NOT IN {OWN_EVENTS}"
        )))
        .bind(&dst.id)
        .bind(&src.id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let lead_usage = sqlx::query("UPDATE lead_usage SET project_id = ? WHERE project_id = ?")
            .bind(&dst.id)
            .bind(&src.id)
            .execute(&mut *tx)
            .await?
            .rows_affected();

        // A merged project has no leads: its lead leases and last releases
        // go. The target's own lease rows are kept.
        sqlx::query("DELETE FROM lead_leases WHERE project_id = ?")
            .bind(&src.id)
            .execute(&mut *tx)
            .await?;

        // Project-scoped memories (docs/memory.md Section 1) follow their
        // project, or readers of the target never see them. Both projects
        // belong to one customer (checked above), so the
        // memories_project_customer_update trigger accepts the move.
        sqlx::query("UPDATE memories SET project_id = ? WHERE project_id = ?")
            .bind(&dst.id)
            .bind(&src.id)
            .execute(&mut *tx)
            .await?;

        // A detector silenced in the source stays silenced for its tasks in
        // the target (docs/stuck-scan.md). A silence is per project, so it
        // then covers the target's own tasks too. The target's own silence,
        // if it has one, is kept. The source's open findings are cleared by
        // the next scan, and the target refiles the same shapes quietly.
        sqlx::query(
            "INSERT OR IGNORE INTO stuck_silences \
             (project_id, detector, actor_id, reason, created_at) \
             SELECT ?, detector, actor_id, reason, created_at FROM stuck_silences \
             WHERE project_id = ?",
        )
        .bind(&dst.id)
        .bind(&src.id)
        .execute(&mut *tx)
        .await?;

        let (journal_entries, journal_entries_deleted) =
            super::journal::merge_journal(&mut tx, &src.id, &dst.id).await?;

        let mut keys: Vec<String> =
            sqlx::query_scalar("SELECT key FROM project_key_aliases WHERE project_id = ?")
                .bind(&src.id)
                .fetch_all(&mut *tx)
                .await?;
        keys.push(src.key.clone());
        keys.sort();
        // Keys merged into the source earlier keep their own prefix below
        // this one.
        sqlx::query(
            "UPDATE project_key_aliases SET project_id = ?1, merged = 1, \
             doc_prefix = CASE WHEN merged = 1 THEN ?2 || '/' || doc_prefix ELSE ?2 END \
             WHERE project_id = ?3",
        )
        .bind(&dst.id)
        .bind(&prefix)
        .bind(&src.id)
        .execute(&mut *tx)
        .await?;
        let source_key = format!("{}{MERGED_SUFFIX}", src.key);
        let refs = runs(&src.key, &dst.key, &moves);
        let mut note = format!("Merged into {} on {}", dst.key, &ts::fmt(now)[..10]);
        if !refs.is_empty() {
            let list: Vec<String> = refs.iter().map(RefRun::to_string).collect();
            note.push_str(&format!(": {}", list.join(", ")));
        }
        note.push('.');
        if !src.summary.is_empty() {
            note.push_str("\n\n");
            note.push_str(&src.summary);
        }
        sqlx::query(
            "UPDATE projects SET key = ?, status = 'done', summary = ?, merged_into = ?, \
             updated_at = ? WHERE id = ?",
        )
        .bind(&source_key)
        .bind(&note)
        .bind(&dst.id)
        .bind(now)
        .bind(&src.id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO project_key_aliases (key, project_id, created_at, merged, doc_prefix) \
             VALUES (?, ?, ?, 1, ?)",
        )
        .bind(&src.key)
        .bind(&dst.id)
        .bind(now)
        .bind(&prefix)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE projects SET next_number = ?, updated_at = ? WHERE id = ?")
            .bind(dst.next_number + moves.len() as i64)
            .bind(now)
            .bind(&dst.id)
            .execute(&mut *tx)
            .await?;

        let report = ProjectMerge {
            from: src.key.clone(),
            to: dst.key.clone(),
            source_key,
            keys,
            refs,
            tasks: moves.len() as u64,
            ref_aliases,
            workstream_slug_aliases,
            docs,
            doc_prefix: prefix,
            workstreams,
            renamed_workstreams,
            workstream,
            workstream_set,
            events,
            lead_usage,
            journal_entries,
            journal_entries_deleted,
            withheld_tasks: if src.training { 0 } else { moves.len() as u64 },
            training: [src.training(), dst.training()],
            forced_training: opts.force_training,
            repos: [src.repo.clone(), dst.repo.clone()],
            dry_run: opts.dry_run,
        };
        self.record(
            &mut tx,
            None,
            EventScope {
                customer_id: &dst.customer_id,
                project_id: Some(&dst.id),
                ..Default::default()
            },
            "project_merged",
            json!({
                "from": report.from,
                "to": report.to,
                "keys": report.keys,
                "source_key": report.source_key,
                "refs": report.refs,
                "tasks": report.tasks,
                "workstream_slug_aliases": report.workstream_slug_aliases,
                "docs": report.docs,
                "doc_prefix": report.doc_prefix,
                "events": report.events,
                "lead_usage": report.lead_usage,
                "journal_entries": report.journal_entries,
                "journal_entries_deleted": report.journal_entries_deleted,
                "workstreams": report.workstreams,
                "renamed_workstreams": report.renamed_workstreams,
                "workstream": report.workstream,
                "training": report.training,
                "forced_training": report.forced_training,
                "withheld_tasks": report.withheld_tasks,
            }),
        )
        .await?;
        if opts.dry_run {
            tx.rollback().await?;
        } else {
            tx.commit().await?;
        }
        Ok(report)
    }

    /// All current keys and `project_key_aliases` (`merged = 0` rename aliases
    /// and `merged = 1` merge aliases) belonging to every project matching
    /// `keys` (by current key or alias), plus every project merged (directly
    /// or transitively) into any of them.
    pub(crate) async fn hidden_project_keys_and_aliases(
        &self,
        keys: &[String],
    ) -> Result<Vec<String>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let keys = serde_json::to_string(keys).map_err(anyhow::Error::from)?;
        Ok(sqlx::query_scalar(
            "WITH RECURSIVE hidden_ids (id) AS ( \
               SELECT id FROM projects WHERE key IN (SELECT value FROM json_each(?1)) \
               UNION \
               SELECT project_id FROM project_key_aliases WHERE key IN (SELECT value FROM json_each(?1)) \
               UNION \
               SELECT s.id FROM projects s JOIN hidden_ids h ON s.merged_into = h.id \
             ) \
             SELECT key FROM projects WHERE id IN (SELECT id FROM hidden_ids) \
             UNION \
             SELECT key FROM project_key_aliases WHERE project_id IN (SELECT id FROM hidden_ids)",
        )
        .bind(keys)
        .fetch_all(&self.pool)
        .await?)
    }
}

/// Move `src`'s workstreams, renaming a slug `dst` already has. Returns how
/// many moved and the renames.
async fn move_workstreams(
    tx: &mut SqliteConnection,
    src: &Side,
    dst: &Side,
    lower: &str,
) -> Result<(u64, Vec<SlugChange>)> {
    let slugs = "SELECT slug FROM workstreams WHERE project_id = ? ORDER BY slug";
    let ours: Vec<String> = sqlx::query_scalar(slugs)
        .bind(&src.id)
        .fetch_all(&mut *tx)
        .await?;
    let theirs: BTreeSet<String> = sqlx::query_scalar(slugs)
        .bind(&dst.id)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
    let mut renamed = Vec::new();
    for from in ours.iter().filter(|s| theirs.contains(*s)) {
        let to = format!("{lower}-{from}");
        if theirs.contains(&to) || ours.contains(&to) || normalize_slug(&to).is_err() {
            return Err(Error::Conflict(format!(
                "workstream {from:?} is in both projects, and {to:?} is taken or over the length \
                 limit, so it has no slug in {}",
                dst.key
            )));
        }
        sqlx::query("UPDATE workstreams SET slug = ? WHERE project_id = ? AND slug = ?")
            .bind(&to)
            .bind(&src.id)
            .bind(from)
            .execute(&mut *tx)
            .await?;
        renamed.push(SlugChange {
            from: from.clone(),
            to,
        });
    }
    let moved = sqlx::query("UPDATE workstreams SET project_id = ? WHERE project_id = ?")
        .bind(&dst.id)
        .bind(&src.id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    Ok((moved, renamed))
}

/// Move `src`'s docs under `prefix`. Refused, with the paths, when one
/// exists in `dst` or is not a valid path.
async fn move_docs(tx: &mut SqliteConnection, src: &Side, dst: &Side, prefix: &str) -> Result<u64> {
    let paths: Vec<(String, bool)> = sqlx::query_as(
        "SELECT ?1 || '/' || d.path, \
         EXISTS (SELECT 1 FROM docs x WHERE x.project_id = ?2 AND x.path = ?1 || '/' || d.path) \
         FROM docs d WHERE d.project_id = ?3 ORDER BY d.path",
    )
    .bind(prefix)
    .bind(&dst.id)
    .bind(&src.id)
    .fetch_all(&mut *tx)
    .await?;
    let bad: Vec<&str> = paths
        .iter()
        .filter(|(p, taken)| *taken || validate_path(p).is_err())
        .map(|(p, _)| p.as_str())
        .collect();
    if !bad.is_empty() {
        return Err(Error::Conflict(format!(
            "doc paths that exist in {} or are too long: {}; pass another --doc-prefix",
            dst.key,
            bad.join(", ")
        )));
    }
    Ok(
        sqlx::query("UPDATE docs SET project_id = ?, path = ? || '/' || path WHERE project_id = ?")
            .bind(&dst.id)
            .bind(prefix)
            .bind(&src.id)
            .execute(&mut *tx)
            .await?
            .rows_affected(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_split_at_a_gap() {
        let m = |o, n| (String::new(), o, n);
        let r = runs("OLD", "NEW", &[m(1, 8), m(2, 9), m(5, 10)]);
        let text: Vec<String> = r.iter().map(RefRun::to_string).collect();
        assert_eq!(text, ["OLD-1..OLD-2 are NEW-8..NEW-9", "OLD-5 is NEW-10"]);
        assert!(runs("OLD", "NEW", &[]).is_empty());
    }
}
