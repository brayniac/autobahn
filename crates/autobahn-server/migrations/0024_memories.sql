-- Shared memory (AB-1080; docs/memory.md Section 1, docs/design.md "Shared
-- memory"). Adds the memories tables, nine triggers, and the Stage 2
-- measurement columns on attempts and tasks. No code writes memories yet.
--
-- Rollback without restoring a backup: stop autobahn-server, drop
-- attempt_memories, memory_events, memories_fts and memories (in that order;
-- this removes their indexes and triggers), drop attempts.memory_arm,
-- attempts.memory_fetch_status and tasks.lease_suppress_memories, delete this
-- migration's row from _sqlx_migrations (version 24), then start the previous
-- version. See CHANGELOG.md.

CREATE TABLE memories (
    id                       TEXT PRIMARY KEY,
    scope                    TEXT NOT NULL CHECK (scope IN ('user', 'customer', 'project', 'repository')),
    user_id                  TEXT REFERENCES users(id),
    customer_id              TEXT REFERENCES customers(id),
    project_id               TEXT REFERENCES projects(id),
    repo_norm                TEXT,
    mem_type                 TEXT NOT NULL CHECK (mem_type IN ('user', 'feedback', 'project', 'reference')),
    authority                TEXT NOT NULL CHECK (authority IN ('owner', 'agent')),
    status                   TEXT NOT NULL CHECK (status IN ('proposed', 'active', 'superseded', 'retracted')),
    description              TEXT NOT NULL CHECK (length(description) > 0),
    body                     TEXT NOT NULL CHECK (length(body) > 0),
    source_kind              TEXT NOT NULL CHECK (source_kind IN (
                                 'task', 'commit', 'url', 'handoff', 'review', 'doc', 'conversation', 'import'
                             )),
    source_ref               TEXT NOT NULL CHECK (length(source_ref) > 0),
    source_task_id           TEXT REFERENCES tasks(id),
    expires_with_source_task INTEGER NOT NULL DEFAULT 0 CHECK (expires_with_source_task IN (0, 1)),
    tainted                  INTEGER NOT NULL DEFAULT 0 CHECK (tainted IN (0, 1)),
    author_actor_id          TEXT NOT NULL REFERENCES actors(id),
    author_model             TEXT,
    created_at               INTEGER NOT NULL,
    updated_at               INTEGER NOT NULL,
    last_verified_at         INTEGER NOT NULL,
    verified_by_actor_id     TEXT NOT NULL REFERENCES actors(id),
    reverify_after_days      INTEGER CHECK (reverify_after_days IS NULL OR reverify_after_days > 0),
    needs_verification       INTEGER NOT NULL DEFAULT 0 CHECK (needs_verification IN (0, 1)),
    stale_reason             TEXT,
    supersedes_id            TEXT REFERENCES memories(id),
    superseded_by            TEXT REFERENCES memories(id),
    retracted_reason         TEXT,
    retracted_by_actor_id    TEXT REFERENCES actors(id),
    retracted_at             INTEGER,
    CHECK (
        (scope = 'user'       AND user_id IS NOT NULL AND customer_id IS NULL     AND project_id IS NULL     AND repo_norm IS NULL) OR
        (scope = 'customer'   AND user_id IS NULL     AND customer_id IS NOT NULL AND project_id IS NULL     AND repo_norm IS NULL) OR
        (scope = 'project'    AND user_id IS NULL     AND customer_id IS NOT NULL AND project_id IS NOT NULL AND repo_norm IS NULL) OR
        (scope = 'repository' AND user_id IS NULL     AND customer_id IS NOT NULL AND project_id IS NULL     AND repo_norm IS NOT NULL)
    ),
    CHECK (scope != 'user' OR mem_type IN ('user', 'feedback')),
    CHECK (scope != 'user' OR source_task_id IS NULL),
    CHECK (scope != 'user' OR source_kind NOT IN ('task', 'handoff', 'review', 'doc')),
    CHECK (expires_with_source_task = 0 OR source_task_id IS NOT NULL),
    CHECK ((status = 'superseded') = (superseded_by IS NOT NULL)),
    CHECK ((status = 'retracted')  = (retracted_at IS NOT NULL)),
    CHECK ((status = 'retracted')  = (retracted_by_actor_id IS NOT NULL)),
    CHECK ((status = 'retracted')  = (retracted_reason IS NOT NULL AND length(retracted_reason) > 0)),
    CHECK (superseded_by IS NULL OR superseded_by != id),
    CHECK (supersedes_id IS NULL OR supersedes_id != id)
);

CREATE INDEX memories_user       ON memories (user_id, status)                WHERE scope = 'user';
CREATE INDEX memories_customer   ON memories (customer_id, status)            WHERE scope = 'customer';
CREATE INDEX memories_project    ON memories (project_id, status)             WHERE scope = 'project';
CREATE INDEX memories_repo       ON memories (customer_id, repo_norm, status) WHERE scope = 'repository';
CREATE INDEX memories_source_tsk ON memories (source_task_id)               WHERE source_task_id IS NOT NULL;
CREATE INDEX memories_status     ON memories (status, updated_at);

-- Project-customer consistency triggers (matching 0011_workstreams.sql).
CREATE TRIGGER memories_project_customer_insert
BEFORE INSERT ON memories
WHEN NEW.project_id IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'project not found')
    WHERE NOT EXISTS (SELECT 1 FROM projects WHERE id = NEW.project_id);
    SELECT RAISE(ABORT, 'project belongs to another customer')
    WHERE (SELECT customer_id FROM projects WHERE id = NEW.project_id) IS NOT NEW.customer_id;
END;

CREATE TRIGGER memories_project_customer_update
BEFORE UPDATE OF project_id, customer_id ON memories
WHEN NEW.project_id IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'project not found')
    WHERE NOT EXISTS (SELECT 1 FROM projects WHERE id = NEW.project_id);
    SELECT RAISE(ABORT, 'project belongs to another customer')
    WHERE (SELECT customer_id FROM projects WHERE id = NEW.project_id) IS NOT NEW.customer_id;
END;

-- Source-task customer consistency triggers: a task from Customer A cannot be
-- cited as source_task_id on a memory scoped to Customer B.
CREATE TRIGGER memories_source_task_customer_insert
BEFORE INSERT ON memories
WHEN NEW.source_task_id IS NOT NULL AND NEW.scope != 'user'
BEGIN
    SELECT RAISE(ABORT, 'source task belongs to another customer')
    WHERE (
        SELECT p.customer_id
        FROM tasks t JOIN projects p ON p.id = t.project_id
        WHERE t.id = NEW.source_task_id
    ) IS NOT NEW.customer_id;
END;

CREATE TRIGGER memories_source_task_customer_update
BEFORE UPDATE OF source_task_id, customer_id, scope ON memories
WHEN NEW.source_task_id IS NOT NULL AND NEW.scope != 'user'
BEGIN
    SELECT RAISE(ABORT, 'source task belongs to another customer')
    WHERE (
        SELECT p.customer_id
        FROM tasks t JOIN projects p ON p.id = t.project_id
        WHERE t.id = NEW.source_task_id
    ) IS NOT NEW.customer_id;
END;

-- Active-memory actor gate triggers:
-- - Every active memory's verified_by_actor_id must be trusted and can_accept = 1.
-- - Every active authority = 'owner' memory requires kind = 'human'.
-- - Every active scope = 'user' memory requires that user's own kind = 'human' actor.
-- The UPDATE trigger fires only on status, authority, scope, user_id, or
-- verified_by_actor_id changes, so later staleness updates or retractions never
-- fail if an actor's flags change later.
CREATE TRIGGER memories_active_actor_insert
BEFORE INSERT ON memories
WHEN NEW.status = 'active'
BEGIN
    SELECT RAISE(ABORT, 'active memory requires a trusted accepting verifier')
    WHERE NOT EXISTS (
        SELECT 1 FROM actors
        WHERE id = NEW.verified_by_actor_id
          AND intake = 'trusted'
          AND can_accept = 1
    );
    SELECT RAISE(ABORT, 'owner memory requires a human actor to activate')
    WHERE NEW.authority = 'owner'
      AND NOT EXISTS (
          SELECT 1 FROM actors
          WHERE id = NEW.verified_by_actor_id
            AND kind = 'human'
            AND intake = 'trusted'
            AND can_accept = 1
      );
    SELECT RAISE(ABORT, 'user-scoped memory requires that user''s human actor to activate')
    WHERE NEW.scope = 'user'
      AND NOT EXISTS (
          SELECT 1 FROM actors
          WHERE id = NEW.verified_by_actor_id
            AND kind = 'human'
            AND user_id = NEW.user_id
            AND intake = 'trusted'
            AND can_accept = 1
      );
END;

CREATE TRIGGER memories_active_actor_update
BEFORE UPDATE OF status, authority, scope, user_id, verified_by_actor_id ON memories
WHEN NEW.status = 'active'
BEGIN
    SELECT RAISE(ABORT, 'active memory requires a trusted accepting verifier')
    WHERE NOT EXISTS (
        SELECT 1 FROM actors
        WHERE id = NEW.verified_by_actor_id
          AND intake = 'trusted'
          AND can_accept = 1
    );
    SELECT RAISE(ABORT, 'owner memory requires a human actor to activate')
    WHERE NEW.authority = 'owner'
      AND NOT EXISTS (
          SELECT 1 FROM actors
          WHERE id = NEW.verified_by_actor_id
            AND kind = 'human'
            AND intake = 'trusted'
            AND can_accept = 1
      );
    SELECT RAISE(ABORT, 'user-scoped memory requires that user''s human actor to activate')
    WHERE NEW.scope = 'user'
      AND NOT EXISTS (
          SELECT 1 FROM actors
          WHERE id = NEW.verified_by_actor_id
            AND kind = 'human'
            AND user_id = NEW.user_id
            AND intake = 'trusted'
            AND can_accept = 1
      );
END;

-- Supersession triggers: disallow replacement by a proposed row and disallow
-- supersession cycles of any length.
CREATE TRIGGER memories_superseded_by_insert
BEFORE INSERT ON memories
WHEN NEW.superseded_by IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'superseded_by cannot reference a proposed memory')
    WHERE (SELECT status FROM memories WHERE id = NEW.superseded_by) = 'proposed';
    SELECT RAISE(ABORT, 'supersession cycle')
    WHERE EXISTS (
        WITH RECURSIVE chain(id) AS (
            SELECT NEW.superseded_by
            UNION ALL
            SELECT m.superseded_by FROM memories m JOIN chain c ON m.id = c.id
            WHERE m.superseded_by IS NOT NULL
        )
        SELECT 1 FROM chain WHERE id = NEW.id
    );
END;

CREATE TRIGGER memories_superseded_by_update
BEFORE UPDATE OF superseded_by ON memories
WHEN NEW.superseded_by IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'superseded_by cannot reference a proposed memory')
    WHERE (SELECT status FROM memories WHERE id = NEW.superseded_by) = 'proposed';
    SELECT RAISE(ABORT, 'supersession cycle')
    WHERE EXISTS (
        WITH RECURSIVE chain(id) AS (
            SELECT NEW.superseded_by
            UNION ALL
            SELECT m.superseded_by FROM memories m JOIN chain c ON m.id = c.id
            WHERE m.superseded_by IS NOT NULL
        )
        SELECT 1 FROM chain WHERE id = NEW.id
    );
END;

CREATE TRIGGER memories_replacement_status_update
BEFORE UPDATE OF status ON memories
WHEN NEW.status = 'proposed'
BEGIN
    SELECT RAISE(ABORT, 'replacement memory cannot revert to proposed')
    WHERE EXISTS (SELECT 1 FROM memories WHERE superseded_by = NEW.id);
END;

-- Full-text index covering all memories regardless of status; queries join
-- against memories and filter on m.status (Section 3, Section 5, Section 7).
CREATE VIRTUAL TABLE memories_fts USING fts5 (
    memory_id UNINDEXED,
    description,
    body
);

CREATE TABLE memory_events (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    memory_id TEXT NOT NULL REFERENCES memories(id),
    at        INTEGER NOT NULL,
    actor_id  TEXT REFERENCES actors(id),
    kind      TEXT NOT NULL,
    data      TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX memory_events_memory ON memory_events (memory_id, id);

-- Records both delivered memories (delivered = 1) and, in Stage 2 Control arm,
-- memories that would have been selected (delivered = 0).
CREATE TABLE attempt_memories (
    attempt_id TEXT NOT NULL REFERENCES attempts(id),
    memory_id  TEXT NOT NULL REFERENCES memories(id),
    position   INTEGER NOT NULL,
    bytes      INTEGER NOT NULL,
    delivered  INTEGER NOT NULL DEFAULT 1 CHECK (delivered IN (0, 1)),
    PRIMARY KEY (attempt_id, memory_id)
);
CREATE INDEX attempt_memories_memory ON attempt_memories (memory_id);

-- Stage 2 measurement metadata on attempts, and Control-arm read suppression on leases.
ALTER TABLE attempts ADD COLUMN memory_arm TEXT
    CHECK (memory_arm IS NULL OR memory_arm IN ('treatment', 'control', 'always_on'));
ALTER TABLE attempts ADD COLUMN memory_fetch_status TEXT
    CHECK (memory_fetch_status IS NULL OR memory_fetch_status IN ('ok', 'error', 'unsupported', 'trimmed'));
ALTER TABLE tasks ADD COLUMN lease_suppress_memories INTEGER NOT NULL DEFAULT 0
    CHECK (lease_suppress_memories IN (0, 1));
