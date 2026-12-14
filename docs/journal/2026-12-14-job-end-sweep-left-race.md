---
status: shipped
opened: 2026-12-14
updated: 2026-12-14
task: AB-195
branch: task/ab-195
prs: []
commits: [09585b0]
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

Outcome: (a), at the source. `sweep_job_processes` builds `left` from
only the processes the sweep did not signal and that still run under the
start time the last scan found (09585b0). The stress test that proves it
fails on the old code under background QoS (3 of 8 runs) and passes on
the new (0 of 8). The dispatch test's own warning was not reproduced in
the loaded runs recorded below; the mechanism it reports is fixed.

## What shipped

- `crates/autobahn-client/src/procs.rs`, `sweep_job_processes`:
  `SweepReport::left` now excludes every pid the sweep signalled and
  every process whose start time no longer reads as the process the scan
  found (it exited or had its pid reused). A process the sweep signalled
  cannot survive SIGKILL, however long its exit takes; a process outside
  the sweep's scope that survives the kill is still reported, as before
  (09585b0).
- `crates/autobahn-client/tests/supervisor.rs`:
  `a_process_killed_but_not_yet_exited_is_not_reported_left_running` —
  25 rounds of 24 sleepers that end by themselves after a staggered 0 to
  400 ms while the sweep runs, so processes exit between a scan's read
  and the signal's re-read; `left` must be empty every round.
  `a_process_that_survives_the_kill_is_reported_left_running` —
  deterministic: three sleepers in the sweep's scope are killed and never
  reported; three outside it survive and are reported.
- The sleeper body takes an opt-in `AUTOBAHN_TEST_EXIT_AFTER_MS`: the
  process exits after that delay, so a test can have processes end while
  a sweep runs.
- `docs/design.md`: the warning's bullet now says what `left` holds.

## The mechanism

Each sweep round scans the process table (`scan_job_processes` reads the
start time of every process it enumerates), then signals each process it
found (`signal_process` reads the start time again; it signals only when
the two agree). A process that exits between the scan's read and the
signal's re-read is enumerated but not signalled. When the round ends with
nothing to signal, the loop breaks and the old code put the last scan's
whole list in `left`, exiting processes included — the warning. On macOS a
killed process lingers in the process table until its parent reaps it:
after `kill -9` a child showed `ps` stat `?E` at about 4 ms and `Z` at
about 36 ms, and `kill(pid, 0)` keeps succeeding on an unreaped zombie.
Under background QoS the exit of a starved process can take seconds, which
is the load class where these flakes appear (2026-12-13-chatty-worker-idle-
flake.md). The fix re-checks: `left` holds only processes the sweep did
not signal and that still run under the start time it was found with.

## Reproduction

The dispatch test's own warning was not reproduced; the mechanism was:

- The mechanism, pre-fix: the stress test failed 3 of 8 runs under
  `taskpolicy -c background` with "left reported [pids], but every
  process was signalled" (one run reported 9 pids in one round); post-fix,
  0 of 8. The stress test is the reproduction.
- The dispatch test itself: 10 runs at normal priority, 10 under background
  QoS, 12 concurrent background-QoS runs, two whole `dispatch` binaries at
  `--test-threads=8` under background QoS, and a 120-run background-QoS
  loop: 0 occurrences of the warning. The loop's 4 failures were other
  flakes of the same test under load: "kept its lock"
  (dispatch.rs:4434, the retry-budget class of AB-129) twice, "the job
  supervisor did not start (the intermediate exited with signal: 9)"
  (:4473) once, and a job-state mismatch (:4475) once. Those are not
  investigated here.

## Decisions

(a) over (b), at the source rather than in the sweep's wait: the warning
is the sweep reporting on its own bookkeeping, and a process the sweep
killed is not "left running" by anything the test or gc cares about. The
re-check belongs in `sweep_job_processes` so every caller (the start of
`after_worker`, the stop path, recovery) gets it, and no test has to
tolerate a false report. No timeout changed (AB-111 rule).

## Ruled out

- Tolerating the warning in the test (b): the warning would still be
  written to the job's state and to `tracing`, and it would keep the
  journal chasing it.
- Waiting longer in the sweep (more rounds, longer gaps): would not change
  the semantics — the race is between a scan's enumeration and the signal's
  re-read within a round, so a longer wait only moves the window — and it
  slows every job end.
- Treating zombies as gone in the scan: `all_processes` already skips
  zombies on both OSes; the race is the window inside one round, not the
  zombie state itself.

## Verification

- `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets
  -- -D warnings`, `cargo test --workspace --all-targets` (with
  `GIT_CONFIG_*` unset) all pass at 09585b0 and the journal commit.
- The stress test fails on the old code: revert the `left` filter in
  `sweep_job_processes` (the three conditions `!kept.contains(p) &&
  !signalled.contains(p) && start_time(*p) == ProcRead::Found(..)`) and
  run it under `taskpolicy -c background`; it fails with "left reported".

## Left to do

- If the dispatch test's warning recurs, it is a different mechanism: the
  one fixed here is covered by the stress test. Look at `sweep_notes` and
  `sweep_job_processes` first.
- The other background-QoS flakes seen during the reproduction runs
  (dispatch.rs:4434 "kept its lock", :4473 the intermediate killed with
  signal 9, :4475 the job-state mismatch) are separate; none is the sweep
  warning.