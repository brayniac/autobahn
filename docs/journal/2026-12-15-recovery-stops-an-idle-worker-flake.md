---
status: shipped
opened: 2026-12-15
updated: 2026-12-15
task: AB-555
branch: task/ab-555
commits: [933e2b5]
---
# recovery_stops_an_idle_worker's 10 s wait under load

## Goal

`recovery_stops_an_idle_worker` (`crates/autobahn-client/tests/supervisor.rs`) failed under
load: the assert inside `wait_done` saw phase `recovering` where `done` was expected, after
`wait_done`'s 10 s ran out. The dispatch measured 4 failures in 20 runs at main (fc7265a) and
5 in 24 on AB-554's branch, on a 16-core macOS machine with four copies of the test binary in
parallel and eight busy loops. Decide whether the wait was too short for ordinary slowness or
whether recovery stalls, and fix the one it was. Earlier load-only flakes of other tests:
`2026-12-03-flaky-client-tests.md`, `2026-12-13-chatty-worker-idle-flake.md`.

Outcome: ordinary slowness under CPU contention, not a stall. The test now waits the 60 s the
other recovery tests wait (commit 933e2b5). No product code changed.

## What the wait covers

The test SIGKILLs a supervisor, then starts a second dispatcher, which recovers the job: it
watches the still-running worker, stops it at the 2 s idle deadline the test set, records the
handoff (`record_finish_input`, `src/supervisor.rs`) and then runs the finishing stage
(`finish_job`) before the state file reads `done`. Only the last of those is bounded by the
test's wait; the first is bounded by the job's own 2 s idle deadline.

## Measurements

One 16-core macOS machine shared with other agents' builds; 1-minute load averages of 98 to
248 during the loaded rounds. Each loaded round is four copies of the whole `supervisor` test
binary (16 test threads each) plus eight busy loops. The timing probe was a temporary loop in
the test reading `state.json` every 20 ms and printing each change of phase, `end`,
`kill_reason`, `released`, `finish_returned` and the warning count; it was not committed.

| How | Samples | Result |
| --- | --- | --- |
| Test alone | 4 | 2.8 s to 3.3 s from `d2.job` to `done` |
| Four copies, 8 test threads each | 20 | 3.3 s to 6.9 s, all passed the 10 s wait |
| Four copies, 16 test threads each | 20 | 4.1 s to 16.0 s; 10 s was inside that spread |

The stage breakdown of a slow round (13.8 s): 0.04 s to 2.44 s waiting for the 2 s idle
deadline, then 2.44 s to 3.78 s for recovery to record the kill reason, then **3.78 s to
12.11 s inside the finishing stage** (`released` and `finish_returned` set together, i.e.
`finish_job`'s server calls, git work and process waits), then 12.11 s to 13.82 s to `done`.
In an unloaded round the same gap was 0.76 s. The gap moves with the ambient load rather than
sitting at a constant, which is what rules a stall in or out.

## Decisions

- Raise the test's wait to 60 s, the budget every other recovery test in this file gives
  `wait_done`, and give the elapsed assertion the same number. 60 s still separates this test's
  subject from an unrelated failure: if recovery stopped applying the 2 s idle deadline, the job
  would end at the 300 s `max_deadline_ms` and the test would still fail, just later.
- No change to the recovery path. Nothing in it waits a fixed long interval on this route: the
  watch loop polls the worker once a second, and the tracker's exponential backoff
  (`src/tracker.rs`) only runs when a server call goes unanswered. Every loaded run answered;
  the failures were late, not stuck, and the slow part moved smoothly between 4 s and 16 s with
  the load instead of jumping in the 1 s, 2 s, 4 s steps a backoff would produce.

## Verified

- 20 consecutive loaded rounds (four copies of the binary plus eight busy loops, 1-minute load
  averages 98 to 248): 0 failures of this test. Before the change, one loaded round of the same
  shape failed all four copies.
- `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings` and
  `cargo test --workspace` (GIT_CONFIG_* unset) all pass.

## Other test failures seen under the same load

Not investigated, and present before this change as well. Over the 20 loaded rounds, other
tests in the same binary failed 112 times between them:
`the_job_end_sweep_takes_only_the_jobs_processes` (59),
`a_test_returning_before_its_upload_leaves_no_supervisor` (25),
`sigterm_while_uploading_only_records_it` (7),
`extend_job_while_recovery_watches_moves_the_deadline` (4), and nine others once or twice.
They fail the same way — a fixed wait in the test running out while the machine is 4.5x
oversubscribed. Open a task for them if they fail in CI too.