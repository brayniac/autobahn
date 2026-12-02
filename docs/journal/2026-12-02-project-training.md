---
status: shipped
opened: 2026-12-02
updated: 2026-12-02
task: AB-49
branch: task/ab-49
prs: []
---
# Per-project training setting

Status: shipped.

## Goal

Training opt-in was per customer only (`customers.training_opt_in`). A
customer-level default that each project can override in either direction was
wanted (AB-49, task 5 of `docs/review-panel.md`).

## What landed

- `projects.training` (`crates/autobahn-server/migrations/0010_project_training.sql`):
  NULL inherits the customer, 1 opts in, 0 opts out. Keyed by project id.
- The effective value, `COALESCE(p.training, c.training_opt_in) != 0`, is
  read in `record_attempt` (what content is stored) and `training_attempts`
  (what an export includes), both in
  `crates/autobahn-server/src/service/training.rs`. Nothing else read
  `customers.training_opt_in`.
- `Service::set_project_training` and `autobahn-admin project-training
  PROJECT in|out|inherit`. PROJECT is matched with `push_key_match`, so a
  former key (AB-66) works. The command records `training_changed` with
  `{from, to}` (null = inherit) scoped to the project. `catch_up` does not
  list it, as with `training_opt_in_changed`.
- `Project` (from `get_project`, `list_projects`) gains `training` and
  `training_source` (`project` or `customer`).
- Tests in `crates/autobahn-server/tests/training.rs`: project in under
  customer out, project out under customer in, inherit, rename survival,
  event.

## Decisions

- The setting is CLI-only like the customer's, since it decides whether code
  is kept.
- Changing it does not delete content already stored, matching
  `training-opt-in`.
- Effective value is computed in SQL at each read, not copied to tasks or
  attempts, so a change applies to the next attempt and the next export.

## Ruled out

- Resolving the project through `resolve_project`: it takes an actor and
  filters by membership; the admin CLI has no actor. `rename_project` already
  uses `push_key_match` directly for the same reason.

## Left to do

- Nothing for this effort.
