---
status: shipped
opened: 2026-12-03
task: AB-114
---
# Attempt model override via admin CLI

Status: shipped.

## Goal

`autobahn-admin` needed a command to change an attempt's model after it was
recorded. The worker's model is immutable at record time; when a model
mismatch is discovered later (wrong model reported, migration, cleanup), the
admin CLI is the only way to fix it.

## What landed

- `Service::set_attempt_model(id, model, reason)` in
  `crates/autobahn-server/src/service/training.rs`. Updates the `model`
  column on the attempt row, records a `model_changed` event with `{attempt,
  from, to, reason}` in the same transaction, and returns `(id, new_model)`.
  The event is not in `catch_up`, consistent with other admin-only events.
- `attempt-set-model <attempt-id> <model> --reason <text>` in
  `crates/autobahn-server/src/main.rs`. CLI prints the new model value.
  Omitting `--model` clears the field.
- Tests in `crates/autobahn-server/tests/training.rs`: change to a new model,
  clear to None, unknown id returns `Error::NotFound`, event is not in
  `catch_up`.
- Documentation in `CHANGELOG.md`, `docs/design.md` ("Changing an attempt's
  model"), and this journal entry.

## Decisions

- The event kind is `model_changed`, not `attempt_model_changed`, matching
  `training_changed` from `project-training`.
- No migration needed; the `model` column already exists on the `attempts`
  table (set at record time).

## Ruled out

- MCP tool or HTTP endpoint: the admin CLI's direct database access is the
  pattern for operations without actor context (same as `set_training_opt_in`).
