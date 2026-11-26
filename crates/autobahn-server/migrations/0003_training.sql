-- Whether a customer's work may be used as training data. Off by default.
-- Attempt prompts, trajectories and diffs are stored only while it is on,
-- and `training-export` reads only opted-in customers.
ALTER TABLE customers ADD COLUMN training_opt_in INTEGER NOT NULL DEFAULT 0;

-- One headless worker run on a task, recorded by autobahn-client when the
-- job ends. prompt, trajectory and diff are NULL when the customer was not
-- opted in at the time.
CREATE TABLE attempts (
    id                TEXT PRIMARY KEY,
    task_id           TEXT NOT NULL REFERENCES tasks(id),
    actor_id          TEXT NOT NULL REFERENCES actors(id),
    agent             TEXT NOT NULL,
    model             TEXT,
    machine           TEXT,
    worker            TEXT,
    outcome           TEXT NOT NULL CHECK (outcome IN ('succeeded', 'failed')),
    error             TEXT,
    base_commit       TEXT NOT NULL,
    repo              TEXT,
    branch            TEXT,
    commit_sha        TEXT,
    handoff_id        TEXT REFERENCES handoffs(id),
    duration_ms       INTEGER,
    prompt            TEXT,
    -- sha256 of prompt, hex. Attempts with the same prompt are alternatives
    -- to each other, which is what a preference pair needs.
    prompt_sha256     TEXT NOT NULL,
    -- JSON array of {author, model}: who wrote text the prompt includes.
    prompt_sources    TEXT NOT NULL DEFAULT '[]',
    -- JSON array of strings: content the server dropped, and why.
    content_notes     TEXT NOT NULL DEFAULT '[]',
    trajectory        TEXT,
    trajectory_format TEXT,
    diff              TEXT,
    created_at        INTEGER NOT NULL
);
CREATE INDEX attempts_task ON attempts (task_id, created_at);
CREATE INDEX attempts_prompt ON attempts (prompt_sha256);

-- A reviewer's judgement of an attempt. findings and claims are JSON arrays.
CREATE TABLE reviews (
    id                  TEXT PRIMARY KEY,
    attempt_id          TEXT NOT NULL REFERENCES attempts(id),
    actor_id            TEXT NOT NULL REFERENCES actors(id),
    agent               TEXT,
    model               TEXT,
    verdict             TEXT NOT NULL CHECK (verdict IN ('accept', 'reject')),
    findings            TEXT NOT NULL,
    claims              TEXT NOT NULL,
    corrected_handoff   TEXT,
    corrected_by_agent  TEXT,
    corrected_by_model  TEXT,
    created_at          INTEGER NOT NULL
);
CREATE INDEX reviews_attempt ON reviews (attempt_id, created_at);
