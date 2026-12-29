---
status: shipped
opened: 2026-12-28
updated: 2026-12-28
task: AB-3697
branch: task/ab-3697
prs: []
---
# Blocked on a person or on a machine

## Goal

The attention feed listed every `blocked` task as waiting on a person. A task
that completes on its own (a backfill a watcher polls, a sampler that exits at
a known time, a parked experiment) paged the owner next to real decisions.
Mark what a block waits on and page only for a person.

## Decisions

- One nullable column, `tasks.blocked_on` (`person` | `external`), migration
  `crates/autobahn-server/migrations/0032_blocked_on.sql`. Unset behaves as
  before (listed), so no backfill and nothing silently disappears.
- `attention`'s `blocked` kind skips `external` (`service/attention.rs`); no
  separate non-paging kind. `project_brief` and searches still show the task.
- A trigger clears the column when the state changes to anything but
  `blocked`, so no state-changing path needs to remember to.
- `release_task` to `blocked` on an `experiment`-labelled task with park lines
  in the handoff sets `external` (`service/tasks.rs`). Done in the server
  because every client release goes through it and the park-line parser is
  shared (`autobahn-types`); no client change.
- A held actor cannot set or clear it: `external` removes a task from the
  owner's feed.

## Ruled out

- `blocked_until` (a dated wait): a second mechanism for the same feed rule.
  Reopen if an `external` wait with no one to return the task proves common.
- A separate `blocked_external` attention kind: the request was to stop
  paging; a non-paging kind adds an order and doc surface for no reader.
  Reopen if someone asks where the external waits went: a kind would list
  them without paging.

## How to verify

`cargo test --locked --workspace`; the tests are in
`crates/autobahn-server/tests/attention.rs` (`blocked_on_*`) and the rollback
list in `tests/memory_schema.rs`.
