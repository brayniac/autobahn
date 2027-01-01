-- Whether an unattended lead may release the project (AB-5490): tag, publish
-- a release and bump versions for it, following the repository's own release
-- procedure, without a per-release owner question. Default 0 (off) for every
-- project, new and existing: without it, a release needs the owner's answer
-- to a release question (the lead-resume skill's references/unattended.md).
-- Publishing to a package registry, by command or through CI, stays
-- owner-only either way. Set with
-- update_project's `lead.allow_release`, by the same actors as
-- `lead.allow_merge` (never a held actor).
ALTER TABLE projects ADD COLUMN lead_allow_release INTEGER NOT NULL DEFAULT 0;

-- Rollback without restoring a backup: stop autobahn-server, drop the column,
-- delete this migration's row from _sqlx_migrations (version 37), then start
-- the previous version. The statements are in CHANGELOG.md.
