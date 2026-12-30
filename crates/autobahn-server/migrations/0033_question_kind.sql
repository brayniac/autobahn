-- What kind of owner question it is (AB-3986): 'decision' (the owner picks
-- an option) or 'action' (something only the owner can do; the question is
-- one line saying what, the options default to done/wont, and the web inbox
-- lists it as a "Waiting on you" to-do rather than a question card).
-- Existing rows are decisions.
ALTER TABLE owner_questions ADD COLUMN kind TEXT NOT NULL DEFAULT 'decision'
    CHECK (kind IN ('decision', 'action'));

-- Rollback without restoring a backup: stop autobahn-server, drop the
-- column, delete this migration's row from _sqlx_migrations (version 33),
-- then start the previous version. The statements are in CHANGELOG.md.
