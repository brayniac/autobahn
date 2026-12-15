---
status: shipped
opened: 2026-12-14
updated: 2026-12-14
task: AB-195
branch: task/ab-195
prs: []
commits: [09585b0, 84e548a]
---
# a_failed_upload_is_retried_and_stored_once: the job-end sweep reported a killed process as left running

## Goal

The test `a_failed_upload_is_retried_and_stored_once`
(`crates/autobahn-client/tests/dispatch.rs`) failed under load: its
`job.warnings.is_empty()` assertion failed with "processes the worker
started were still running after the job-end kill: pid … in
…/worktree" — the warning `sweep_notes`
(`crates/autobahn-client/src/supervisor.rs`) puts on the job when
`procs::sweep_job_processes` reports `SweepReport::left`. The sweep and
the warning were added by AB-186 (2026-12-12-job-end-orphans.md, #135,
570ee24). Decide between (a) the sweep waits briefly or re-checks before
reporting a process as still running, and (b) the test tolerates the
warning; record the reason. No timeout widening without a mechanism
(AB-111 rule).

Outcome: (a), in the sweep. `sweep_job_processes` reads the start time of
each process in the last scan again before it puts it in `left`. The
dispatch test's own warning was not reproduced; the stress test reproduces
the race on the old code.

## What shipped

- `crates/autobahn-client/src/procs.rs`, `sweep_job_processes`: `left`
  drops a process of the last scan whose start time no longer reads as
  found (it exited, is a zombie, or its pid was reused). 09585b0 also
  dropped every process the sweep had signalled; 84e548a removed
  that, see Ruled out.
- `signal_process` returns whether `kill` returned 0. Before, it returned
  true whatever `kill` returned, so a process that could not be signalled
  (EPERM) was counted as signalled and listed as killed.
- `skip_kill_for_test`, debug builds only: `signal_process` on the calling
  thread reports success for a pid without sending the signal.
- Tests in `crates/autobahn-client/tests/supervisor.rs`:
  `a_process_that_exits_after_the_last_scan_is_not_reported_left_running`, 25
  rounds of 24 sleepers that exit by themselves 0 to 375 ms after starting
  while the sweep runs; `a_process_that_survives_the_kill_is_reported_left_running`,
  with one signalled survivor (the hook), one out-of-scope survivor and one
  killed process; `signal_process_reports_a_failed_kill`, using an invalid
  signal number.
- The sleeper takes `AUTOBAHN_TEST_EXIT_AFTER_MS`.
- `docs/design.md` and `CHANGELOG.md` describe the warning.

## The mechanism

Each round scans the process table (`scan_job_processes` reads the start
time of every process it enumerates), then signals each of the job's
processes (`signal_process` reads the start time again and signals only if
the two agree). If every process of a scan has exited by the re-read, nothing
is signalled, the loop ends, and the old code put that scan's whole list in
`left`. `all_processes` already skips zombies, so the window is the time
between the scan's read and the signal's re-read. Background QoS widens it.

A process still in the table after a signal keeps the loop going: it is
signalled again each round, up to `KILL_ROUNDS` (50) rounds with 100 ms
between them. One that is still there after the last round has outlived at
least 5 s of repeated SIGKILL and is reported.

## Reproduction

The dispatch test's own warning was not reproduced. The runs with 09585b0's
worker (one session, 2026-12-14): 10 at normal priority, 10 under
`taskpolicy -c background`, 12 concurrent under it, two whole `dispatch`
binaries at `--test-threads=8` under it, and a 120-run loop under it. None
showed the warning. The loop had 4 failures of other kinds: "kept its lock"
(dispatch.rs:4434) twice, "the intermediate exited with signal: 9" (:4473)
once and a job-state mismatch (:4475) once. They were not investigated.

The stress test is the reproduction of the race, under
`taskpolicy -c background`, failing with "left reported [pids]":

- 09585b0's worker: old code red 3 of 8, fixed 0 of 8.
- Review of 20551ee: old code red 3 of 12, fixed 0 of 12, also 0 of 12
  without the `signalled` filter.
- This change, the two binaries interleaved, 12 runs each: old `left` filter
  red 6 of 12, new 0 of 12. `HYGIENE_SKIP=1` turned off the test binary's exit
  check.

## Decisions

(a) over (b): the warning named processes that had exited, so it was wrong
for every user of the sweep, not only the test. No timeout changed (AB-111
rule).

## Ruled out

- Tolerating the warning in the test (b): the false warning would still be
  written to the job's state and log.
- Dropping every signalled process from `left` (09585b0): it claimed a
  signalled process cannot survive SIGKILL. That is false when `kill` fails
  (EPERM, for example another user's process) and for a process in
  uninterruptible sleep, and it hid both. The start-time re-read alone fixes
  the race.
- More rounds or longer gaps: the race is between one scan's read and the
  signal's re-read, so a longer wait does not remove it, and it slows job
  ends.

## Verification

- `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --
  -D warnings`, `cargo test --workspace --all-targets` with `GIT_CONFIG_*`
  unset: passed at 84e548a, 1064 tests, 7 ignored.
- Mutations seen red: adding a filter that drops signalled processes from
  `left` fails the survivor test; ignoring `kill`'s return value fails
  `signal_process_reports_a_failed_kill`.

## Left to do

- If the dispatch test's warning recurs, a process either survived the
  rounds or could not be signalled; the warning's pid and executable say
  which process to look at.
- The other background-QoS failures listed under Reproduction are separate.
