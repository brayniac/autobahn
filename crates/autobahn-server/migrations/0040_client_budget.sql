-- A client's automatic-work budget summary (AB-5349): the JSON of
-- autobahn_types::budget::BudgetReport that register_client's `budget`
-- carries, replaced by every registration; NULL when the last registration
-- sent none (an older client, or one with no [subscriptions]). Config keys,
-- shares and percentages only. Read back only by the client's owner and an
-- admin.
ALTER TABLE clients ADD COLUMN budget TEXT;

-- Rollback without restoring a backup: stop autobahn-server, drop the column,
-- delete this migration's row from _sqlx_migrations (version 40), then start
-- the previous version. The statements are in CHANGELOG.md.
