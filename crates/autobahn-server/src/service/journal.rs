//! Copies of a project repository's `docs/journal` entries, for
//! `search_knowledge`. `autobahn-client journal-sync` reads them from git and
//! sends them; the server never reads the repository. See docs/design.md,
//! "Journal sync".

use std::collections::{HashMap, HashSet};

use autobahn_types::journal::{
    EntryHash, JournalState, JournalSync, JournalSyncAck, JournalSynced, MAX_ENTRIES,
    MAX_ENTRY_BYTES, MAX_TOTAL_BYTES, entry_meta, entry_text, valid_entry_path,
};
use autobahn_types::repo::normalize_url;
use autobahn_types::{redact_repo_url, valid_commit_sha};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::docs::{delete_indexed_sections, insert_titled_sections};
use super::{EventScope, Service, new_id};
use crate::error::{Error, Result};
use crate::model::Actor;

impl Service {
    /// What the server holds of project `key`'s journal: the last sync and
    /// the hash of each entry.
    pub async fn journal_state(&self, actor: &Actor, key: &str) -> Result<JournalState> {
        let p = self.resolve_project(actor, key).await?;
        // One read transaction, so the commit and the hashes are of the same
        // sync.
        let mut tx = self.pool.begin().await?;
        let repo: Option<String> = sqlx::query_scalar("SELECT repo FROM projects WHERE id = ?")
            .bind(&p.id)
            .fetch_one(&mut *tx)
            .await?;
        let synced: Option<(String, String)> =
            sqlx::query_as("SELECT repo, commit_sha FROM journal_syncs WHERE project_id = ?")
                .bind(&p.id)
                .fetch_optional(&mut *tx)
                .await?;
        let entries: Vec<(String, String)> = sqlx::query_as(
            "SELECT path, sha256 FROM journal_entries WHERE project_id = ? ORDER BY path",
        )
        .bind(&p.id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(JournalState {
            project: p.key,
            repo,
            synced: synced.map(|(repo, commit)| JournalSynced { repo, commit }),
            entries: entries
                .into_iter()
                .map(|(path, sha256)| EntryHash { path, sha256 })
                .collect(),
        })
    }

    /// Make the stored journal of project `key` equal to `new.entries`.
    ///
    /// Refused for a held actor, when `new.repo` is not the project's `repo`,
    /// and when the stored commit is not `new.base_commit`, the one the
    /// caller compared `new.commit` with. The server has no repository, so it
    /// takes the caller's word that `new.commit` is not older than that.
    /// Sending a sync again after it was applied changes nothing: the stored
    /// commit is then `new.commit`.
    pub async fn sync_journal(
        &self,
        actor: &Actor,
        key: &str,
        new: &JournalSync,
    ) -> Result<JournalSyncAck> {
        if actor.is_held() {
            return Err(Error::Forbidden(format!(
                "{} is held and cannot sync a journal: every reader of the project finds the \
                 entries with search_knowledge, so a sync needs a trusted actor",
                actor.display
            )));
        }
        validate(new)?;
        let p = self.resolve_project(actor, key).await?;
        let mut tx = self.write_tx().await?;
        super::projects::refuse_merged(&mut tx, &p.id).await?;
        let repo: Option<String> = sqlx::query_scalar("SELECT repo FROM projects WHERE id = ?")
            .bind(&p.id)
            .fetch_one(&mut *tx)
            .await?;
        match &repo {
            None => {
                return Err(Error::Conflict(format!(
                    "project {} has no repo; set it with update_project",
                    p.key
                )));
            }
            Some(r) if normalize_url(r) != normalize_url(&new.repo) => {
                return Err(Error::Conflict(format!(
                    "project {}'s repo is {r}, not {}",
                    p.key,
                    redact_repo_url(&new.repo)
                )));
            }
            Some(_) => {}
        }
        let stored: Option<String> =
            sqlx::query_scalar("SELECT commit_sha FROM journal_syncs WHERE project_id = ?")
                .bind(&p.id)
                .fetch_optional(&mut *tx)
                .await?;
        let commit = new.commit.to_ascii_lowercase();
        if stored != new.base_commit && stored.as_ref() != Some(&commit) {
            return Err(Error::Conflict(format!(
                "another sync changed project {}'s journal: it is at commit {}, not {}; run the \
                 sync again",
                p.key,
                stored.as_deref().unwrap_or("none"),
                new.base_commit.as_deref().unwrap_or("none")
            )));
        }

        let rows: Vec<(String, String, String, i64)> = sqlx::query_as(
            "SELECT path, id, sha256, LENGTH(CAST(body AS BLOB)) \
             FROM journal_entries WHERE project_id = ?",
        )
        .bind(&p.id)
        .fetch_all(&mut *tx)
        .await?;
        let mut old: HashMap<String, (String, String, usize)> = rows
            .into_iter()
            .map(|(path, id, sha256, len)| (path, (id, sha256, len.max(0) as usize)))
            .collect();
        let mut ack = JournalSyncAck::default();
        let mut total_bytes: usize = 0;
        for e in &new.entries {
            let before = old.remove(&e.path);
            if let Some((_, h, len)) = &before
                && *h == e.sha256
            {
                total_bytes = total_bytes.saturating_add(*len);
                if total_bytes > MAX_TOTAL_BYTES {
                    return Err(Error::Invalid(format!(
                        "{total_bytes} bytes of journal entries; the limit is {MAX_TOTAL_BYTES}"
                    )));
                }
                ack.unchanged += 1;
                continue;
            }
            let Some(body) = &e.body else {
                return Err(Error::Conflict(format!(
                    "{} was sent without its text, and the server does not have it; run the sync \
                     again",
                    e.path
                )));
            };
            total_bytes = total_bytes.saturating_add(body.len());
            if total_bytes > MAX_TOTAL_BYTES {
                return Err(Error::Invalid(format!(
                    "{total_bytes} bytes of journal entries; the limit is {MAX_TOTAL_BYTES}"
                )));
            }
            let meta = entry_meta(body);
            let title = meta.title.unwrap_or_else(|| file_stem(&e.path).to_string());
            let id = match before {
                Some((id, _, _)) => {
                    ack.changed += 1;
                    delete_indexed_sections(&mut tx, "journal", &id).await?;
                    id
                }
                None => {
                    ack.added += 1;
                    new_id()
                }
            };
            sqlx::query(
                "INSERT INTO journal_entries \
                 (id, project_id, path, sha256, title, status, opened, updated, body) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT (id) DO UPDATE SET sha256 = excluded.sha256, \
                 title = excluded.title, status = excluded.status, opened = excluded.opened, \
                 updated = excluded.updated, body = excluded.body",
            )
            .bind(&id)
            .bind(&p.id)
            .bind(&e.path)
            .bind(&e.sha256)
            .bind(&title)
            .bind(&meta.status)
            .bind(&meta.opened)
            .bind(&meta.updated)
            .bind(body)
            .execute(&mut *tx)
            .await?;
            insert_titled_sections(&mut tx, "journal", &id, &title, entry_text(body)).await?;
        }
        ack.removed = old.len();
        for (id, _, _) in old.values() {
            delete_journal_entry(&mut tx, id).await?;
        }

        let now = self.clock.now();
        let repo = redact_repo_url(&new.repo);
        sqlx::query(
            "INSERT INTO journal_syncs (project_id, repo, commit_sha, actor_id, synced_at) \
             VALUES (?, ?, ?, ?, ?) \
             ON CONFLICT (project_id) DO UPDATE SET repo = excluded.repo, \
             commit_sha = excluded.commit_sha, actor_id = excluded.actor_id, \
             synced_at = excluded.synced_at",
        )
        .bind(&p.id)
        .bind(&repo)
        .bind(&commit)
        .bind(&actor.id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        // A sync that only moves the commit is not activity.
        if ack.added + ack.changed + ack.removed > 0 {
            let scope = EventScope {
                customer_id: &p.customer_id,
                project_id: Some(&p.id),
                ..Default::default()
            };
            self.record(
                &mut tx,
                Some(actor),
                scope,
                "journal_synced",
                json!({
                    "repo": repo,
                    "commit": commit,
                    "from_commit": stored,
                    "added": ack.added,
                    "changed": ack.changed,
                    "removed": ack.removed,
                }),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(ack)
    }
}

/// Delete one entry and its index rows.
async fn delete_journal_entry(tx: &mut sqlx::SqliteConnection, id: &str) -> Result<()> {
    delete_indexed_sections(tx, "journal", id).await?;
    sqlx::query("DELETE FROM journal_entries WHERE id = ?")
        .bind(id)
        .execute(tx)
        .await?;
    Ok(())
}

/// Give `dst` the journal of `src`, which is being merged into it. A project
/// has one journal, that of its own `repo`, so if `dst` has been synced
/// `src`'s copy is deleted instead. Returns how many entries moved and how
/// many were deleted.
pub(super) async fn merge_journal(
    tx: &mut sqlx::SqliteConnection,
    src: &str,
    dst: &str,
) -> Result<(u64, u64)> {
    let dst_synced: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM journal_syncs WHERE project_id = ?)")
            .bind(dst)
            .fetch_one(&mut *tx)
            .await?;
    if dst_synced {
        let ids: Vec<String> =
            sqlx::query_scalar("SELECT id FROM journal_entries WHERE project_id = ?")
                .bind(src)
                .fetch_all(&mut *tx)
                .await?;
        for id in &ids {
            delete_journal_entry(tx, id).await?;
        }
        sqlx::query("DELETE FROM journal_syncs WHERE project_id = ?")
            .bind(src)
            .execute(&mut *tx)
            .await?;
        return Ok((0, ids.len() as u64));
    }
    sqlx::query("UPDATE journal_syncs SET project_id = ? WHERE project_id = ?")
        .bind(dst)
        .bind(src)
        .execute(&mut *tx)
        .await?;
    let moved = sqlx::query("UPDATE journal_entries SET project_id = ? WHERE project_id = ?")
        .bind(dst)
        .bind(src)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    Ok((moved, 0))
}

fn file_stem(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.strip_suffix(".md").unwrap_or(name)
}

/// The checks that need no database. The client applies the same limits and
/// leaves out what is over them, so a refusal here is a client that did not.
fn validate(new: &JournalSync) -> Result<()> {
    if !(valid_commit_sha(&new.commit) && matches!(new.commit.len(), 40 | 64)) {
        return Err(Error::Invalid(format!(
            "commit must be a full commit SHA: {:?}",
            new.commit
        )));
    }
    if new.entries.len() > MAX_ENTRIES {
        return Err(Error::Invalid(format!(
            "{} journal entries; the limit is {MAX_ENTRIES}",
            new.entries.len()
        )));
    }
    let mut seen = HashSet::with_capacity(new.entries.len());
    let mut total = 0;
    for e in &new.entries {
        if !valid_entry_path(&e.path) {
            return Err(Error::Invalid(format!(
                "{:?} is not a journal entry's path (docs/journal/<name>.md)",
                e.path
            )));
        }
        if !seen.insert(&e.path) {
            return Err(Error::Invalid(format!("{} is listed twice", e.path)));
        }
        let Some(body) = &e.body else { continue };
        if body.len() > MAX_ENTRY_BYTES {
            return Err(Error::Invalid(format!(
                "{} is {} bytes; the limit is {MAX_ENTRY_BYTES}",
                e.path,
                body.len()
            )));
        }
        total += body.len();
        if hex::encode(Sha256::digest(body.as_bytes())) != e.sha256 {
            return Err(Error::Invalid(format!(
                "{}'s sha256 is not that of its text",
                e.path
            )));
        }
    }
    if total > MAX_TOTAL_BYTES {
        return Err(Error::Invalid(format!(
            "{total} bytes of journal entries; the limit is {MAX_TOTAL_BYTES}"
        )));
    }
    Ok(())
}
