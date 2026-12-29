---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-4044
branch: task/ab-4044
prs: []
---
# Derived stage, stage_detail and needs_owner on task reads

## Goal

Task 2 of `docs/pipeline.md` section 9 (design AB-3996, journal
`2026-12-29-task-stage-pipeline.md`): the derivation table of the design as
code, returned on task reads, with the owner's answers of 2026-12-29 folded
into the document. The states stay the scheduling machine; the stage is a
read-time function, never stored, and nothing may branch on it.

## Done

- `crates/autobahn-server/src/service/stage.rs`: `derive`, the table of
  `docs/pipeline.md` section 2 (rows 1-14, details per 2.3, research set
  per 2.1 as `RESEARCH_LABELS`) over a `StageSignals` struct and a time;
  and `Service::fill_stages`, the live read that fills the struct from
  current columns with batched queries per section 3 — newest attempt with
  its newest review and its group's newest selection, newest group with
  slot counts and selection, oldest open owner question, newest job claim
  from the lease lifecycle events (only for tasks in `review` or
  `in_progress`), and park lines (only for blocked tasks labelled
  `experiment`).
- `Option` fields `stage`, `stage_detail` and `needs_owner` on `Task`
  (`#[sqlx(skip)]`, omitted from JSON when unset) and `stage`/`needs_owner`
  on `TaskBrief`; filled by `get_task`, `search_tasks`, `search_tasks_page`
  and `project_brief` (which strips `stage_detail` from its open tasks, per
  section 3), and by nothing else. Tool descriptions of the three tools
  name the fields and say the `blocked` stage is narrower than the
  `blocked` state (`crates/autobahn-server/src/mcp.rs`).
- The merge gate reads the newest job claim from `events` (`events_task`
  index): it is shut while that claim has no attempt yet, and a claim
  released without a handoff (the job never ran) does not shut it.
  Confirmed that every client release before a worker ran leaves the
  handoff out: the two `job_outcome: not_started` releases in
  `crates/autobahn-client/src/dispatch.rs` and the supervisor's
  `With::NoRun` arm in `crates/autobahn-client/src/supervisor.rs`, which is
  exclusive with `With::Handoff`.
- `docs/pipeline.md` brought in line: the owner's stage names everywhere
  (`backlog`, `ready`, `blocked` for `idea`, `queued`,
  `waiting-external`), the research set adopted, the deploy stage deferred,
  the stage view as the default project page noted for AB-4045, the newest
  job claim added to the signals table and the query list, and section 10's
  open questions replaced with the answers.
- Table-driven tests through the public service calls
  (`crates/autobahn-server/tests/stage.rs`): one case per row of section 2,
  per walked case of section 2.2 and per conflict case of section 5, plus a
  canceled queued job on an accepted task, which must read `merge` again;
  each pins stage, a detail substring and `needs_owner`.

## Decisions (and why)

- An attempt counts as the newest job claim's when it carries the job id
  or was recorded at or after the claim: a client that records no job id
  ("attempts recorded outside dispatch", `autobahn_types::NewAttempt`)
  would otherwise shut the gate forever. Documented in section 2.
- Whether a claim's release was handoff-less is judged by the first
  lease-ending event after the claim (release, completion, expiry, state
  change or another session's claim), not by any later bare release, so a
  person's later release without a handoff is not read as "the job never
  ran". A forced release by someone else (`forced_over` set in
  `task_released`, `service/tasks.rs`) ends the stretch but does not count
  as "never ran": the job may still upload its attempt. `lease_broken` is
  not read: the dispatch's claim that broke the lease is recorded after it
  in the same transaction and ends the stretch itself, so a test cannot
  tell the two apart. Reopen if a lease can be broken without a claim.
- The fold reads `lease_renewed` as well as `task_claimed`: an actor that
  holds a plain lease and claims again with a job id records a renewal
  (`claim_task`, `service/tasks.rs`), as `selections.rs` and `training.rs`
  already read both. A renewal of the open job's own lease, or one with no
  job id, neither ends nor restarts the stretch.
- An accepted task whose rework job dies without recording an attempt
  stays in `review` until another attempt arrives: the shut gate cannot
  tell a dead job from a slow one. Said in `docs/pipeline.md` section 2.
  Reopen if it shows up on the board as a stuck task.
- An accept review can be recorded on a failed attempt, so the gate's
  `succeeded` check is live; a test in `tests/stage.rs`
  (`an_accepted_failed_attempt_does_not_open_the_gate`) pins it.
- The job-claim query runs only for tasks in `review` or `in_progress`:
  rows 4 and 10 are the only readers of the merge gate, and the events
  fetch is the widest of the batched reads.
- `stage` is a `String` on `Task` (values documented on the field), not a
  serde enum: the set may widen (phase 2 rows 1b and 8b) without a schema
  migration for clients.

## Ruled out

- Filling the fields in `mcp.rs` instead of the service: the web UI and
  the JSON endpoints would skew from the tools; the design names the
  service as the one shared place (`docs/pipeline.md` section 8).
- Reading the park lines for every blocked task: only `blocked` +
  `experiment` can reach row 8 (`docs/pipeline.md` section 3.1).
- Ignoring `lease_renewed` in the job-claim fold (the first version did,
  on the reason that a renewal does not end a stretch): a job's claim over
  its own actor's plain lease is recorded as a renewal and was missed
  (review of 2026-12-29).

## Left to do

- The replay test and the stage timeline (`stage(history, t)`) are task 6
  of the design; task 1 (recording `blocked_on` in `task_released`,
  `group_jobs.ended_at`) had not landed when this shipped and is not needed
  by the live read.
- The web pipeline views are AB-4045 (task 3) and task 4.

## How to verify

`cargo test --locked -p autobahn-server --test stage` runs the derivation
table; `cargo test --locked -p autobahn-server` the rest. Read
`docs/pipeline.md` sections 2-3 against `service/stage.rs`: the row order
is the `derive` function's, and the query list is `fill_stages`.
