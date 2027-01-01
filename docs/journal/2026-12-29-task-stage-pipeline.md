---
status: open
opened: 2026-12-29
updated: 2027-01-01
task: AB-3996
branch: task/ab-3996
prs: []
---
# A derived SDLC stage per task, and the pipeline view (design)

## Goal

The owner reads boards kanban-style and cannot see what stage work is in:
"Blocked for 'waiting for experiment' is bad. I want to see what's in
development, review, test, research, ci/cd... something more state machine
and workflow based" (owner direction on AB-3996, 2026-12-29). The task
states are the scheduling machine and must not change; design a derived
`stage` computed from data the server already holds, and a pipeline view
that replaces kanban-style reading.

## Done

Design written: `docs/pipeline.md`, linked from the task bullet of
`docs/design.md`'s "Data model". It covers the signals (all existing: state,
proposed, labels, `blocked_on` from migration 0032, leases and
`in_progress_from`, park lines via `autobahn_types::experiment`, attempts and
reviews, groups, slots and selections, owner questions), the stage taxonomy and
its derivation table (14 rows, first match wins; working names inbox, idea,
research, queued, development, measuring, review, merge, needs-you,
waiting-external, done, canceled; no `test` stage), a walk of the conflict cases
through it, where derivation runs (server-side at read time in
`service/stage.rs`; `Option` fields `stage`, `stage_detail` and `needs_owner` on
`get_task`, `search_tasks` and `project_brief`; never stored), the stage as a
pure function `stage(history, t)` with the two values the history lacks today,
the web pipeline view (per-project section of `/p/KEY` and a fleet-wide
`/pipeline`, read-only), consistency rules and the tests that pin them, usage by
stage in two views that reconcile (section 6.1), and the phase split (phase 1
needs no new client or lead writer; phase 2 gets CI from the Integrator's
`autobahn-park: ci` lines and an optional deploy stage behind a per-project
setting).

The first attempt (749e39b) was sent back by review: its table read a
resumed experiment as measuring (`claim_task` leaves a `blocked` task
`blocked`), a lead's review as development (a claim from review becomes
`in_progress`), hid a question on a task in review, and had no answer for
requirement 6 (the stage at a past time, usage by stage). The second
(b712475) fixed those, but its replay disagreed with the live read on an
expired lease, on the `needs-owner` label and on old group slots; the lead
corrected that text.

Task 1 (AB-4043) records the two values section 3.2 named as missing.
`task_released` carries `blocked_on`, the value the release wrote
(`release_task_job` in `crates/autobahn-server/src/service/tasks.rs`, the
only writer of that event). Migration 0039
(`crates/autobahn-server/migrations/0039_group_job_ended_at.sql`) adds
`group_jobs.ended_at` and backfills it; `set_slot` in
`crates/autobahn-server/src/service/groups.rs`, through which every move to
`ended`, `canceled` or `replaced` goes, sets it with `COALESCE`, so only the
first end counts. Tests: `task_released_records_blocked_on` in
`tests/attention.rs`; `every_slot_writer_sets_ended_at_on_the_first_end_only`,
`a_reopened_group_keeps_its_earlier_slots_end_times` and
`migration_0039_backfills_ended_at_from_the_attempt_else_the_group` in
`tests/groups.rs`. The migration is 0039, not the 0033 the design names:
0033 to 0038 were taken by other work.

The review found that the backfill the design gave (the group's `updated_at`
for a slot without an attempt) could be earlier than the slot's claim: an
open group's `updated_at` is when it was created or last reopened. The
migration now takes the slot's `claimed_at` if that is later. The value is an
approximation for those slots: too late for one that ended before its group
was reopened, which the last check of PR #393 reproduced. The migration's
comment calls it a lower bound; that is wrong, and it stays because sqlx
checks a migration's text.

## Decisions

- Derive at read time, server-side, so MCP clients and the web agree; a
  stored stage column was ruled out (`docs/pipeline.md` section 8).
- Precedence (section 5): work in hand (a lead reviewing, a job running, a
  resumed experiment) wins over a question, which `needs_owner` carries to
  the Waiting band; a question or a person wins over parked, external,
  review and merge; the state machine outranks stale park lines.
- The stage is `stage(history, t)`, reading no clock and no value
  overwritten in place, so a timeline can be rebuilt and recomputed under a
  later taxonomy (section 3.2). Task 1 records the two missing values.
- Usage by stage reads the existing usage rows now and the planned
  `usage_ledger` of docs/design.md ("Accounting schema") later, not a
  scheme of its own (section 6.1).
- Deploy is not derived in phase 1 and its task is not filed until the
  owner answers Q3: the server has no release record to bind to
  (section 6).

- `blocked_on` is recorded on every `task_released`, null included, so a
  replay tells "unset" from "not recorded" by the key's presence: an event
  from before AB-4043 has no key (section 3.2's default applies), a later
  one always has it.
- `ended_at` is not returned by `get_group` yet: task 6 reads the column,
  and no reader needs it through a tool. Reopen if the web group view or a
  client wants the slot's end time.

## Ruled out

- A park-line cache column (`tasks.park_lines`, in 749e39b): it is
  overwritten in place, so it cannot give the park lines at a past time,
  and only blocked tasks labelled `experiment` need a handoff body, which
  `lead_demand` already reads. Reopen if that read is measurably slow.
- See also `docs/pipeline.md` section 8 (stored stage column, new task
  states, web-only derivation, a server-side CI poller, stage-driven
  behaviour), each with a reopen condition there.

## Left to do

- Once the design is accepted, the lead files the six implementation tasks
  of `docs/pipeline.md` section 9 in the AB backlog and asks the four
  structured owner questions of section 10 with `ask_owner` on AB-3996.
- Tasks 2 to 4 have landed (AB-4044, AB-4045, AB-4046; see CHANGELOG.md)
  and task 1 with AB-4043. Tasks 5 and 6 are left.
- Implementation per those tasks; this entry moves to `shipped` when the
  phase 1 tasks land, or records the owner's redirections.

## How to verify

Read `docs/pipeline.md` against the signals it cites: `tasks`,
`in_progress_from` and `blocked_on` (migrations 0001, 0009, 0032), the
claim and lease-sweep `UPDATE`s in
`crates/autobahn-server/src/service/tasks.rs`, park lines
(`crates/autobahn-types/src/experiment.rs`), reviews (migrations 0003,
0016), groups (migration 0018), owner questions (migration 0029),
`lead_usage` (migration 0015), and the "Experiments", "Parking on CI",
"Lead demand" and "Accounting schema" sections of `docs/design.md`.
Docs-only change: no code to run.
