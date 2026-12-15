-- Extend knowledge search to task handoffs and review findings (AB-583).
-- Rebuilds `doc_sections_fts` with `source`, `source_id` and `task_id`
-- UNINDEXED columns while preserving any doc rows already indexed by AB-582.
-- Existing handoffs and review findings are backfilled once in a transaction
-- on startup in `Service::open_with`.

ALTER TABLE doc_sections_fts RENAME TO doc_sections_fts_old;

CREATE VIRTUAL TABLE doc_sections_fts USING fts5 (
    source UNINDEXED,
    source_id UNINDEXED,
    task_id UNINDEXED,
    position UNINDEXED,
    title,
    heading,
    body
);

INSERT INTO doc_sections_fts (source, source_id, task_id, position, title, heading, body)
SELECT 'doc', doc_id, '', position, title, heading, body
FROM doc_sections_fts_old;

DROP TABLE doc_sections_fts_old;

-- Tracks which sources (`doc`, `handoff`, `review`) have already been
-- backfilled or written, so startup checks stay O(1) and never repeat a fill
-- when existing rows produce no index entries (such as reviews with empty
-- findings).
CREATE TABLE knowledge_backfill (
    source  TEXT PRIMARY KEY,
    done_at INTEGER NOT NULL
);

INSERT INTO knowledge_backfill (source, done_at)
SELECT 'doc', 0
WHERE EXISTS (SELECT 1 FROM doc_sections_fts WHERE source = 'doc');

-- Maps each replaceable indexed item (`('doc', doc_id)` or
-- `('handoff', task_id)`) to its `doc_sections_fts` rowids so replacing a doc
-- or handoff deletes by rowid instead of scanning the FTS table on UNINDEXED
-- columns.
CREATE TABLE knowledge_fts_rowids (
    source    TEXT NOT NULL,
    item_key  TEXT NOT NULL,
    fts_rowid INTEGER NOT NULL,
    PRIMARY KEY (source, item_key, fts_rowid)
) WITHOUT ROWID;

INSERT INTO knowledge_fts_rowids (source, item_key, fts_rowid)
SELECT 'doc', source_id, rowid
FROM doc_sections_fts
WHERE source = 'doc';

CREATE INDEX group_selections_handoff ON group_selections (handoff_id)
    WHERE handoff_id IS NOT NULL;
