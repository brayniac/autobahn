-- Push notifications (AB-2530; design doc design/lead-sessions-in-tmux,
-- section 6). ask_owner queues a row here in its own transaction; the
-- server's 60 s background loop delivers due rows with --notify-command
-- and/or --notify-url, so a restart loses nothing.
--
-- kind: owner_question (one or more questions on one project, coalesced
-- while the row waits out its 2 minute window) or lead_alert (raised by the
-- server, AB-2531). payload is the full JSON payload with links as paths;
-- delivery prefixes --public-url and, with --notify-payload minimal, keeps
-- only kind, project, task and url. question_id is the first question's
-- internal id.
--
-- state: pending (next_at is when it is due), sent, failed (after the
-- last retry) or unsent (due while no delivery was configured: recorded
-- and shown in the inbox only). attempts counts delivery attempts;
-- delivered lists the channels ("command", "url") that already took it, so
-- a retry does not deliver twice to a channel that succeeded.
CREATE TABLE notifications (
    id           TEXT PRIMARY KEY,
    kind         TEXT NOT NULL CHECK (kind IN ('owner_question', 'lead_alert')),
    project_id   TEXT NOT NULL REFERENCES projects(id),
    task_id      TEXT REFERENCES tasks(id),
    question_id  TEXT REFERENCES owner_questions(id),
    payload      TEXT NOT NULL,
    state        TEXT NOT NULL DEFAULT 'pending'
        CHECK (state IN ('pending', 'sent', 'failed', 'unsent')),
    attempts     INTEGER NOT NULL DEFAULT 0,
    delivered    TEXT NOT NULL DEFAULT '[]',
    next_at      INTEGER,
    sent_at      INTEGER,
    failed_at    INTEGER,
    error        TEXT,
    created_at   INTEGER NOT NULL,
    CHECK ((state = 'pending') = (next_at IS NOT NULL))
);
CREATE INDEX notifications_due ON notifications (state, next_at);
CREATE INDEX notifications_project ON notifications (project_id, kind, state);

-- Rollback without restoring a backup: stop autobahn-server, drop the
-- indexes and the table, delete this migration's row from _sqlx_migrations
-- (version 30), then start the previous version. Undelivered notifications
-- are lost; the questions are not.
