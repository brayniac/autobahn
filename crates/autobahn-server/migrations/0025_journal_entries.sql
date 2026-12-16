-- Copies of a project repository's docs/journal entries, written by
-- `autobahn-client journal-sync` (AB-584; docs/design.md, "Journal sync").
-- They are indexed in doc_sections_fts and knowledge_fts_rowids with source
-- 'journal' and journal_entries.id as source_id and item_key. Both tables
-- start empty, so there is nothing to backfill.
--
-- Rollback without restoring a backup: stop autobahn-server, delete the
-- source = 'journal' rows of doc_sections_fts and knowledge_fts_rowids, drop
-- journal_entries and journal_syncs, delete this migration's row from
-- _sqlx_migrations (version 25), then start the previous version. Nothing is
-- lost that a sync does not restore. See CHANGELOG.md.

-- One row per synced project. journal_entries holds the project's whole
-- journal at commit_sha, so an entry's commit is this one.
CREATE TABLE journal_syncs (
    project_id TEXT PRIMARY KEY REFERENCES projects(id),
    repo       TEXT NOT NULL,
    commit_sha TEXT NOT NULL,
    actor_id   TEXT NOT NULL REFERENCES actors(id),
    synced_at  INTEGER NOT NULL
);

CREATE TABLE journal_entries (
    id         TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(id),
    path       TEXT NOT NULL,
    sha256     TEXT NOT NULL,
    title      TEXT NOT NULL,
    status     TEXT,
    opened     TEXT,
    updated    TEXT,
    body       TEXT NOT NULL,
    UNIQUE (project_id, path)
);
