-- Whether a handoff says on purpose that a parked task's factory role should
-- go (AB-4670): a line `autobahn-role: none` in a handoff written by a trusted
-- actor that may accept tasks, with no job token. 0 for any other handoff,
-- also when a held actor, a worker actor or a job writes the line. The
-- client's experiment resume pass and its `dispatch` look back over a task's
-- handoffs for a role job's parked handoff and stop at one with this set
-- (docs/design.md, "Resuming a parked role job"). Stored when the handoff is
-- written, as `role` is, because the actor's intake may change since. No
-- backfill: no handoff before this migration has the line.
ALTER TABLE handoffs ADD COLUMN drops_role INTEGER NOT NULL DEFAULT 0;

-- Rollback without restoring a backup: stop autobahn-server, drop the column,
-- delete this migration's row from _sqlx_migrations (version 35), then start
-- the previous version. The statements are in CHANGELOG.md.
