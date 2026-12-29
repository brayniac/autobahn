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

`Who::allowed` inverted: only an event that takes or ends the lease
counts against the job — a claim or renewal that is not the job's, a
`task_released`, a `task_completed`, a `handoff_written` (sorted out by
the release/own-handoff rules), a `task_updated` with a `state` (the
server clears the lease on it, `tasks.rs`), and a `lease_expired` with
an actor. Everything else — a `progress` note or `owner_answer_applied`
by any actor, a `task_updated` without a `state` (title, body, assignee,
labels), attempt events — is allowed. The push is still guarded by S2
step 3: the renewal response's `lease_holder` and `lease_session_id`
(`holds`, AB-3660's session-scoped semantics) and the skew margin, so an
unknown future lease-taking event kind cannot slip a push through on the
classification alone. docs/design.md S1 ("Allowed events", the `Touched`
paragraph, findings-table row 2) updated in the same change.

Tests:

- `lease.rs` unit tests: `anothers_progress_answers_and_edits_are_not_a_loss`
  (progress, `owner_answer_applied`, label and title edits classify
  `Own`), and `state_moves_and_other_sessions_touch` (a `task_updated`
  with a state, another session's claim, a `task_completed` still
  classify `Touched`).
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
  lease. Rows 12–14 of the design table (recovery variants) still pass.

Verification: `cargo test --locked -p autobahn-client`.

## Decisions

- Decide from the lease, not the event order: the classification keeps
  using the history (needed because `lease_holder` is stale between
  expiry and sweep, and null after it), but only lease-taking events
  count. The lease fields themselves are checked where they are fresh,
  on the renewal response before a push (S2 step 3, unchanged).
- Unknown event kinds default to allowed. The alternative (allowlist
  with the new kinds added) would recreate this failure on the next new
  server event kind. The backstop is `holds` + the second classify in S2
  step 3: a genuine taking always records a claim, release, completion
  or state move, which stay not allowed.
- A `task_updated` without a `state` (body, title, assignee, labels) no
  longer reads as a loss. The server refuses such an edit on a leased
  task without `force` anyway, and with `force` or an older server the
  lease is untouched, so the job's push of its own branch stays correct.
  Reopen if a body edit mid-job turns out to need a push stop; the event
  id is still in the history for a later check.
- `handoff_written` stays not allowed: the `Released`/`OwnHandoff` rules
  need to see it, and a foreign handoff after the claim still means
  another owner acted.

## Ruled out

- "Don't write events while a job runs": the CANNON leads followed the
  skills (apply the owner answer right after dispatch); the task notes
  this is normal flow, so the reader of events had to change, not the
  writers.
- Consulting only `lease_holder`/`lease_session_id` and dropping the
  history classification: between expiry and the sweep the fields show a
  stale holder, and after another session's claim-and-release they show
  nobody; the history is what makes those cases decidable
  (docs/design.md S1's two server facts).

## Left to do

- Nothing for this task. The stage-1 `lease_check_on` in
  `supervisor.rs` (kept only for pending releases a stage-1 owner left)
  already counted only lease-shaped events and was not changed.
