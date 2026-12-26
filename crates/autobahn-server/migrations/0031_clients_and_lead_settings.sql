-- Client capability registry, project lead settings and the no-capable-
-- client alert (AB-2531; design doc design/lead-sessions-in-tmux, section 7).
--
-- clients: one row per autobahn-client state directory, upserted by
-- register_client as the token's actor. id is the client's own uuid.
-- tags is a JSON array of strings matched against a project's
-- lead.requires; facts a JSON object shown, never matched; lead_projects a
-- JSON array of project ids (resolved from the keys the client sent, so a
-- rename keeps the match). last_seen is moved by register_client and by
-- lead_demand with client; a row unseen for 30 days is deleted by the
-- background loop.
CREATE TABLE clients (
    id             TEXT PRIMARY KEY,
    actor_id       TEXT NOT NULL REFERENCES actors(id),
    display        TEXT NOT NULL,
    version        TEXT NOT NULL,
    tags           TEXT NOT NULL DEFAULT '[]',
    facts          TEXT NOT NULL DEFAULT '{}',
    lead_projects  TEXT NOT NULL DEFAULT '[]',
    first_seen     INTEGER NOT NULL,
    last_seen      INTEGER NOT NULL,
    registered_at  INTEGER NOT NULL
);
CREATE INDEX clients_last_seen ON clients (last_seen);

-- Project lead settings, set with update_project's lead: enabled (no
-- automatic lead on any client when 0), requires (a JSON array of tags a
-- client must all have) and allow_merge (may an unattended lead merge).
ALTER TABLE projects ADD COLUMN lead_enabled INTEGER NOT NULL DEFAULT 1;
ALTER TABLE projects ADD COLUMN lead_requires TEXT NOT NULL DEFAULT '[]';
ALTER TABLE projects ADD COLUMN lead_allow_merge INTEGER NOT NULL DEFAULT 1;

-- No capable client alive: at most one open alert per project (cleared_at
-- NULL), raised by the background loop and cleared by it with the time and
-- the reason. notification_id is the lead_alert notification it queued.
CREATE TABLE lead_alerts (
    id               TEXT PRIMARY KEY,
    project_id       TEXT NOT NULL REFERENCES projects(id),
    text             TEXT NOT NULL,
    since            INTEGER NOT NULL,
    raised_at        INTEGER NOT NULL,
    notification_id  TEXT REFERENCES notifications(id),
    cleared_at       INTEGER,
    cleared_reason   TEXT,
    CHECK ((cleared_at IS NULL) = (cleared_reason IS NULL))
);
CREATE UNIQUE INDEX lead_alerts_open ON lead_alerts (project_id)
    WHERE cleared_at IS NULL;

-- Rollback without restoring a backup: stop autobahn-server, drop the
-- indexes and the two tables, drop the three projects columns, delete this
-- migration's row from _sqlx_migrations (version 31), then start the
-- previous version. The statements are in CHANGELOG.md.
