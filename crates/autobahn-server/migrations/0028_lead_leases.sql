-- Lead leases (AB-2510; design doc design/lead-sessions-in-tmux, section 2).
-- At most one lead session holds a project's lead lease per scope. scope is
-- '' for the whole project and a slug for a topic lead, so the primary key
-- works without NULL. One row per (project, scope) once anyone has claimed
-- it; the row stays after a release to keep the last release.
--
-- A held row has actor_id, session_id, since and expires_at set. reserved is
-- 1 for a launch reservation (5 minutes) that a claim by the same session
-- converts to the lease (30 minutes, renewed by renew_lead and
-- record_lead_usage). A row with actor_id NULL is free.
CREATE TABLE lead_leases (
    project_id           TEXT NOT NULL REFERENCES projects(id),
    scope                TEXT NOT NULL DEFAULT '',
    actor_id             TEXT REFERENCES actors(id),
    session_id           TEXT,
    client_id            TEXT,
    reserved             INTEGER NOT NULL DEFAULT 0,
    since                INTEGER,
    expires_at           INTEGER,
    -- The last release by its holder: who, when and which handoff doc.
    released_actor_id    TEXT REFERENCES actors(id),
    released_session_id  TEXT,
    released_at          INTEGER,
    handoff_path         TEXT,
    handoff_version      INTEGER,
    PRIMARY KEY (project_id, scope),
    CHECK ((actor_id IS NULL) = (session_id IS NULL)),
    CHECK ((actor_id IS NULL) = (expires_at IS NULL))
);
CREATE INDEX lead_leases_expiry ON lead_leases (expires_at)
    WHERE actor_id IS NOT NULL;
CREATE INDEX lead_leases_session ON lead_leases (session_id)
    WHERE actor_id IS NOT NULL;

-- Rollback without restoring a backup: stop autobahn-server, drop the
-- table, delete this migration's row from _sqlx_migrations (version 28),
-- then start the previous version. The lead_* events stay. The statements
-- are in CHANGELOG.md.
