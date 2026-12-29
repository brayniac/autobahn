-- What a blocked task waits on (AB-3697): 'person' (a decision or action only
-- a person can give) or 'external' (a machine or the clock: a parked
-- experiment, a backfill, a sampler). NULL is unset and behaves as before:
-- the attention feed lists the task. attention's blocked kind leaves out
-- 'external'. No backfill.
--
-- The value is meaningful only while the task is blocked: the trigger clears
-- it whenever the state changes to anything else, so a task that returns to
-- work does not carry a stale wait.
ALTER TABLE tasks ADD COLUMN blocked_on TEXT
    CHECK (blocked_on IS NULL OR blocked_on IN ('person', 'external'));

CREATE TRIGGER tasks_blocked_on_cleared
AFTER UPDATE OF state ON tasks
WHEN NEW.state <> 'blocked' AND NEW.blocked_on IS NOT NULL
BEGIN
    UPDATE tasks SET blocked_on = NULL WHERE id = NEW.id;
END;

-- Rollback without restoring a backup: stop autobahn-server, drop the
-- trigger, drop the column, delete this migration's row from
-- _sqlx_migrations (version 32), then start the previous version. The
-- statements are in CHANGELOG.md.
