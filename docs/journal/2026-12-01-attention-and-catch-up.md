---
status: shipped
opened: 2026-12-01
updated: 2026-12-01
task: AB-44
branch: task/ab-44
prs: []
---
# Attention and catch-up queries across projects

## Goal

One query for everything waiting on a person across visible projects
(`attention`), and one for what happened in a window (`catch_up`), both
respecting per-token project visibility.

## What landed

- `crates/autobahn-server/src/service/attention.rs`: `Service::attention` and
  `Service::catch_up`.
- Migration `0007_catchup_marks.sql`: one row per actor holding the id of the last
  event delivered to the actor's last all-projects catch-up with no start.
- MCP tools `attention` and `catch_up` (`src/mcp.rs`); JSON API
  `GET /api/attention` and `GET /api/catchup` (`src/api.rs`).
- Tests in `crates/autobahn-server/tests/attention.rs`; the behaviour is
  specified in `docs/design.md`, "Attention and catch-up".

## Decisions

- `catch_up` replaces the MCP tool `recent_activity`. A second tool returning
  events would overlap it. The service method and `GET /api/activity` stay
  because `project_brief` calls the method (`service/projects.rs`) and the
  HTTP feed filters by customer.
- The catch-up mark is stored per actor, not per scope. One mark is enough for
  "since my last catch-up"; per-scope marks would need a key design for
  project lists.
- The mark is an event id, not a timestamp (changed after the first review
  of the first attempt). A timestamp mark repeated same-millisecond events
  after a truncated page and could skip events committing during the query. A truncated call moves the mark to the last returned id; a
  complete call moves it to the newest id read in the query's transaction.
  A call naming projects leaves the mark, since it did not cover everything.
- Lease expiry is detected both before the sweep (`lease_expires_at` in the
  past on an `in_progress` task) and after it (newest `lease_expired` event
  recorded `in_progress`, task now `ready`, no claim since). After the sweep
  the task row no longer shows the lease.
- No CLI subcommand: the server's CLI has no caller identity, so a visibility-
  scoped query has no meaning there.

## Ruled out

- Reporting timed-out and canceled jobs as their own kinds. The server stores
  attempts as `succeeded` or `failed` (`migrations/0003_training.sql`) and has
  no job table. Reopen if the client records the cause as a structured field.
- A "blocked on a decision" kind. No such state or tag exists; every `blocked`
  task is listed. Reopen if a tag or reason field is added.

## Left to do

- Add `attention` and `catch_up` to the tool tables in the autobahn skill
  under `plugins/`, if wanted; no test requires it.
- Record on the attempt whether a failure was a timeout or a cancel (client
  change), then split `failed_attempt` by cause.

## Verification

`cargo test -p autobahn-server --test attention` (12 tests). Removing the
visibility filter from `Service::rows` makes
`attention_respects_project_visibility` fail.
