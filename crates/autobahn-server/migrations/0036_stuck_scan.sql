-- The stuck-state scan (AB-4879; design in docs/stuck-scan.md). The serve
-- loop runs `stuck_scan` every few minutes over every active project; each
-- detector reads tracker state only and files what it finds here.
--
-- stuck_findings: one row per (project, detector, subject) while the stuck
-- shape holds; at most one open row each (cleared_at NULL). subject is the
-- task id, group id or project id the finding is about. since is when the
-- shape began, as near as the tables say; found_at when the scan first saw
-- it, seen_at the last scan that still saw it. notification_id is the
-- lead_alert notification that pushed it, once one is queued. quiet is 1
-- for a finding filed without a push: one filed by the first scan, or one
-- whose (detector, subject) was cleared before with the same since (the
-- same stuck shape seen again, as after a project merge).
CREATE TABLE stuck_findings (
    id               TEXT PRIMARY KEY,
    project_id       TEXT NOT NULL REFERENCES projects(id),
    detector         TEXT NOT NULL,
    subject          TEXT NOT NULL,
    task_id          TEXT REFERENCES tasks(id),
    group_id         TEXT REFERENCES attempt_groups(id),
    text             TEXT NOT NULL,
    since            INTEGER NOT NULL,
    found_at         INTEGER NOT NULL,
    seen_at          INTEGER NOT NULL,
    notification_id  TEXT REFERENCES notifications(id),
    quiet            INTEGER NOT NULL DEFAULT 0,
    cleared_at       INTEGER,
    cleared_reason   TEXT,
    CHECK ((cleared_at IS NULL) = (cleared_reason IS NULL))
);
CREATE UNIQUE INDEX stuck_findings_open ON stuck_findings (project_id, detector, subject)
    WHERE cleared_at IS NULL;
CREATE INDEX stuck_findings_project ON stuck_findings (project_id, found_at);
CREATE INDEX stuck_findings_subject ON stuck_findings (detector, subject, since);

-- A detector silenced for one project (a parked project trips
-- ready_undemanded by design). Set and removed with stuck_silence.
CREATE TABLE stuck_silences (
    project_id  TEXT NOT NULL REFERENCES projects(id),
    detector    TEXT NOT NULL,
    actor_id    TEXT NOT NULL REFERENCES actors(id),
    reason      TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    PRIMARY KEY (project_id, detector)
);

-- One row per scan, so the operator sees when the last one ran and what it
-- did. failed counts the projects whose detectors failed in that scan (the
-- error is in the server's log). The scan keeps the newest 100.
CREATE TABLE stuck_scans (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    started_at   INTEGER NOT NULL,
    finished_at  INTEGER NOT NULL,
    projects     INTEGER NOT NULL,
    open         INTEGER NOT NULL,
    raised       INTEGER NOT NULL,
    cleared      INTEGER NOT NULL,
    failed       INTEGER NOT NULL DEFAULT 0
);

-- Rollback without restoring a backup: stop autobahn-server, drop the three
-- tables, delete this migration's row from _sqlx_migrations (version 36),
-- then start the previous version. The statements are in CHANGELOG.md.
