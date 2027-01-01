-- When a group slot ended (AB-4043; docs/pipeline.md section 3.2): the time
-- it first left `planned` or `claimed` for `ended`, `canceled` or
-- `replaced`. A group's finish writes no event, so the stage of a task at a
-- past time reads the slot's end from here. NULL while the slot is planned
-- or claimed. A later move from `ended` or `canceled` to `replaced` keeps
-- it, and so does a group reopened by add_group_jobs.
ALTER TABLE group_jobs ADD COLUMN ended_at INTEGER;

-- Slots that ended before this migration: the creation time of the
-- attempt the slot's job uploaded (the earliest, if several), else the
-- group's updated_at, or the slot's claimed_at if that is later: an open
-- group's updated_at is when it was created or last reopened, and a slot
-- does not end before it was claimed. That time is then a lower bound.
UPDATE group_jobs SET ended_at = COALESCE(
    (SELECT MIN(a.created_at) FROM attempts a
      WHERE a.group_id = group_jobs.group_id AND a.job_id = group_jobs.job_id),
    (SELECT MAX(g.updated_at, COALESCE(group_jobs.claimed_at, 0))
       FROM attempt_groups g WHERE g.id = group_jobs.group_id))
WHERE state IN ('ended', 'canceled', 'replaced');

-- Rollback without restoring a backup: stop autobahn-server, drop the column,
-- delete this migration's row from _sqlx_migrations (version 39), then start
-- the previous version. The statements are in CHANGELOG.md.
