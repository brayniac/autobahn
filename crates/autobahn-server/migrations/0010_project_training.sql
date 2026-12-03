-- Per-project training setting (AB-49). NULL inherits customers.training_opt_in,
-- 1 opts the project in and 0 opts it out, whatever the customer's setting.
-- Keyed by project id, so a key rename does not affect it.
ALTER TABLE projects ADD COLUMN training INTEGER CHECK (training IN (0, 1));
