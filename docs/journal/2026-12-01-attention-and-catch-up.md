---
status: shipped
opened: 2026-12-01
updated: 2026-12-02
task: AB-44
branch: task/ab-44
prs: [10]
---
# Attention and catch-up queries across projects

## Goal

One query for everything waiting on a person across visible projects
(`attention`), and one for what happened in a window (`catch_up`), both
respecting per-token project visibility.

## What landed

- `crates/autobahn-server/src/service/attention.rs`: `Service::attention` and
  `Service::catch_up`.
- Migration `0007_catchup_marks.sql`: one row per actor holding the event id
  where its last all-projects catch-up without `since` or `after_event`
  stopped.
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
- The mark is an event id, not a timestamp. The first attempt used a
  timestamp; review showed it repeated same-millisecond events forever after a
  truncated page and could skip an event stamped before, but committed after,
  a catch-up read. A truncated call moves the mark to the last returned id; a
  complete call moves it to the newest id read in the query's transaction.
  A call naming projects leaves the mark, since it did not cover everything.
  The upsert keeps `MAX(event_id, excluded.event_id)` so concurrent calls by
  one actor cannot move it backwards; no test covers this, because the
  backwards case needs two calls interleaved between read and write.
- `after_event` (an event id lower bound) continues a truncated call that does
  not move the mark (one with `since` or `projects`). Without it such a call
  could only resume by time, which has the same-millisecond problem.
- `failed_attempt` is listed when no claim followed the `attempt_recorded`
  event of the task's newest failed attempt and no lease is live. The events
  do not record which run an attempt belongs to: the client releases the
  task, then uploads the attempt and retries failed uploads, and its release
  can fail.
  Rules that counted a redispatch from the release before the attempt were
  tried in review and ruled out: each hid a real failure in some sequence (a
  run whose own release failed, then a force-release; a late upload whose
  later lease expired or was completed). Taking the newest attempt of any
  outcome was also ruled out: a success uploaded late (kept by the client
  until its next start) hid a later failure, and the task was in no kind.
  The false positives that remain are in design.md: a late failure listed
  after the later lease ends, and a failure followed by a success with no
  claim between them, each until the next claim. Reopen if the client
  records the run's claim or release event id on the attempt, which would
  tie an attempt to its run.
- An "Open questions" `#` heading takes precedence over a bold label, and a
  label followed by text needs a colon. Accepting any line that starts with
  `**Open questions**` matched sentences such as "**Open questions** from
  before were answered" ahead of the real section.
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
- An index on `events.at` for the `since` path. `EXPLAIN QUERY PLAN` on the
  schema without `ANALYZE` still chooses `events_customer (customer_id, id)`
  for the `ORDER BY id`, so the index would cost writes and change nothing.
  The scan reads the visible customers' events; at a few thousand events that
  is cheap. Reopen if catch-up with `since` shows up in latency.
- A "blocked on a decision" kind. No such state or tag exists; every `blocked`
  task is listed. Reopen if a tag or reason field is added.

## Left to do

- Add `attention` and `catch_up` to the tool tables in the autobahn skill
  under `plugins/`, if wanted; no test requires it.
- Record on the attempt whether a failure was a timeout or a cancel (client
  change), then split `failed_attempt` by cause.

## Verification

`cargo test -p autobahn-server --test attention` (23 tests). Mutations seen
failing: removing the visibility filter from `Service::rows`
(`attention_respects_project_visibility`) or from the holding query
(`holding_lists_only_visible_leases`); dropping the "no claim since" clause
from the swept-lease query; letting project-scoped calls move the mark;
setting a truncated call's mark to the newest id; removing `doc_written` or
`project_updated` from `CATCH_UP_KINDS`; ignoring `after_event`; dropping
the open-task or swept `in_progress` conditions from the attention queries;
the live-lease or "claim after the attempt" conditions.
