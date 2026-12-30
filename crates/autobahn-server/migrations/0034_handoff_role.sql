-- The factory role of the job that wrote a handoff (AB-2258): the actor's
-- role when the handoff was written with a job token, else NULL. The client's
-- experiment resume pass dispatches a parked task again with the role of the
-- job that parked it, and never with no role in its place (docs/design.md,
-- "Factory roles", "Resuming a parked role job"). Stored rather than read from
-- the actor at resume time, because `actor-role` may have changed the actor's
-- role since. No backfill: no handoff before this migration was written by a
-- role job outside a test.
ALTER TABLE handoffs ADD COLUMN role TEXT;

-- Rollback without restoring a backup: stop autobahn-server, drop the column,
-- delete this migration's row from _sqlx_migrations (version 34), then start
-- the previous version. The statements are in CHANGELOG.md.
