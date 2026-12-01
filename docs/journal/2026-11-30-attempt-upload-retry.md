---
status: shipped
opened: 2026-11-30
updated: 2026-12-01
task: AB-3
branch: task/ab-3
prs: []
commits: [937b1f5]
---
# Attempt uploads are retried and resumed instead of lost

Status: shipped. Retrospective entry, reconstructed on 2026-12-01 from the body of the
pull request behind 937b1f5 (subject `(#31)`, not public) and its commit message;
opened is the merge date.

## Goal

A dispatched job's attempt upload that failed lost the attempt. A lost attempt
has no prompt, trajectory or diff on the server, so the run could not be
reviewed or exported (pull request body behind 937b1f5, not public).

## What landed

All from 937b1f5 (subject `(#31)`) and the pull request body (not public):

- `NewAttempt.idempotency_key` in autobahn-types. Migration
  `0004_attempt_idempotency.sql` adds the column and a partial unique index on
  `(actor_id, idempotency_key)`. A repeated key for the same task returns the
  stored attempt. For another task it returns 409.
- The client writes `attempt.pending.json` (`{server, attempt}`) in the job
  directory before the first POST, through a per-process tmp file and a
  rename. It retries after 2, 10 and 30 s and deletes the file on success.
  401, 408, 429, 5xx and transport errors are retried. Other 4xx move the file
  to `attempt.rejected.json`.
- The job stays `running` until the upload succeeds or its tries end, then gets
  its final state and attempt id together.
- At every client start, pending files under the state directory are uploaded
  in the background. Files written for another server are left and logged at
  warn. A trailing `/` is ignored when comparing server URLs. A 403, 404 or 401
  at resume leaves the file. Stale tmp files are removed.
- `docs/design.md` "Recording an attempt" describes this. The `job_status`,
  `wait_job` and `cancel_job` descriptions and the delegate skill say a job
  stays running through its upload.

## Decisions

- Reverse the earlier choice to set the job's final state before the upload.
  The dispatcher's handoff had asked for that order; attempt 2 followed it and
  was rejected for it (pull request body behind 937b1f5, "Process", not public). The job now stays `running`
  until the upload ends, so a job that is no longer running has an attempt id
  or a warning saying whether the attempt was kept.
- Treat 401 as retryable. Attempt 1 treated it as permanent and was rejected
  (pull request body behind 937b1f5, not public).
- Write the pending file before the first POST. Attempt 1 had a loss window
  during the first POST (pull request body behind 937b1f5, not public).
- Deduplicate on the task as well as the key. Attempt 1's dedup ignored the
  task (pull request body behind 937b1f5, not public); the server now returns 409 for a key used on another
  task (937b1f5, second commit message).

## Ruled out

- Setting the job's final state before the upload (above). Reopen if a consumer
  needs the final state before the upload ends; that consumer would also need
  to handle a job with no attempt id yet.
## Review findings

- The bare pending-file form (no `server` field). It was written only by an
  unmerged attempt and is no longer read (937b1f5, fifth commit message).

## Verification

From the pull request body behind 937b1f5 (not public): `cargo fmt --all -- --check`,
`cargo clippy --workspace --all-targets -- -D warnings` and
`cargo test --workspace` (188 tests, merged with main at 013a5bb, subject `(#30)`) passed. Each test
was seen failing under a mutation of the code it covers. Reviews checked
concurrent resumes of one file and a resume during the owner's upload: each
records once. I did not re-run these for this entry.

## Left to do

- Upgrade the server before clients. An old server ignores the key, so a retry
  after a lost response there records a duplicate (pull request body behind 937b1f5, "Deploy
  order", not public). The migration is additive.
