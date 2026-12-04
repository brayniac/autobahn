-- Workstreams and labels (AB-119).
--
-- A workstream is the goal a task serves. It belongs to one project and a
-- task has at most one. done_condition is NULL for a standing workstream
-- (one with no end, such as "worker reliability").
CREATE TABLE workstreams (
    id             TEXT PRIMARY KEY,
    project_id     TEXT NOT NULL REFERENCES projects(id),
    slug           TEXT NOT NULL,
    name           TEXT NOT NULL,
    goal           TEXT NOT NULL DEFAULT '',
    done_condition TEXT,
    state          TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active', 'paused', 'done')),
    created_at     INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL,
    UNIQUE (project_id, slug)
);

-- NULL for every existing task.
ALTER TABLE tasks ADD COLUMN workstream_id TEXT REFERENCES workstreams(id);
CREATE INDEX tasks_workstream ON tasks (workstream_id) WHERE workstream_id IS NOT NULL;

-- The service refuses a workstream from another project; these triggers
-- refuse it for any other writer too. The update trigger also fires when
-- project_id changes, so moving a task to another project cannot leave it
-- in the old project's workstream. A workstream_id that names no
-- workstream gets its own message rather than "another project".
CREATE TRIGGER tasks_workstream_project_insert
BEFORE INSERT ON tasks
WHEN NEW.workstream_id IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'workstream not found')
    WHERE NOT EXISTS (SELECT 1 FROM workstreams WHERE id = NEW.workstream_id);
    SELECT RAISE(ABORT, 'workstream belongs to another project')
    WHERE (SELECT project_id FROM workstreams WHERE id = NEW.workstream_id) IS NOT NEW.project_id;
END;

CREATE TRIGGER tasks_workstream_project_update
BEFORE UPDATE OF workstream_id, project_id ON tasks
WHEN NEW.workstream_id IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'workstream not found')
    WHERE NOT EXISTS (SELECT 1 FROM workstreams WHERE id = NEW.workstream_id);
    SELECT RAISE(ABORT, 'workstream belongs to another project')
    WHERE (SELECT project_id FROM workstreams WHERE id = NEW.workstream_id) IS NOT NEW.project_id;
END;

-- Labels: what kind of change a task is (bug, perf, docs, ...). A table
-- rather than a JSON column so the label filter in search_tasks uses an
-- index, and the primary key keeps a task's labels distinct.
CREATE TABLE task_labels (
    task_id TEXT NOT NULL REFERENCES tasks(id),
    label   TEXT NOT NULL,
    PRIMARY KEY (task_id, label)
);
CREATE INDEX task_labels_label ON task_labels (label, task_id);
