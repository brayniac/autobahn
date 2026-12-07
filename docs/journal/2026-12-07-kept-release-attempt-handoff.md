---
status: shipped
opened: 2026-12-07
updated: 2026-12-07
task: AB-97
branch: task/ab-97
prs: []
commits: [2bbd048, 31c6b2f]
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
  `workers_handoff` and `worker_succeeded` (both `#[serde(default)]`).
  `keep_release` sets `workers_handoff` from `is_workers` and
  `worker_succeeded` from `error.is_none()` (the job's error before the
  finish failure) on the main path, and both to false on the fallback path.
  `complete_pending_release`, when either is set, calls
  `update_pending_attempt`, which rewrites `attempt.pending.json`:
  `outcome: succeeded` and `error: None` from `worker_succeeded`, and
  `handoff_id` from `workers_handoff`. The id is `write_handoff`'s response,
  or `recorded_handoff_id`, which reads the newest handoff and accepts it
  only if `kept_handoff_id` matches body and commit (2bbd048, 31c6b2f).
- `crates/autobahn-client/src/dispatch.rs`: `resume_pending_attempts` skips
  a control directory whose `release.pending.json` has
  `PendingRelease::updates_attempt()` true (31c6b2f).
- Tests in `crates/autobahn-client/tests/supervisor.rs`:
  `a_release_that_fails_past_its_budget_is_completed_at_the_next_client_start`
  (release path) and `a_kept_release_whose_lease_was_swept_writes_the_handoff`
  (write_handoff path) assert the uploaded attempt's `handoff_id` equals the
  task's latest handoff id and the outcome is `succeeded`.
  `a_kept_release_of_a_worker_with_no_handoff_file_uploads_a_succeeded_attempt`:
  exit 0 with no handoff file gives `succeeded` and no `handoff_id`.
  `an_attempt_waits_for_its_kept_release_when_the_release_gets_no_response`:
  a start whose release gets no response uploads nothing; the next start
  uploads the rewritten attempt once.
  `a_kept_release_of_a_failed_job_records_the_dispatched_from_state` is the
  control: a failed worker's kept release leaves the attempt `failed` with
  no `handoff_id`. Unit test
  `a_newer_handoff_by_someone_else_is_not_taken_for_the_kept_one` in
  `supervisor.rs` covers the body and commit match.
- `docs/design.md` ("A release that runs out of budget", "Recording an
  attempt") and `CHANGELOG.md` (Unreleased, Fixed; affects 0.1.9, the first
  tag containing 6aaf30e, to 0.1.13).

Verification (mutation, one run each):
- `keep_release(state, &h, false)` on the main path (2bbd048): the two
  `handoff_id` tests fail, the control passes.
- The skip in `resume_pending_attempts` disabled: the waiting test fails.
- The `worker_succeeded` branch in `update_pending_attempt` disabled: the
  no-handoff-file test and the release-path test fail.
- `kept_handoff_id` accepting any newest handoff: the unit test fails.

## Decisions

- The outcome becomes `succeeded` when the release was the job's only
  failure. `new_attempt` sets `Succeeded` exactly when `job.error` is None,
  so this is the attempt an in-job release would have produced. Also
  applied when the lease had expired and only the handoff was written: the
  outcome describes the worker's run, not the task's state.
- Worker success and handoff ownership are separate fields. A first version
  used `workers_handoff` for both, so a worker that exited 0 without a
  handoff file stayed `failed` after its release was made, while the same
  run with an in-job release was `succeeded` (review of 23af70f).
- Explicit fields in the file instead of comparing the kept body with
  `finish_input.body` in `state.json`: the fallback body differs from it,
  but a field does not depend on that.
- Files written before the fields existed read as false and are left as
  built.
- The attempt waits for its release rather than being uploaded at the same
  start. Otherwise a start whose release got no response uploads the
  unchanged attempt, and the next start, which makes the release, has no
  attempt to fix.

## Ruled out

- Updating an attempt already uploaded by the job: there is no API to
  change an attempt's `handoff_id` or outcome. Reopen if one is added.
- Setting `handoff_id` for a kept fallback handoff: the fallback text is the
  client's, and an attempt carries a handoff only when the worker wrote it
  (design.md, "Recording an attempt").

## Left to do

- If the in-job upload reached the server but its response was lost, the
  resumed upload sends the same idempotency key and the server returns the
  stored attempt, still `failed` with no handoff. Not addressed; it needs a
  server API to update an attempt.
- A release file written for another server (left by
  `resume_pending_releases`) also holds back the attempt, which is written
  for the same server, until a client for that server starts.
