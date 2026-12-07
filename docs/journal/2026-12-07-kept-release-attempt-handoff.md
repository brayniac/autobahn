---
status: shipped
opened: 2026-12-07
updated: 2026-12-07
task: AB-97
branch: task/ab-97
prs: []
commits: [2bbd048]
---
# A kept release's attempt records the handoff and the worker's outcome

## Goal

When `finish`'s `release_task` runs out of budget, the supervisor keeps the
worker's handoff in `release.pending.json` (AB-91, 6aaf30e) and builds the
attempt before that release is made. The attempt was built with
`outcome: failed` (the job's error holds the release failure) and no
`handoff_id`. The next client start sent the release in
`resume_pending_releases` and then uploaded the attempt unchanged in
`resume_pending_attempts`, so the training export
(`crates/autobahn-server/src/service/training.rs`, `LEFT JOIN handoffs h ON
h.id = a.handoff_id`) had a successful run as a failure with no handoff body.
Found by reading code in the AB-91 review (from the AB-97 task body).

## What shipped

- `crates/autobahn-client/src/supervisor.rs`: `PendingRelease` gains
  `workers_handoff` (`#[serde(default)]`). `keep_release` sets it from
  `is_workers` on the main path and to false on the fallback path.
  `complete_pending_release`, when the flag is set, finds the recorded
  handoff's id (`write_handoff`'s response, or `recorded_handoff_id`, which
  reads the newest handoff and matches body and commit, as `finish` does)
  and `attach_handoff_to_pending_attempt` rewrites `attempt.pending.json`:
  `handoff_id`, `outcome: succeeded`, `error: None`.
- Tests in `crates/autobahn-client/tests/supervisor.rs`:
  `a_release_that_fails_past_its_budget_is_completed_at_the_next_client_start`
  (release path) and `a_kept_release_whose_lease_was_swept_writes_the_handoff`
  (write_handoff path) assert the uploaded attempt's `handoff_id` equals the
  task's latest handoff id and the outcome is `succeeded`.
  `a_kept_release_of_a_failed_job_records_the_dispatched_from_state` is the
  control: a failed worker's kept release leaves the attempt `failed` with
  no `handoff_id`.
- `docs/design.md` ("A release that runs out of budget", "Recording an
  attempt") and `CHANGELOG.md` (Unreleased, Fixed).

Verification: with `keep_release(state, &h, false)` on the main path, the
two positive tests fail on the `handoff_id` assertion and the control
passes; restored, all three pass.

## Decisions

- The outcome becomes `succeeded`. `AttemptOutcome::Succeeded` is defined as
  "the worker exited 0 and its work was pushed" (`crates/autobahn-types/src/lib.rs`);
  a release failure is not among the `Failed` causes, and once the release
  is made nothing about the run failed. Also applied when the lease had
  expired and only the handoff was written: the outcome describes the
  worker's run, not the task's state.
- An explicit flag in the file instead of comparing the kept body with
  `finish_input.body` in `state.json`: the fallback body differs from it,
  but a flag does not depend on that.
- Files written before the flag existed read as false and are left as
  built.

## Ruled out

- Updating an attempt already uploaded by the job: there is no API to
  change an attempt's `handoff_id` or outcome. Reopen if one is added.
- Setting `handoff_id` for a kept fallback handoff: the fallback text is the
  client's, and an attempt carries a handoff only when the worker wrote it
  (design.md, "Recording an attempt").

## Left to do

- If the in-job upload reached the server but its response was lost, the
  resumed upload sends the same idempotency key and the server returns the
  stored attempt, still `failed` with no handoff. Not addressed.
