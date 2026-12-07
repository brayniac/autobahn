---
status: shipped
opened: 2026-12-07
updated: 2026-12-07
task: AB-129
branch: task/ab-129
prs: []
---
# a_failed_upload_is_retried_and_stored_once: the test's 200 ms retry budget ran out under load

## Goal

`a_failed_upload_is_retried_and_stored_once`
(`crates/autobahn-client/tests/dispatch.rs`) failed in a reviewer's full
`cargo test --workspace --all-targets --locked` on the AB-114 branch
(61afd61), at `dispatch.rs:2632` (AB-129). It passed 5 of 5 alone. The
AB-120 review saw it fail 2 of 36 runs with `job.attempt` None and one
attempt on the server (`2026-12-03-job-dir-gc.md`, "Review findings"). Find
the mechanism and fix it. Earlier intermittent client tests:
`2026-12-03-flaky-client-tests.md` (AB-111).

Outcome: the AB-129 failure and the AB-120 one are the same failure. The
test gave the supervisor a 200 ms retry budget, and under load the faulted
upload tries used all of it. The client is not at fault. The test now uses a
30 s budget. Failures went from 5 of 212 loaded runs to 0 of the same
number.

## The failure

The task body names the `job.warnings` assertion. At 61afd61, line 2632 is
`assert_eq!(job.attempt.as_deref(), Some(attempts[0].id.as_str()))`
(`git show 61afd61:crates/autobahn-client/tests/dispatch.rs | sed -n 2632p`).
So the reviewer's failure was the `job.attempt` assertion, the same
assertion the AB-120 review saw fail.

The assertion messages now print the fault and `job.warnings`. Every
reproduced failure of this kind was the `Fault::DropResponse` pass. Each
had one warning of this form (path and port vary):

```
the attempt was not recorded on the server: kept in <state>/supervisors/<id>/attempt.pending.json,
and sent again when the client next starts: autobahn at http://127.0.0.1:<port> unreachable for
0.2 s (2 tries): POST /api/attempts: 503 Service Unavailable: ""
```

Of the five failures captured with the messages, four said `(2 tries)` and
one said `(1 tries)`.

## Mechanism

- The test's `opts` (`tests/dispatch.rs`) sets the supervisor's hooks
  `retry_first_delay_ms: 10` and `retry_budget_ms: 200`. These replace the
  first delay and the budget of `RetryPolicy::SUPERVISOR`
  (`Hooks::supervisor_policy`, `src/supervisor.rs`). In production the
  budget is 15 minutes.
- `Tracker::post` (`src/tracker.rs`) retries a 503 under that policy. In
  `retrying`, once the budget is spent it returns `Unreachable` and makes no
  more tries.
- `upload_attempt_with` (`src/dispatch.rs`) uses its `delays` (the test's
  three 10 ms delays) only for errors other than `Unreachable`. For an
  `Unreachable` error it returns at once, and the pending file is kept.
- The test's front (`with_front`) fails the first two `POST /api/attempts`.
  With `DropResponse`, each faulted try first runs the server's insert of
  the attempt, then answers 503. Only the third try gets a response. All
  three tries, the server's two inserts included, must fit in 200 ms with
  two backoff waits of 5-10 ms and 10-20 ms. Under load they did not. The
  first try's insert had already stored the attempt, so the server had one
  attempt and the job had `attempt` None.
- This fits the AB-120 observation: a larger attempt body (the `env.txt`
  dump in the trajectory) makes each insert slower.

The AB-120 entry inferred "a dropped-response retry racing the first
request's insert". That is refuted by the code: the test's front sends the
503 for a `DropResponse` try only after the server's insert has finished, so
the client's next try cannot overlap it, and the server checks the
idempotency key and inserts inside one `BEGIN IMMEDIATE` transaction
(`service/training.rs`, `service/mod.rs`). The AB-120 failures were not
captured with their warnings; that they had this mechanism is inferred from
the same symptom. A note in that entry points here.

Prediction written before the loaded diagnostic runs: the warning would be
"the attempt was not recorded on the server", with `Unreachable` after
about 0.2 s, on the `DropResponse` pass. That is what the runs showed.

## How the runs were made

All runs were on one macOS machine, 16 cores, shared with other agents'
work, at load averages of 47 to 64 during the loops. The loops ran copies
of the dispatch test binary (`/tmp` scripts, not committed):

- `before`: the binary built at 1bd68aa.
- `diag`: 1bd68aa plus the assertion messages only. Its test behaviour is
  the same as `before`.
- `after`: the fix (the 30 s budget plus the same assertion messages).

Two load shapes:

- A: four copies of the full dispatch binary (116 tests each) at once, 15
  runs per copy.
- B: twelve loops of the target test alone
  (`a_failed_upload_is_retried_and_stored_once --exact`), 15 runs each, at
  the same time as four loops of the full binary, 8 runs each.

## Results

| Binary | Load | Budget failures (`job.attempt` None) | Other failures of the target test |
| --- | --- | --- | --- |
| before | A, 60 full runs | 2 of 60 | 0 |
| diag | A, 60 full runs | 0 of 60 | 0 |
| diag | B, 180 alone + 32 full | 4 of 180, 1 of 32 | 1 (`settled`, below) |
| after | B, 180 alone + 32 full | 0 of 180, 0 of 32 | 0 |

Before and after under load B: 5 of 212 against 0 of 212. At the before
rate (about 2.4%), 3/p is about 125 runs, so 212 clean runs is enough to
show the change. The two B loops were not run interleaved. In the after
loop, most of the 32 full runs came after the 180 single runs had finished,
so those full runs had less load than in the diag loop.

Mutation check: a temporary 150 ms sleep after the insert in the front's
`DropResponse` arm (not committed). With the old 200 ms budget the test
failed on the first run with "unreachable for 0.3 s (1 tries)". With the
30 s budget it passed.

## Fix

`a_failed_upload_is_retried_and_stored_once` builds its dispatcher with
`retry_budget_ms = 30_000` through a new helper, `fast_dispatcher_with`.
The tracker's waits still start at 10 ms, so the test takes as long as
before when the machine is not loaded. The other upload tests keep 200 ms.
Those whose faults never stop (`a_pending_attempt_is_uploaded_once_when_the_client_restarts`,
`a_pending_attempt_the_server_refuses_is_set_aside`) need the short budget
to fail quickly.

## Ruled out

- A client bug: the production budget is 15 minutes, so two slow tries do
  not use it up. When it is used up, the attempt stays in the pending file
  and the next client start uploads it, as the job's warning says.
  Reopen if a production job reports "unreachable" after less than its
  policy's budget.
- Making `upload_attempt_with` also apply its `delays` after
  `Unreachable`: that would add a second retry layer to every upload,
  production included, to fix a test setting. Reopen if a production
  upload is lost to a short budget.

## Left to do

- One loaded run failed in the target test's `settled` helper with
  "<id> kept its lock": the supervisor had not released
  `supervisor.lock` 10 s after `done`. That is 1 of 212 runs of `diag` under
  load B. Not investigated. The forked-child lock inheritance from
  `2026-12-04-gc-lock-held-flake.md` lasts only until `exec`, and the
  dispatcher's own lock descriptor stays `FD_CLOEXEC` in the parent (the
  child's `dup2` in `FdPlacement::pre_exec`, `src/procs.rs`). So that
  mechanism would not hold the lock for 10 s. This is from reading the code,
  not from a measurement.
- Other dispatch tests failed under these loads and were not investigated.
  Counts are in the verification section.

## Verification

Failures of other dispatch tests in the same loops (counts of runs):

- before, A: `a_busy_worker_is_stopped_at_its_cap` 4,
  `overlapping_jobs_do_not_report_each_others_branch_config` 2.
- diag, A: `a_workers_hook_does_not_reach_the_main_repository` 4,
  `overlapping_jobs_do_not_report_each_others_branch_config` 2,
  `extend_job_moves_the_deadline_up_to_the_cap` 1.
- diag, B: `a_busy_worker_is_stopped_at_its_cap` 1,
  `overlapping_jobs_do_not_report_each_others_branch_config` 2.
- after, B: `extend_job_moves_the_deadline_up_to_the_cap` 4,
  `a_busy_worker_is_stopped_at_its_cap` 1,
  `a_large_stdin_prompt_does_not_block_dispatch` 1,
  `a_worker_that_keeps_printing_runs_past_its_idle_timeout` 1.

The fix touches only the target test and the test helpers, so these are
outside it.

At f376a5a: `cargo fmt --all -- --check` and `cargo clippy --workspace
--all-targets --locked -- -D warnings` pass. `cargo test --workspace
--all-targets --locked --no-fail-fast` passed every test binary (25 result
lines, 0 failed; dispatch 116 of 116).
