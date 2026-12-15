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

Outcome: `service_once_leaves_resume_off_when_its_interval_is_0` leaked it.
That test and the two other resume tests now wait for each job's owner
process to exit (commit 4653914). The hygiene check is unchanged.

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

This identification rests on the CI log and the job id. The hygiene failure
itself was not reproduced locally (see Runs).

## Mechanism

The three resume tests waited until the task was in review and its attempt
was on the server, then returned. The supervisor makes the attempt visible on
the server before it reads the upload's response, and then runs
`job_end_cleanup` and writes `done` (`finish_job`, `src/supervisor.rs`).

The test's server is a task on the test's own tokio runtime (`setup`), so it
stops when the test returns. If that happens before the supervisor reads the
response, every retry fails to connect. The supervisor's retry budget is
`RetryPolicy::SUPERVISOR`, 15 minutes (`src/tracker.rs`). A job a service
dispatched has no `owner_pid` hook, because only in-process `Dispatcher`s
built by the tests set it. So nothing stops the supervisor before the
binary's exit check.

How often the window is open was measured with a temporary probe at the
point each test returned. The runs used the three tests, 15 runs, and 24 CPU
burners on a 16-core Mac. In 6 of 45 probes the supervisor was still alive:
4 were in phase `uploading` and 2 in `done` but not yet exited. Those runs
did not leak, because the server outlived the response. The leak needs both
the open window and a response lost to the shutdown. That fits a 358 s CI
run on a loaded guest, but this was not observed directly.

## Fix

`wait_jobs_exited` (`tests/supervisor.rs`) waits for every job in the state
directory to reach `done`, then waits for the pid in its `owner` to be gone.
That pid is the supervisor or the last recovery process. The helper is
called at the end of:

- `service_once_leaves_resume_off_when_its_interval_is_0`
- `the_service_resumes_a_parked_experiment_task_with_no_mcp_client`
- `a_running_client_resumes_parked_experiment_tasks_with_the_configured_worker`

The other tests with a child-process dispatcher or recoverer already wait for
`done` (`wait_recovered`, `wait_job`, `cancel_job`). After `done` the
supervisor makes no server call, so the check's 3 s wait covers the exit.

## Decisions

- The hygiene check keeps its 3 s wait for exiting children. The leaked
  process was not exiting: it was retrying a server that no longer existed,
  for up to 15 minutes. A longer wait would hide that leak. Reopen if a
  report shows a process that exits within seconds of the check.
- The fix is in the tests and changes no code. In production the server
  does not disappear while the supervisor runs, and a supervisor that retries
  for 15 minutes when the server is unreachable is the intended behaviour.
- No sync wait in `Setup`'s `Drop`. A `#[tokio::test]` runs on a
  current-thread runtime that also serves the test's HTTP server. Blocking in
  `Drop` would starve the server, and the supervisor would wait for its
  response.

## Runs

16-core macOS machine. Load was 24 shell busy loops plus `--test-threads=64`.

| What | Runs | Hygiene failures |
| --- | --- | --- |
| Whole binary, before the fix, 4 copies at once | 4 | 0 |
| Whole binary, before the fix, under load | 4 | 0 |
| The three resume tests, before the fix, under load | 15 | 0 (6/45 supervisors alive at return) |
| Whole binary, with the fix, under load | 20 | see below |

## Other failures seen (not fixed here)

- `the_job_end_sweep_takes_only_the_jobs_processes` fails when several
  copies of the binary run at once. It uses a fixed job id
  (`6b0dd479-186-0-0badcafe`), so one copy's scan finds another copy's
  processes. This comes from running copies in parallel; CI runs one copy.
- `recovery_stops_an_idle_worker` failed once under load: `wait_done`'s
  timeout ran out with the phase still `recovering`.
- The earlier report of a leaked `run-job --recover` (a local
  full-workspace run during the AB-543 review) was not identified. No log
  was kept. Open a new entry if it recurs, with its hygiene line and the
  test log.
