---
status: shipped
opened: 2026-12-04
updated: 2026-12-04
task: AB-126
branch: task/ab-126
prs: []
---
# A supervisor started by a test hung in `finishing` for 17 h

## Goal

A `run-job` supervisor left by a test ran 17 h 44 min with parent pid 1, in
phase `finishing`, after the AB-110 result-grace stop. Its `supervisor.log`
had one line, "stopped after its result: ... had not exited 0 s later
(result_grace_seconds); it exited after SIGTERM". It had no children and no
network sockets, its tokio workers were parked, and it ignored SIGTERM
(AB-126, "Observed"). Find the await that never returned, bound the time a
job can spend after its worker, and stop tests from leaking supervisors.

## Cause

Identified by reading the code; the original process is gone, so the match
to it rests on its symptoms.

- `recovery_after_a_stop_after_result_says_so_in_the_handoff`
  (crates/autobahn-client/tests/supervisor.rs, added in 8a9acdd for AB-110)
  is the only test that combines a `claude-stream-json` worker, a result
  grace stop and a pause in `finishing`. Its worker prints a result event
  and sleeps, so the stop note reads "0 s later ... it exited after
  SIGTERM", the observed line.
- The debug hook `pause = ("in_finishing", path)` makes the supervisor call
  `pause_at` (crates/autobahn-client/src/supervisor.rs), which writes
  `<path>.paused` and sleeps in 50 ms steps until `<path>` exists. Nothing
  else bounds it. The test never creates `<path>`: it reads `state.json` and
  SIGKILLs the supervisor. If the test binary dies after the supervisor
  reaches the pause and before that SIGKILL, the supervisor waits forever.
  The 50 ms timer is the only thing that wakes the runtime, which matches the
  parked workers in `sample`.
- After the worker stage, `Signals::record_only` puts the SIGTERM handler in
  record mode, so SIGTERM is written to `state.json` and does not stop the
  supervisor. That is why SIGTERM was ignored.
- test-support/hygiene.rs kills processes naming the sandbox at process exit,
  but its header says "A run ended by a signal skips the check". The leaked
  supervisor's state dir was under `$TMPDIR/autobahn-test-87715-*`, a hygiene
  sandbox, so the test binary did not reach its exit check: it was killed by
  a signal, most likely when the AB-111 worker running it was stopped. I
  don't know which signal or why.

Reproduced with a script that starts the test binary on that test, SIGKILLs
it once `pause.paused` exists, waits 3 s and lists `run-job` processes
naming its sandbox. The script left a recovery process running 3 s after the
binary's death in 2 of 2 runs, and none in 7 runs with the owner watch
(below). The supervisor-in-`pause_at` case itself was not reproduced; the
test's SIGKILL reached it first both times.

## Production

The pause hook is compiled only into debug builds (`pause_point` returns at
once unless `cfg!(debug_assertions)`), so a release supervisor cannot hang
this way. Most other awaits between the worker's end and the job's end are a
git command (300 s timeout, `GIT_TIMEOUT` in
crates/autobahn-client/src/git.rs), a server call (15-minute
`RetryPolicy::SUPERVISOR` budget plus up to 120 s for the last try,
crates/autobahn-client/src/tracker.rs) or `check_pushed` (a finite list of
retry delays). No test drives each of those to its limit.

Some steps are not bounded on their own. `Snapshot::take`
(crates/autobahn-client/src/shared_state.rs) reads `info/attributes` and
`info/exclude` with a blocking `std::fs::read`, which never returns if a
worker replaces one with a FIFO. The /cs:review of 409409c reproduced this
in two runs. With no limit, `git status` in `gc::cache_dirs_warning`
blocked until its 300 s timeout and then `std::fs::read` blocked with no
children (seen by `sample` at 340 s). With a 3 s test limit, the backstop
killed the supervisor and its `git status`. So a release supervisor can
hang in `finishing`, and the backstop is what bounds it. The FIFO read is
AB-131 (a non-blocking read in `Snapshot::take`, fixed there) and not fixed here.

## Decisions (and why)

- A backstop: `Backstop` (supervisor.rs) starts a thread at the start of
  `after_worker` that SIGKILLs the supervisor's process group (itself and any
  git command it started; the worker leads its own group) if the job has not
  ended `AFTER_WORKER_LIMIT` (4 h) after the worker's end. Dropping it at the
  end of `after_worker` cancels it. The job is then left to recovery, which
  already handles a supervisor that dies at any point in `finishing` or
  `uploading` (the `exit_after` hook tests). 4 h is above the sum of the
  per-step bounds on the longest path, about 2.5 h, so it does not cut short
  a finish that is slow but progressing. It runs on a thread, not a tokio
  task, so a stalled runtime cannot delay it. Hook `after_worker_limit_ms`
  overrides it in debug builds.
- A marker: before its SIGKILL the backstop writes `after-worker-limit`
  (holding the limit, e.g. `4 h`) in the job's control directory. Recovery
  reads it and adds "killed by its after-worker limit (<limit>)" to the
  job's error (to its warnings when the outcome is already known) and to the
  handoff it writes, so a backstop kill is visible in the job record instead
  of looking like any other dead supervisor.
- Hook `owner_pid` (debug builds only): `run_job_main` starts a thread that
  checks every 200 ms whether that pid still exists; once it does not, it
  kills the worker's group (`procs::kill_worker_group` with the pid and start
  time from `state.json`) and then its own group. The test dispatchers in
  tests/supervisor.rs and tests/dispatch.rs set it to the test binary's pid.
  This covers the case hygiene cannot: a test binary ended by a signal. It
  applies to recovery processes as well, since `start_recovery` passes the
  same hooks.

## Ruled out

- A server call against a test server that has gone away: every tracker call
  has a budget and a per-try timeout, and the process had no sockets.
  Reopen if a supervisor is found stuck with a socket open.
- A child or group reap that was already done: the worker-stage waits all
  end before `finishing`, and nothing in `after_worker` waits on the worker.
  Reopen if a hang is seen in `stopping` or the worker stage.
- A channel whose sender was dropped: `after_worker` awaits no channel; the
  signal watch is not awaited after the worker stage.
- Kill-on-drop in each test's `Setup`: a test that panics drops `Setup`, but
  hygiene already kills and reports leftovers when the binary exits normally,
  and a binary killed by a signal runs no destructors. The owner watch covers
  both. Reopen if leftovers have to be attributed to a single test.
- Bounding `pause_at` itself: the backstop already bounds it, and the owner
  watch ends it within 200 ms of the test binary's death.

## Shipped

d036f4a, ed02e92 (the marker). Tests in tests/supervisor.rs:

- `a_supervisor_stuck_in_finishing_is_killed_at_its_limit`: a result-grace
  stop, then a pause in `finishing` whose file never appears, with a 2 s
  limit; the supervisor is gone within 30 s, its log names the limit, and
  recovery ends the job `supervisor_lost` with the worker's handoff, and
  the job's error and the handoff both contain "killed by its after-worker
  limit (2 s)". Mutation-checked: with `Backstop::start` removed it fails
  with "still waiting in finishing after its limit"; with the marker not
  written it fails at the job-error assertion; with the handoff line removed
  it fails at the handoff assertion.
- `a_supervisor_dies_with_its_test_owner`: `owner_pid` names a `sleep` the
  test kills and reaps; the supervisor and the worker are gone within 10 s.
  Mutation-checked: with the `watch_owner` call removed it fails with
  "outlived its owner".

## Left to do

- Done in AB-131 (`2026-12-04-fifo-in-git-info.md`): `Snapshot::take`'s
  blocking reads of `info/attributes` and `info/exclude` (Production, above)
  are replaced, and a FIFO there fails the job before git runs.
- When recovery finds the job's result already recorded, the limit note
  goes into the job's warnings (supervisor.rs, `recover_main`). No test
  covers that branch: removing the warnings push leaves
  `a_supervisor_stuck_in_finishing_is_killed_at_its_limit` passing.
- The recovery path (`recover_main`) has no backstop of its own. Its steps
  are bounded the same way by reading; not tested.
- On macOS, a process started by a test that detaches and does not name the
  sandbox is still not found by hygiene (its header, "Limitations").
  tests/interrupt.rs dispatches through a spawned `autobahn-client` MCP
  process, whose supervisors get no `owner_pid`; there is no option to pass
  one through the MCP process yet.
- `gc_skips_a_done_job_whose_supervisor_lock_is_held` failed once at
  tests/supervisor.rs:3759 (the second sweep did not remove the job dir) in
  the first full `cargo test --workspace` run on this branch, while other
  worktrees' test runs were active on the machine. It passed 5 of 5 alone and
  in two more full runs of tests/supervisor.rs. I did not check whether it
  fails on main. Both new threads run in that test's supervisor, but the
  owner watch acts only once the test binary is gone and the backstop only
  after 4 h.
