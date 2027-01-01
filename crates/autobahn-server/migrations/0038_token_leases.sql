-- Which token renewed which lease (AB-4965), for `token-list --holders`: a
-- token rotation waits on the lead sessions and jobs that still hold the old
-- token, and the lease is where the server sees a session or a job. One row
-- per token and lease holder, with the last time that token set or extended
-- the lease. kind is 'lead' (project_id and scope of a lead lease, task_id
-- '') or 'task' (task_id of a task lease, scope ''). session_id is the lead
-- session, or the task lease's session (a dispatched job's id), '' for none.
-- Written in the transaction that sets or extends the lease; a row is a
-- record of use, not a lease: the report joins the lease as it is now.
CREATE TABLE token_leases (
    token_id    TEXT NOT NULL REFERENCES tokens(id),
    kind        TEXT NOT NULL CHECK (kind IN ('lead', 'task')),
    project_id  TEXT NOT NULL,
    scope       TEXT NOT NULL DEFAULT '',
    task_id     TEXT NOT NULL DEFAULT '',
    session_id  TEXT NOT NULL DEFAULT '',
    last_at     INTEGER NOT NULL,
    PRIMARY KEY (token_id, kind, project_id, scope, task_id, session_id)
);
CREATE INDEX token_leases_last ON token_leases (last_at);

-- Rollback without restoring a backup: stop autobahn-server, drop the table,
-- delete this migration's row from _sqlx_migrations (version 38), then start
-- the previous version. The statements are in CHANGELOG.md.
