-- Repositories the maintainer sweeps (AB-147): a JSON array of GitHub
-- `owner/name` strings. Empty means the maintainer falls back to the GitHub
-- repository named by `repo`, if any.
ALTER TABLE projects ADD COLUMN repos TEXT NOT NULL DEFAULT '[]';
