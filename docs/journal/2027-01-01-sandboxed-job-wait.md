---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-5680
branch: task/ab-5680
prs: []
---
# Dispatch tests: where a sandboxed job's minute goes, and one shared wait

## Goal

Three sandboxed gc tests in `crates/autobahn-client/tests/dispatch.rs`
waited at most 60 s for their job and failed with `left: Running, right:
Failed` at a load of about 100 (task AB-5680; the task's own runs on
2026-12-31: 58.8 to 85.8 s until the job ended, all passing with a 400 s
wait). Find where the time goes, and give the tests a wait that holds on
a loaded machine while a job that never ends still fails.

## Where the time goes (measured)

Method: a temporary copy of
`gc_runs_no_filter_of_a_sandboxed_clone_outside_its_sandbox` that polled
the job's `state.json` every 100 ms and logged each phase change, with the
worker printing its start and end times, and a temporary line in
`main.rs`'s `sandbox-run` branch appending each run's start, duration and
program to a file. Neither was committed. One run at a load average of 81,
on main at 4f1f2944, 81.8 s from the test's start:

| Step | Wall | Under `sandbox-run` |
| --- | --- | --- |
| Test setup and dispatch until `running` | 11.0 s | 6 runs, 7.9 s (self-test 2.0 s, worker 2.7 s) |
| Worker script | 1.2 s | (inside the worker's run) |
| Worker end to `finishing` | 3.8 s | none |
| `finishing` (finish commit, handoff, checks) | 52.6 s | 29 git runs, 47.1 s |
| `uploading` to `done` | 14.3 s | 9 runs, 13.1 s |

The rows add up to 82.9 s, 1.1 s more than the total. The worker's row is
timed by the worker itself and probably overlaps the one before it.

Two earlier runs of the probe alone, at loads of 88 and 69, took
72.4 s and 67.1 s from dispatch to `done`, `finishing` 51.3 s and 48.8 s
of it. So the time is the job's end, not the sandbox's setup, and almost
all of it is the start of each sandboxed git command: 0.75 to 3.3 s per
`sandbox-run` for git commands that take milliseconds outside it.

Why each `sandbox-run` is slow here: its ruleset
(`supervisors/<id>/sandbox/ruleset.json`) held 18,554 Landlock rules
(14,211 read trees, 4,343 read files), 18,535 of them entries of `/tmp`,
which had about 17,800 entries on this machine. `sandbox-run --spec
<that file> -- /usr/bin/true` took 0.7 to 2.0 s (0.2 s of it system
time); with the read rules cut to four trees it took 0.03 to 0.06 s, and
with half the rules 0.4 to 0.6 s. A user and mount namespace alone
(`unshare -Urm true`) took 0.02 to 0.05 s, and `sandbox-run --check`
0.04 to 0.11 s. The read walk (`read_rules` in
`crates/autobahn-client/src/sandbox_linux.rs`) grants a directory whole
only when nothing beneath it is denied, and `/tmp` holds denied paths:
the socket canary directory (`socket_canary_dir`, under `/tmp`) and, in
these tests, the job's state directory and the test's home. So each entry
of `/tmp` becomes a rule, and every sandboxed command opens and adds them
all. rack-ci passing these tests says nothing about the time: its guest runs
kernel 6.12, which the sandbox refuses (`docs/design.md`), so there they
very probably return without running a job.

Inferred, not measured: a production job on this machine pays the same
cost, since the socket canary directory is in `/tmp` whatever the state
directory is.

## What shipped

`crates/autobahn-client/tests/dispatch.rs` (commit 417d0b46):

- `JOB_WAIT`, 600 s, and `wait_job(d, id)`, which calls
  `Dispatcher::wait(id, JOB_WAIT)`. `Dispatcher::wait`
  (`crates/autobahn-client/src/dispatch.rs`) polls every 250 ms and
  returns as soon as the job is `done`, so a passing test waits no longer
  than before. A job that never ends is returned still running after
  600 s and the test's assertion on its state fails, as with 60 s.
- Every wait of 30 to 300 s in the file (153 calls: the three gc tests and
  every other sandboxed test that waited 60 s, and the unsandboxed ones)
  calls `wait_job`, so the file has one limit instead of six.
- In four tests the old wait was part of the check: the leftover process
  that the job's end must kill slept for 30 or 300 s, so after a longer wait
  it would have ended by itself. It now sleeps for 900 s, longer than
  `JOB_WAIT` (`a_normal_exit_kills_the_workers_background_children`,
  `a_tool_call_that_ignores_sigterm_is_killed_after_the_grace`, and the macOS
  tests on `NESTED_BACKGROUND_FILTER`). The review of PR #383 found it.
- Kept as they were: the four waits inside a thread under an outer
  `recv_timeout(60 s)` (the FIFO handoff, a FIFO in `.git/info`, an
  unreadable `info/exclude` and a 1 TB handoff). What they assert is
  that the client does not block, and the outer 60 s against a block
  that never ends is that check; they run unsandboxed.

600 s is about 7 times the slowest end measured at a load of about 100
(85.8 s, task text) and leaves room for the loads of 190 seen in full
runs.

The first full run with `wait_job` (load about 75 to 85) passed 230 and
failed 2 tests, both on timers rather than job waits; commit c15a59f2:

- `a_claude_worker_alive_after_its_result_is_stopped_and_succeeds`
  asserted a duration under 5 s and measured 5198 ms. What the bound
  rules out is the slow ends: a SIGKILL after the test's 10 s
  `term_grace_ms` (11 s or more) and its 30 s cap. It is now under 11 s,
  which still fails both.
- `extend_job_just_before_the_idle_deadline_keeps_the_worker` called
  `Dispatcher::extend`, which waits 5 s for the supervisor to take the
  request; the deadline was up to 4 s away, and the deadline branch took
  it after those 5 s ("did not apply the extension within 5 s"). The test
  now writes the request itself with `jobfiles::request_extend`, checks it
  is before the deadline, and waits up to 60 s for its removal. Its checks
  are kept: the deadline moved by at least 50 s, the supervisor log says
  the deadline branch applied it, and the worker runs past the old
  deadline. `extend`'s own 5 s in `src/dispatch.rs` is unchanged.

## Ruled out

- Making the job faster in this task. The cost is the ruleset's size,
  which comes from the read walk's handling of `/tmp`; changing what the
  sandbox grants is a security change with its own tests, out of scope
  for a test-wait task. Reopen as its own task (see Left to do).
- Editing each 60 s to a larger number. The lead asked for one shared
  limit, and the failures in full runs moved between tests.

## Verification

- `cargo test --locked -p autobahn-client --test dispatch gc_` at a load
  of 71 to 80: 7 passed in 177.3 s, the five sandboxed jobs in parallel,
  each past 60 s.
- `cargo test --locked -p autobahn-client --test dispatch` at a load of
  about 80 to 90, after c15a59f2: 232 passed, 0 failed, in 544.1 s.

## Left to do

- AB-6245: the read walk makes one Landlock rule per entry of `/tmp` when a
  denied path is in `/tmp`, about 1 s per sandboxed command with 17,800 entries.
  Granting `/tmp` with the denied paths moved out of it, or the canary directory
  elsewhere, would remove it.
- `tests/supervisor.rs` and `tests/sandbox_run.rs` have their own job
  waits and timers that failed in full runs at a load of 100 to 190 (task
  notes); not changed here.
