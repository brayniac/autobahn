-- The state a task was claimed from when it last moved to in_progress
-- (backlog, ready or review). Only claim_task moves a task to in_progress,
-- and it sets this column each time it does, so the value is current
-- whenever state = 'in_progress'; in other states it is stale and unread.
-- The lease sweeper returns an in_progress task whose lease expired to
-- review when it was claimed from review, and to ready otherwise (including
-- NULL, for rows claimed before this column existed).
ALTER TABLE tasks ADD COLUMN in_progress_from TEXT;
