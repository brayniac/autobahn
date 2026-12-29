---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3841
branch: task/ab-3841
prs: []
---
# The supervisor decides "lease lost" from the lease, not from event order

## Goal

On the first unattended fleet night (2026-12-29), three jobs' failure
reports led with "the job's lease was lost (event N (… ) follows the
job's claim)" although `get_task` showed the lease still held by the
worker with the job's `lease_session_id`. The events were an attended
lead's `log_progress` on a claimed task, and a dispatching lead's
`owner_answer_applied` seconds after the workers' claims — both normal
lead flow (the skills ask a lead to apply an owner answer after
dispatch). The workers had failed for an unrelated reason (an exhausted
model limit), and the "needs attention" hook text led with the bogus
lease-loss line.

The cause: S1's classification (`Who::allowed` in
`crates/autobahn-client/src/lease.rs`) treated every event outside a
narrow allowlist (the job's claims, its own `progress`, the sweeper's
`lease_expired`, attempt events) as `Class::Touched`, so any other
actor's event after the claim read as a loss, whatever the lease said.

## What shipped

`Who::allowed` inverted: only an event that takes the lease or the task
counts against the job — a claim or renewal that is not the job's, a
`task_released`, a `task_completed`, a `handoff_written` (sorted out by
the release/own-handoff rules), a `group_abandoned` (the sweep records it
after `lease_expired`, `sweep_expired_leases` in
`crates/autobahn-server/src/service/tasks.rs`), a `lease_expired` with an
actor, and a `task_updated` whose data has a `state`, `reproposed`,
`title`, `body` or `acceptance` (`RESCOPE` in `lease.rs`). A state or a
re-proposal clears the lease (`update_task`, `LEASE_CLEARED`); a title,
body or acceptance edit changes the text the job works from. Everything
else — a `progress` note or `owner_answer_applied` by any actor, a label,
priority, assignee, workstream or `blocked_on` edit, attempt events — is
allowed. The push is still guarded by S2 step 3: the renewal
response's `lease_holder` and `lease_session_id` (`holds`, AB-3660's
session-scoped semantics) and the skew margin, so an unknown future
lease-taking event kind cannot slip a push through on the classification
alone. docs/design.md S1 ("Allowed events", the `Touched` paragraph,
findings-table row 2) updated in the same change.

Tests:

- `lease.rs` unit tests: `anothers_progress_and_answers_are_not_a_loss`
  (progress and `owner_answer_applied` classify `Own`),
  `label_and_other_metadata_edits_are_not_a_loss` (labels, priority,
  assignee, workstream, `blocked_on`, and a forced labels edit, by either
  actor, classify `Own`), `edits_state_moves_and_other_sessions_touch` (a
  `task_updated` with a state, `reproposed`, title, body or acceptance,
  another session's claim, a `task_completed` classify `Touched`),
  `a_group_abandon_is_a_loss` and `a_lease_expired_with_an_actor_is_a_loss`.
  Each fails when its key or arm is removed from `Who::allowed`.
- `tests/supervisor.rs` `a_label_edit_on_the_claimed_task_is_not_a_lease_loss`:
  a labels-only `update_task` mid-run by the worker's own actor without
  `force`, then (fresh setup) by another actor with `force`; the job ends
  `succeeded` with no `lease_lost` and no side branch. Fails when every
  `task_updated` is a loss, and when a forced edit is.
- `tests/supervisor.rs`
  `anothers_progress_and_answers_on_the_claimed_task_are_not_a_lease_loss`:
  the fleet-night shapes end to end — another actor's `log_progress` and
  a full ask/answer/`apply_answer` flow while the worker holds the
  lease, then the worker exits 3. The job records no `lease_lost`, no
  side branch, releases the task normally, and the needs-attention line
  (`notices::render`) names only "worker exited with exit status: 3",
  with no lease text. Failed against the old classification (the
  `progress` event classified `Touched`).
- `tests/supervisor.rs` `a_lease_reclaimed_by_another_session_is_still_a_loss`:
  the lease expires and another session of the same actor claims; the
  live supervisor still reports "the job's lease was lost
  (… task_claimed …)", releases nothing, and the other session keeps the
  lease. Rows 12–14 of the design table (recovery variants) and the S11
  body-edit acceptance tests
  (`a_late_recovery_after_a_body_edit_uses_the_side_branch` and the two
  side-handoff retries) still pass.

Verification: `cargo test --locked -p autobahn-client`.

## Decisions

- Decide from the lease, not the event order: the classification keeps
  using the history (needed because `lease_holder` is stale between
  expiry and sweep, and null after it), but only lease- or task-taking
  events count. The lease fields themselves are checked where they are
  fresh, on the renewal response before a push (S2 step 3, unchanged).
- Unknown event kinds default to allowed. The alternative (allowlist
  with the new kinds added) would recreate this failure on the next new
  server event kind (`owner_answer_applied` postdates S1's allowlist).
  The backstop is `holds` + the second classify in S2 step 3: a genuine
  taking always records a claim, release, completion, group abandon or
  state-moving update, which stay not allowed.
- A `task_updated` counts as a taking only when its data has a `state`,
  `reproposed`, `title`, `body` or `acceptance`. A state or re-proposal
  clears the lease. A title, body or acceptance edit may leave the lease
  naming the job (`foreign_lease` in `update_task` refuses only a
  different actor, so any session of the worker's actor edits without
  `force`), but the job is working from text that has changed, and a late
  recovery must not push stale work to the task branch: the S11 tests
  (`a_late_recovery_after_a_body_edit_uses_the_side_branch` and the two
  side-handoff recovery tests) failed when a first draft allowed every
  edit without a state. A label, priority, assignee, workstream or
  `blocked_on` edit changes neither lease nor scope, and the task asks
  that a label edit not trip the check. `update_task` also writes
  `forced_over_lease` (alone when a forced edit changes nothing) and
  `declined` (always with a `state`); neither re-scopes the task by
  itself. Reopen if `update_task` gains
  a field that re-scopes the task.
- `group_abandoned` is not allowed: the sweep records it after
  `lease_expired` so that a job that wakes reads the abandon as a lost
  lease. Allowing it (as a first version of this change did) made such a
  job retry its claim and report "the lease could not be secured".
- `handoff_written` stays not allowed: the `Released`/`OwnHandoff` rules
  need to see it, and a foreign handoff after the claim still means
  another owner acted.

## Ruled out

- "Don't write events while a job runs": the dispatching leads followed
  the skills (apply the owner answer right after dispatch); the task notes
  this is normal flow, so the reader of events had to change, not the
  writers.
- Consulting only `lease_holder`/`lease_session_id` and dropping the
  history classification: between expiry and the sweep the fields show a
  stale holder, and after another session's claim-and-release they show
  nobody; the history is what makes those cases decidable
  (docs/design.md S1's two server facts).
- Allowing every `task_updated` without a `state`: see Decisions (it
  broke the S11 body-edit acceptance tests).
- Keeping every `task_updated` as a loss because the server refuses such
  edits while a live lease stands: false. `foreign_lease` refuses only a
  different actor, and a forced edit without a state leaves holder and
  session unchanged, so a label edit on a healthy claimed task read as a
  loss.

## Left to do

- Nothing for this task. The stage-1 `lease_check_on` in
  `supervisor.rs` (kept only for pending releases a stage-1 owner left)
  already counted only lease-shaped events and was not changed.
