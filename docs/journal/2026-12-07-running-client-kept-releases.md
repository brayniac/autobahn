---
status: shipped
opened: 2026-12-07
updated: 2026-12-07
task: AB-100
branch: task/ab-100
prs: []
commits: [85f954b, fdef745, ee1e917, 083d44e, 34fe737]
---
# A running client sends kept releases

## Goal

AB-91 (PR #26) keeps a release that runs out of its 15-minute budget in
`release.pending.json`, and `Dispatcher::resume_pending_releases` sent it
only from the client's start-up task (`crates/autobahn-client/src/main.rs`
at 03afd83). `log_progress` sets a lease to `MAX(expiry, now + 30 min)`
(`crates/autobahn-server/src/service/tasks.rs`), so a job that ran longer
than 30 minutes has at most 30 minutes of lease left when its worker exits,
and the release can use up to 17 of them before it is kept. Without a
client start before the lease expired, the sweeper returned the task to
`ready` (or `review`/`blocked`) and the next start only wrote the handoff.
This came from reading code in the PR #26 review; it was not observed.

## What shipped

All in 85f954b.

- `Dispatcher::resume_kept_releases_every` (`dispatch.rs`): every
  `PENDING_RELEASE_EVERY` (60 s), if `has_pending_releases`, runs the
  releases and then `resume_pending_attempts`. `main.rs` spawns it after the
  start-up resumes, outside a dispatched worker's client. A debug build
  reads `AUTOBAHN_TEST_PENDING_RELEASE_EVERY_MS` for tests.
- The pass retries each kept release's calls for `RUNNING_RESUME_BUDGET`
  (10 s), not the supervisor's 15 minutes.
- `complete_pending_release` (`supervisor.rs`): when the lease check fails
  and `own_release` finds the first failing event after the claim is the
  job's own `task_released` into the kept state, it reports "already
  released", sets `released`, and takes the handoff id from the event's
  `handoff_id`.
- `tests/support/proxy.rs`: `restart_to` forwards to a new upstream.
- Tests: `a_running_client_completes_a_release_kept_after_it_started` and
  `a_kept_release_already_applied_is_reported_as_released`
  (`tests/supervisor.rs`), `calls_across_a_server_restart_that_loses_the_session_succeed`
  (`tests/retry.rs`), unit test
  `own_release_is_the_jobs_release_into_the_kept_state_first_after_its_claim`.
- `docs/design.md`, "A release that runs out of budget": the running-client
  pass, the already-released case, and the `backlog` exception to "the
  sweeper returns the task to the state the release would have" (also
  corrected in `2026-12-02-retry-server-calls.md`, Ruled out).

Verification (mutation, one run each):
- The spawn in `main.rs` removed: the running-client test fails after 60 s
  ("the running client did not send the kept release").
- `own_release`'s result discarded: the already-applied test fails.
- The restart test asserts the new server answered at least one 404 and got
  one `initialize`; both the safe `get_task` and the unsent-only
  `claim_task` succeed after it.
- `update_pending_attempt` runs before `remove_file` in
  `complete_pending_release`, so a client that sees the release file gone
  finds the attempt file already rewritten. No test catches the race.
- Final runs: `cargo test -p autobahn-client --test supervisor -- a_running_client_completes a_kept_release_already_applied`
  (two supervisor tests) and
  `cargo test -p autobahn-client --test retry -- calls_across` (one retry
  test). Both passed on 2026-12-07: 2 passed (supervisor), 1 passed (retry).

## Decisions

- A short budget per pass. The job's supervisor lock is held while its
  release is tried (`resume_releases`). With the 15-minute budget, a down
  server kept the lock for the whole budget; the first version of the
  running-client test failed on exactly that ("the lock stayed held" in the
  helper that waits for it). A later pass tries again, so nothing is lost.
- The pass runs only while a `release.pending.json` exists, as the task
  asked. A pending attempt whose upload got no response in a pass waits for
  the next client start; the attempt does not race a lease.
- `own_release` requires the event's state to equal the kept state, its
  actor to be the worker's actor, and it to be the first failing event after
  the job's claim. Later events (another claim) do not change the answer:
  the job's release was made.

## Ruled out

- Leaving the start-up pass to wait: it runs once, so a release kept after
  the client started was never sent by that client. Reopen if client
  processes become short-lived enough that a start always follows a job's
  end within 30 min.
- Testing the loop through a library call only: the test drives the real
  binary (`McpProc`), so it fails if `main.rs` does not start the loop.
  Reopen if main.rs's spawn moves into a library function a test can call.

## Left to do

- A `release.pending.json` this client cannot send (other server, unknown
  worker, no token) logs its warning every 60 s.
- A pending attempt whose upload got no response in a pass waits for the
  next pass or start.
