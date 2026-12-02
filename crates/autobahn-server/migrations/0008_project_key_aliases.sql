-- Former keys of renamed projects (AB-66). `autobahn-server project-rename`
-- moves a project's old key here, so `OLD` and `OLD-N` keep resolving to the
-- project after its key changes. A key is in at most one of projects.key and
-- project_key_aliases.key; the rename checks both before writing. Renaming a
-- project back to a former key deletes that alias row.
CREATE TABLE project_key_aliases (
    key        TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(id),
    created_at INTEGER NOT NULL
);
CREATE INDEX project_key_aliases_project ON project_key_aliases(project_id);
