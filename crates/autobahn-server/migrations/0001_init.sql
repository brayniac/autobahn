-- Timestamps are Unix milliseconds (INTEGER). IDs are UUIDv7 strings.

CREATE TABLE users (
    id           TEXT PRIMARY KEY,
    handle       TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL,
    is_admin     INTEGER NOT NULL DEFAULT 0,
    created_at   INTEGER NOT NULL
);

CREATE TABLE actors (
    id         TEXT PRIMARY KEY,
    user_id    TEXT NOT NULL REFERENCES users(id),
    kind       TEXT NOT NULL CHECK (kind IN ('human', 'agent')),
    name       TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    UNIQUE (user_id, name)
);

CREATE TABLE tokens (
    id           TEXT PRIMARY KEY,
    actor_id     TEXT NOT NULL REFERENCES actors(id),
    token_hash   TEXT NOT NULL UNIQUE,
    label        TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    last_used_at INTEGER,
    revoked_at   INTEGER
);

CREATE TABLE customers (
    id          TEXT PRIMARY KEY,
    slug        TEXT NOT NULL UNIQUE,
    name        TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    archived_at INTEGER
);

CREATE TABLE customer_members (
    customer_id TEXT NOT NULL REFERENCES customers(id),
    user_id   TEXT NOT NULL REFERENCES users(id),
    PRIMARY KEY (customer_id, user_id)
);

CREATE TABLE projects (
    id          TEXT PRIMARY KEY,
    customer_id   TEXT NOT NULL REFERENCES customers(id),
    key         TEXT NOT NULL UNIQUE,
    name        TEXT NOT NULL,
    summary     TEXT NOT NULL DEFAULT '',
    status      TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'paused', 'done')),
    next_number INTEGER NOT NULL DEFAULT 1,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE tasks (
    id                TEXT PRIMARY KEY,
    project_id        TEXT NOT NULL REFERENCES projects(id),
    number            INTEGER NOT NULL,
    title             TEXT NOT NULL,
    body              TEXT NOT NULL DEFAULT '',
    acceptance        TEXT NOT NULL DEFAULT '',
    state             TEXT NOT NULL CHECK (state IN ('backlog', 'ready', 'in_progress', 'review', 'blocked', 'done', 'canceled')),
    priority          INTEGER NOT NULL DEFAULT 2 CHECK (priority BETWEEN 0 AND 3),
    assignee_actor_id TEXT REFERENCES actors(id),
    lease_actor_id    TEXT REFERENCES actors(id),
    lease_expires_at  INTEGER,
    created_by        TEXT NOT NULL REFERENCES actors(id),
    created_at        INTEGER NOT NULL,
    updated_at        INTEGER NOT NULL,
    UNIQUE (project_id, number)
);
CREATE INDEX tasks_state ON tasks (project_id, state);
CREATE INDEX tasks_lease ON tasks (lease_expires_at) WHERE lease_expires_at IS NOT NULL;

CREATE VIRTUAL TABLE tasks_fts USING fts5 (task_id UNINDEXED, title, body, acceptance);

CREATE TABLE docs (
    id              TEXT PRIMARY KEY,
    customer_id       TEXT NOT NULL REFERENCES customers(id),
    project_id      TEXT REFERENCES projects(id),
    path            TEXT NOT NULL,
    title           TEXT NOT NULL,
    current_version INTEGER NOT NULL,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL
);
CREATE UNIQUE INDEX docs_customer_path ON docs (customer_id, path) WHERE project_id IS NULL;
CREATE UNIQUE INDEX docs_project_path ON docs (project_id, path) WHERE project_id IS NOT NULL;

CREATE TABLE doc_versions (
    doc_id     TEXT NOT NULL REFERENCES docs(id),
    version    INTEGER NOT NULL,
    title      TEXT NOT NULL,
    body       TEXT NOT NULL,
    message    TEXT NOT NULL DEFAULT '',
    actor_id   TEXT NOT NULL REFERENCES actors(id),
    created_at INTEGER NOT NULL,
    PRIMARY KEY (doc_id, version)
);

CREATE VIRTUAL TABLE docs_fts USING fts5 (doc_id UNINDEXED, title, body);

CREATE TABLE events (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    at         INTEGER NOT NULL,
    actor_id   TEXT REFERENCES actors(id),
    customer_id  TEXT NOT NULL REFERENCES customers(id),
    project_id TEXT REFERENCES projects(id),
    task_id    TEXT REFERENCES tasks(id),
    doc_id     TEXT REFERENCES docs(id),
    kind       TEXT NOT NULL,
    data       TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX events_customer ON events (customer_id, id);
CREATE INDEX events_project ON events (project_id, id);
CREATE INDEX events_task ON events (task_id, id);

-- Display name for an actor: "brian" for a human, "brian/claude-code" for an agent.
CREATE VIEW actor_names AS
SELECT a.id AS id,
       CASE WHEN a.kind = 'human' THEN u.handle ELSE u.handle || '/' || a.name END AS display
FROM actors a JOIN users u ON u.id = a.user_id;
