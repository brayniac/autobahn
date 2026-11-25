-- Repository a project's code lives in, as given to `git clone`. Optional.
ALTER TABLE projects ADD COLUMN repo TEXT;

-- A handoff is the outgoing actor's summary of a task's state, plus the
-- pushed commit it refers to. Append-only; the newest one is current.
CREATE TABLE handoffs (
    id         TEXT PRIMARY KEY,
    task_id    TEXT NOT NULL REFERENCES tasks(id),
    actor_id   TEXT NOT NULL REFERENCES actors(id),
    body       TEXT NOT NULL,
    repo       TEXT,
    branch     TEXT,
    commit_sha TEXT,
    agent      TEXT,
    model      TEXT,
    session_id TEXT,
    machine    TEXT,
    created_at INTEGER NOT NULL
);
CREATE INDEX handoffs_task ON handoffs (task_id, created_at);
