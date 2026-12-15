---
status: shipped
opened: 2026-12-14
updated: 2026-12-14
task: AB-554
branch: task/ab-554
prs: []
---
# Supervisor tests leave a `run-job` behind under load

## Goal

`cargo test -p autobahn-client --test supervisor` passed every test and then
failed the hygiene check (`test-support/hygiene.rs`):

```
child process 73943 still running: /proc/self/exe run-job 6b208d8d-73837-0-a8d9be87 --state-dir /tmp/autobahn-test-44136-7e626d96/tmp/.tmpgznW2O/state
```

This happened in rack-ci/test for PR #156 (SystemsLab experiment
01a27713-71ea-71dd-b890-ebd510342c45). The task was to find the test, fix it
by PID or process group, and decide whether the check should wait longer.
Related: `2026-12-01-test-hygiene.md`, `2026-12-14-client-service.md`.

Outcome: two tests leaked by the same mechanism: a job's supervisor or
recovery process was still calling the test's server when the test returned.
One was `service_once_leaves_resume_off_when_its_interval_is_0`, shown by
the CI log. The other was an unidentified test whose in-process job's
recovery leaked once in a loaded local run. The test server now runs on a
thread of its own, and `Setup`'s `Drop` waits for every job's
`supervisor.lock` before stopping it (commit 96d5ec7). The hygiene check is
unchanged.

## Which test

A job id is `<unix secs hex>-<dispatcher pid>-<counter>-<random>`
(`new_job_id`, `src/dispatch.rs`).

- Dispatcher pid 73837 is not the test binary (44136). A child process
  dispatched the job: a `service` or an MCP client process.
- Counter 0 means it was that process's first dispatch, and there is no
  `--recover`, so the job was a new dispatch, not a recovery.
- `0x6b208d8d` is 2026-12-15 00:45:01 UTC. In the CI log,
  `service_once_leaves_resume_off_when_its_interval_is_0 ... ok` is at
  00:45:04. That test's second `service --once` process dispatches the
  resumed task as its first job. The other tests whose child processes
  dispatch new jobs finished elsewhere in the run:
  `the_service_resumes_a_parked_experiment_task_with_no_mcp_client` at
  00:45:59, and `a_running_client_resumes_...` and `job_outlives_client`'s two
  tests earlier, in name order.
- The run ended at 00:46:22. The supervisor was still running 78 s after the
  test returned.

This identification rests on the CI log and the job id. The failure was
not reproduced from this test locally. The mechanism was reproduced
deterministically (see Fix).

## Mechanism

The three resume tests waited until the task was in review and its attempt
was on the server, then returned. The supervisor makes the attempt visible on
the server before it reads the upload's response, and then runs
`job_end_cleanup` and writes `done` (`finish_job`, `src/supervisor.rs`).

The test's server was a task on the test's own tokio runtime (`setup`
before 96d5ec7), so it stopped when the test returned. If that happens
before the supervisor reads the response, every retry fails to connect. The
supervisor's retry budget is `RetryPolicy::SUPERVISOR`, 15 minutes
(`src/tracker.rs`). The `owner_pid` hook does not stop it in time. A job a
service dispatched has no hook. On an in-process job the hook names the test
binary, which is alive until after the exit check.

How often the window is open was measured with a temporary probe at the
point each test returned. The runs used the three tests, 15 runs, and 24 CPU
burners on a 16-core Mac. In 6 of 45 probes the supervisor was still alive:
4 were in phase `uploading` and 2 in `done` but not yet exited. Those runs
did not leak, because the server outlived the response. The leak needs both
the open window and a response lost to the shutdown. That fits a 358 s CI
run on a loaded guest, but this was not observed directly.

## Fix

A first fix (commit 4653914) made the three resume tests wait for each
job's owner to exit. In the 20-run series that followed, run 14 failed
the hygiene check with a different process:
`autobahn-client run-job 6b209f7c-51688-49-db1083e6 ... --recover`.
Dispatcher pid 51688 was the test binary itself. That was a recovery of a
job a test dispatched in-process, and the fix did not cover it. The same
`--recover` shape was reported from the AB-543 review. A temporary probe in
`Setup`'s `Drop` ran over 5 loaded runs. It found tests returning with a
held `supervisor.lock` in about 40 different tests, all in phase `done`.
That is the gap between writing `done` and exiting, which the check's 3 s
wait covers. The rarer case of a recovery still running did not occur in
those 5 runs. With that many tests returning with a lock held, I made the
fix in `Setup` rather than per test.

Commit 96d5ec7 (`tests/supervisor.rs`):

- `ServerThread` runs the setup's axum server on its own thread and
  current-thread runtime, so it keeps answering after the test body ends.
- `Setup`'s `Drop` waits up to 30 s (`OWNERS_EXIT_WAIT`) until no job's
  `supervisor.lock` is held. The lock is held by the supervisor or recovery
  process while it runs. The server stops after that wait. The wait is
  skipped when the test panicked.
- `a_test_returning_before_its_upload_leaves_no_supervisor` holds a
  supervisor at the `in_uploading` pause point, releases it and returns.
  With `OWNERS_EXIT_WAIT` set to 0 (the server stops when the test
  returns), the hygiene check failed in 3 of 3 runs, reporting the
  supervisor's `run-job`. With 30 s it passed 3 of 3.

The per-test waits of 4653914 are removed; `Drop` covers those tests.
An unloaded full run took 71 s, against 84 s before the change.

## Decisions

- The hygiene check keeps its 3 s wait for exiting children. The leaked
  process was not exiting: it was retrying a server that no longer existed,
  for up to 15 minutes. A longer wait would hide that leak. Reopen if a
  report shows a process that exits within seconds of the check.
- The fix is in the tests and changes no code. In production the server
  does not disappear while the supervisor runs, and a supervisor that retries
  for 15 minutes when the server is unreachable is the intended behaviour.
- The server moved to its own thread so `Setup`'s `Drop` can block. A
  `#[tokio::test]` runs on a current-thread runtime, so a blocking wait
  with the server on it would starve the server. The tests' proxies
  (`behind_proxy`) still run on the test's runtime. A job still calling the
  server through a proxy at test end makes `Drop` wait the full 30 s, after
  which the hygiene check reports the job's process.
- Waiting on `supervisor.lock` covers recovery processes, which take over
  the lock. The pid in `state.json`'s `owner` names the dead supervisor
  until the recovery writes its own.

## Runs

16-core macOS machine. Load was 24 shell busy loops plus `--test-threads=64`.

| What | Runs | Hygiene failures |
| --- | --- | --- |
| Whole binary, before the fix, 4 copies at once | 4 | 0 |
| Whole binary, before the fix, under load | 4 | 0 |
| The three resume tests, before the fix, under load | 15 | 0 (6/45 supervisors alive at return) |
| Whole binary, per-test fix (4653914), under load | 20 | 1 (`--recover`, see Fix) |
| Whole binary, `Setup` fix (96d5ec7), under load | 20 | 0 on their own; run 5 also failed `recovery_stops_an_engine_the_watched_worker_starts` (see below) |

## Other failures seen (not fixed here)

- `the_job_end_sweep_takes_only_the_jobs_processes` fails when several
  copies of the binary run at once. It uses a fixed job id
  (`6b0dd479-186-0-0badcafe`), so one copy's scan finds another copy's
  processes. This comes from running copies in parallel; CI runs one copy.
- `recovery_stops_an_idle_worker` failed once under load: `wait_done`'s
  timeout ran out with the phase still `recovering`. Fixed by AB-562, which
  raised its wait from 10 s to 60 s: the recovery was slow, not stalled.
- `recovery_stops_an_engine_the_watched_worker_starts` failed the same way
  once in the 96d5ec7 series. After a panic `Setup`'s `Drop` does not wait,
  so that run's hygiene check also listed the test's recovery, worker and a
  `sleep 0.05`. The check reported a test that had already failed. Both
  recovery-watch timeouts happened under 24 busy loops on 16 cores. The
  first was before any change here.
- Which test's recovery leaked in run 14 was not identified. The `Setup`
  fix covers any test that uses `setup()`.
