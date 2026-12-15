-- Knowledge search by markdown section (AB-582). Replaces whole-doc
-- `docs_fts` with one row per section of each doc's current version.
-- Existing docs are backfilled once in a transaction on startup in
-- `Service::open_with`.
DROP TABLE docs_fts;

CREATE VIRTUAL TABLE doc_sections_fts USING fts5 (
    doc_id UNINDEXED,
    position UNINDEXED,
    title,
    heading,
    body
);
