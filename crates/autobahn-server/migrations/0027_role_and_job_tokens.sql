-- Factory roles, stage 1 (docs/design.md, "Tokens and authorization by role").

-- The actor's role, or NULL for an actor that keeps its own flags. Setting a
-- role writes the role's row of the table in service/roles.rs into intake,
-- can_accept, can_claim and files_flags. No CHECK, so a new role needs no
-- table rebuild; the server refuses a token whose actor has a role it does
-- not know. Every actor that exists when this runs has none.
ALTER TABLE actors ADD COLUMN role TEXT;

-- A job token is bound to one dispatched job, its task and one side of the
-- job. All four are NULL on every other token, which does not expire.
ALTER TABLE tokens ADD COLUMN job_id TEXT;
ALTER TABLE tokens ADD COLUMN task_id TEXT REFERENCES tasks(id);
ALTER TABLE tokens ADD COLUMN job_side TEXT
    CHECK (job_side IN ('supervisor', 'worker'));
ALTER TABLE tokens ADD COLUMN expires_at INTEGER;
CREATE UNIQUE INDEX tokens_job_side ON tokens (job_id, job_side)
    WHERE revoked_at IS NULL AND job_id IS NOT NULL;

-- The session id of the claim that took or last renewed the lease: a job id
-- for a dispatched job. NULL with no lease, for a claim that named no
-- session, and for a lease taken before this migration. While such a lease is
-- live, no call by its actor has to name a session. Its next claim sets this.
-- A handoff written after it lapses is checked against the session id in the
-- last task_claimed event, as for any other lease.
ALTER TABLE tasks ADD COLUMN lease_session_id TEXT;

-- Rollback without restoring a backup (drain role jobs first): stop
-- autobahn-server, delete the job tokens, which the previous version would
-- accept with no binding and no expiry, drop the index and the six columns,
-- delete this migration's row from _sqlx_migrations (version 27), then start
-- the previous version. Actors that had a role keep the flags it set. The
-- statements are in CHANGELOG.md.
