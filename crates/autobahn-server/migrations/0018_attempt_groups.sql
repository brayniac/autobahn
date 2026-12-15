-- Attempt groups, stage 1 (AB-535; design in docs/design.md, "Attempt
-- groups"). A group is several dispatched jobs of one task, run one after
-- another from the same base commit with the same prompt, followed by a
-- recorded choice among their attempts.

-- One row per group. The id is chosen by the client: `g` followed by a job
-- id's form. workers is the JSON list of planned workers at creation, kept
-- so a repeated create_group can be compared with the first. abandoned_by
-- is the actor whose abandon_group a pending (`abandoning`) abandon came
-- from.
CREATE TABLE attempt_groups (
    id               TEXT PRIMARY KEY,
    task_id          TEXT NOT NULL REFERENCES tasks(id),
    created_by       TEXT NOT NULL REFERENCES actors(id),
    created_at       INTEGER NOT NULL,
    repo             TEXT NOT NULL,
    base_commit      TEXT NOT NULL,
    handoff_id       TEXT REFERENCES handoffs(id),
    prompt_sha256    TEXT NOT NULL,
    task_text_sha256 TEXT NOT NULL,
    workers          TEXT NOT NULL,
    state            TEXT NOT NULL
        CHECK (state IN ('open', 'abandoning', 'finished', 'abandoned')),
    abandon_reason   TEXT,
    abandoned_by     TEXT REFERENCES actors(id),
    updated_at       INTEGER NOT NULL
);
CREATE INDEX attempt_groups_task ON attempt_groups (task_id, created_at);
-- At most one open or abandoning group per task.
CREATE UNIQUE INDEX attempt_groups_live ON attempt_groups (task_id)
    WHERE state IN ('open', 'abandoning');

-- One row per planned job of a group. job_id is set when a job claims the
-- slot, and cleared when the slot returns to planned after a failed start.
-- request is the add_group_jobs request that added the slot; NULL for the
-- slots create_group made.
CREATE TABLE group_jobs (
    group_id         TEXT NOT NULL REFERENCES attempt_groups(id),
    slot             INTEGER NOT NULL,
    worker           TEXT NOT NULL,
    job_id           TEXT,
    claimed_at       INTEGER,
    replaces_job_id  TEXT,
    start_failures   INTEGER NOT NULL DEFAULT 0,
    state            TEXT NOT NULL
        CHECK (state IN ('planned', 'claimed', 'ended', 'canceled', 'replaced')),
    request          TEXT,
    PRIMARY KEY (group_id, slot)
);
-- A job fills at most one slot, so a job id names one group.
CREATE UNIQUE INDEX group_jobs_job ON group_jobs (job_id) WHERE job_id IS NOT NULL;

-- add_group_jobs requests, so a call that got no response can be sent again
-- without adding slots twice. args is the call's workers and replaces as
-- JSON; slots is the JSON list of slot numbers it added.
CREATE TABLE group_requests (
    group_id   TEXT NOT NULL REFERENCES attempt_groups(id),
    request    TEXT NOT NULL,
    actor_id   TEXT NOT NULL REFERENCES actors(id),
    args       TEXT NOT NULL,
    slots      TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (group_id, request)
);

-- A recorded choice among a group's attempts (select_attempt, a later
-- task). The newest row of a group counts.
CREATE TABLE group_selections (
    id                TEXT PRIMARY KEY,
    group_id          TEXT NOT NULL REFERENCES attempt_groups(id),
    actor_id          TEXT NOT NULL REFERENCES actors(id),
    agent             TEXT,
    model             TEXT,
    chosen_attempt_id TEXT REFERENCES attempts(id),
    ranking           TEXT NOT NULL,
    reason            TEXT NOT NULL,
    handoff_id        TEXT REFERENCES handoffs(id),
    created_at        INTEGER NOT NULL
);
CREATE INDEX group_selections_group ON group_selections (group_id, created_at);

-- The group of an attempt, from its job id. NULL outside a group.
ALTER TABLE attempts ADD COLUMN group_id TEXT REFERENCES attempt_groups(id);
-- JSON list of {job, sources}: the sibling job ids found in the attempt's
-- trajectory. NULL when the search did not run, which includes every
-- attempt outside a group.
ALTER TABLE attempts ADD COLUMN sibling_refs TEXT;
-- The group of a handoff, from its author's session id (the job id). A
-- handoff with it set is a group handoff and is never a task's current
-- handoff.
ALTER TABLE handoffs ADD COLUMN group_id TEXT REFERENCES attempt_groups(id);
CREATE INDEX attempts_group ON attempts (group_id) WHERE group_id IS NOT NULL;
CREATE INDEX handoffs_group ON handoffs (group_id) WHERE group_id IS NOT NULL;
