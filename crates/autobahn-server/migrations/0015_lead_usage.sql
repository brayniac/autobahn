-- Lead-session usage (AB-151). One row per window of a lead session: the
-- session's messages of one UTC day and one model, recorded by
-- autobahn-client's record_lead_usage from the session's Claude Code
-- transcript. started_at and ended_at are the Unix-ms times of the window's
-- first and last message, not the time it was recorded.
--
-- A session's windows never overlap in time for one model, and a new
-- window starts after the latest ended_at of its session, so recording a
-- session again counts only the messages after its last window. The rows
-- belong to the project, not to a task; the usage reads attribute a window
-- to a task only when that task is the only one whose claim-to-complete
-- span overlaps it. Counts only; no transcript content.
CREATE TABLE lead_usage (
    id                 TEXT PRIMARY KEY,
    project_id         TEXT NOT NULL REFERENCES projects(id),
    actor_id           TEXT NOT NULL REFERENCES actors(id),
    session_id         TEXT NOT NULL,
    model              TEXT,
    started_at         INTEGER NOT NULL,
    ended_at           INTEGER NOT NULL,
    recorded_at        INTEGER NOT NULL,
    input_tokens       INTEGER,
    output_tokens      INTEGER,
    cache_read_tokens  INTEGER,
    cache_write_tokens INTEGER,
    turns              INTEGER,
    api_ms             INTEGER,
    -- Notional cost in USD at list prices; not a charge for subscription use.
    cost_usd           REAL,
    CHECK (ended_at >= started_at)
);
CREATE UNIQUE INDEX lead_usage_window ON lead_usage (session_id, started_at, COALESCE(model, ''));
CREATE INDEX lead_usage_project ON lead_usage (project_id, ended_at);
