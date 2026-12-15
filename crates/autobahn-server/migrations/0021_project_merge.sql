-- Merging one project into another (AB-586; docs/design.md, "Merging a
-- project into another"). `autobahn-server project-merge OLD NEW` renumbers
-- OLD's tasks into NEW.

-- Former refs of merged tasks: OLD-5 is (key 'OLD', number 5). One row per
-- moved task for each key its project had at the merge.
CREATE TABLE task_ref_aliases (
    key     TEXT NOT NULL,
    number  INTEGER NOT NULL,
    task_id TEXT NOT NULL REFERENCES tasks(id),
    PRIMARY KEY (key, number)
) WITHOUT ROWID;

-- Former workstream slugs of merged projects: (OLD, core) -> workstream id.
-- One row per moved workstream for each key its project had at the merge,
-- renamed or not (a later merge can rename a slug that did not collide here).
CREATE TABLE workstream_slug_aliases (
    key           TEXT NOT NULL,
    slug          TEXT NOT NULL,
    workstream_id TEXT NOT NULL REFERENCES workstreams(id),
    PRIMARY KEY (key, slug)
) WITHOUT ROWID;

-- merged = 1: the key belonged to a project merged into project_id. The key
-- resolves to that project, but KEY-N is looked up only in task_ref_aliases,
-- because the project's own task N is another task. doc_prefix is where the
-- merged project's docs are in project_id; set when merged = 1.
ALTER TABLE project_key_aliases ADD COLUMN merged INTEGER NOT NULL DEFAULT 0
    CHECK (merged IN (0, 1));
ALTER TABLE project_key_aliases ADD COLUMN doc_prefix TEXT;

-- The project this one was merged into. The row is empty and `done`, its key
-- is OLD_MERGED, and it takes no writes.
ALTER TABLE projects ADD COLUMN merged_into TEXT REFERENCES projects(id);

-- 1 for a task that came from a project opted out of training when it was
-- merged. Its attempts store no content and are never exported, whatever
-- its present project's setting.
ALTER TABLE tasks ADD COLUMN training_withheld INTEGER NOT NULL DEFAULT 0
    CHECK (training_withheld IN (0, 1));
