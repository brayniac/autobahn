---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3757
branch: task/ab-3757
prs: []
---
# The leftover-scan tests counted a concurrent suite's sleepers, and a scoped sweep reported a mid-exit process as left

## Goal

Two tests of the job-end sweep in
`crates/autobahn-client/tests/supervisor.rs` failed while a second copy of
the suite ran from another checkout on the same machine (seen 2026-12-28,
both passed alone on rerun):
`a_process_that_survives_the_kill_is_reported_left_running` with two extra
pids in `SweepReport::left`, and
`a_process_that_exits_after_the_last_scan_is_not_reported_left_running`
with `left` not empty. The extra pids were the other checkout's re-exec'd
test binary (`sleeper_argv`) under the other run's `/tmp/autobahn-test-*`
temp dir. Make concurrent suites not fail each other.

Outcome: three causes, all fixed. The tests' job ids were fixed strings, so
two runs' sleepers carried the same `AUTOBAHN_WORKER` marker and each run's
scans took the other's; the ids are now unique per run. Fixing that exposed
a second, rarer race: a scoped sweep reported a process mid-exit as left
running; the `left` filter now confirms with a second read after a round's
gap. The third was in the survivor test itself: its sleepers expired
before the sweep ended on a loaded machine (cause 3).

## The mechanism

Cause 1, the cross-run marker match. `scan_job_processes`
(`crates/autobahn-client/src/procs.rs`) takes any process on the machine
whose environment has `AUTOBAHN_WORKER=<job id>`, wherever it runs. That
breadth is deliberate: a worker's process can run outside the job
directory, and a real job id (`dispatch::new_job_id`,
`crates/autobahn-client/src/dispatch.rs`) embeds the time, the pid, a
counter and random hex, so no two jobs share a marker. The tests, though,
used fixed ids such as `"6b0dd479-195-1-0badcafe"`, the same string in
every checkout. A concurrent run's sleepers matched, the sweep's `scope`
(the test's own temp dir) rightly kept them from being signalled, and
the sweep reported them in `left`, failing the exact assertions. So the
production sweep's breadth stands; the test configuration was wrong.
`scan_test_id` in the test file now builds each id from the test
process's pid and `procs::random_hex()`, and the six scan/sweep tests
(186-0 to 186-3, 195-0, 195-1; the id takes a number per
test) use it. The group-kill tests keep fixed
ids: `kill_worker_group` and `kill_owner_group` look only inside one
process group, which another run's processes cannot join.

Cause 2, the mid-exit report. With unique ids, the two-instance
reproduction still failed `a_process_that_exits_after_the_last_scan…`
about once per two runs of three iterations, now with one of its own
sleepers in `left` ("round 9: left reported [pid]"). For a pid to be
reported left, every `signal_process` in the sweep's final round must
return false while the `left` filter's `start_time` re-read (the AB-195
fix, 2026-12-14-job-end-sweep-left-race.md) still reads `Found`. A process
mid-exit does exactly that on Linux: during an `exit_group` the cwd link
is already unreadable, so the scoped signal skips it before reading the
start time, while `/proc/<pid>/stat` still shows a non-Z state. The
machine load of a second suite widened the window enough to hit. An
unscoped sweep (production passes `scope: None`) self-corrects — `kill`
on a mid-exit process succeeds, forcing another round whose rescan drops
the zombie — so only a scoped sweep (tests, and a debug build's
`Hooks::sweep_scope`) reached the report; but `left` claiming a dead
process is wrong anywhere, so the fix is in `sweep_job_processes`: when
the filtered `left` is not empty, read each candidate's start time once
more after `KILL_ROUND_GAP` (100 ms) and keep only those still found. A
genuine leftover still reads `Found`; a mid-exit process is a zombie or
gone by then unless its exit takes longer than the gap. The entry
2026-12-14-job-end-sweep-left-race.md rules out more rounds or longer gaps,
because a wait does not remove its race and slows job ends. This is a
different race, which a wait does close, and the wait happens only when
`left` is not empty.

Cause 3, the sleepers expire.
`a_process_that_survives_the_kill_is_reported_left_running`
uses `skip_kill_for_test`, so the survivor is never killed and the sweep
runs all 50 `KILL_ROUNDS`. Each round is a 100 ms gap plus a scan of the
whole process table. The sleepers lived 60 s, so once a round averaged over
about 1.2 s they exited by themselves, `left` came back empty and the
assertion failed. The fix is in the test. Its sleepers now use
`AUTOBAHN_TEST_EXIT_AFTER_MS` of 300000, which outlives the sweep, and the
test kills and reaps all three children before it checks the result, so a
failed check leaves no sleeper behind. Proof: with `KILL_ROUND_GAP` set to 1300 ms temporarily, the old test failed
after about 60 s with `left: []` and the new one passed after about 90 s.

## Reproduction

`cargo test --locked -p autobahn-client --test supervisor --no-run`, then
two copies of the built binary run the three sweep tests concurrently, three
iterations each (the script is in the entry because it is not worth a
file in the tree):

```sh
run() { i=0; while [ $i -lt 3 ]; do
  $BIN --test-threads=2 a_process_that the_job_end_sweep_takes \
    || echo "instance $1 iteration $i FAILED"; i=$((i+1)); done; }
run a & run b & wait
```

- Old code: 6 of 6 iterations failed, with the other instance's pids (its
  temp dir in the leftovers' cwd) in `left` — the field failure's shape.
- Unique ids only: 3 of 6 iterations failed, now with one own sleeper in
  `left` (cause 2).
- Both fixes: 0 of 30 iterations failed (five passes of the script, two
  instances of three iterations each).

## Decisions

- Unique test ids over scoping the tests' assertions: scoped assertions
  would still let this run's sleepers pollute the other run's `left` and
  `in_dir`, and 195-0's `left.is_empty()` is the property under test.
  The production sweep is untouched by this half (test-only).
- The mid-exit confirmation lives in `sweep_job_processes`, not the tests:
  the report is wrong for any scoped caller, and a 100 ms delay only when
  `left` would be non-empty costs a sweep that found leftovers nothing
  noticeable (the rounds already take up to 5 s).

## Ruled out

- Scoping the scan by exe or cwd (the task's first suggestion): the
  production scan must take a marked process wherever it is; the marker,
  unique per job, is the scope. Reopen if a real job id ever repeats.
- Treating `kill` success on a zombie as the fix for cause 2: the scoped
  path returns before `kill`, at the cwd read, so no signal outcome is
  available there.
- A retry loop instead of one confirming read: the window is usually
  under 1 ms but reached tens of ms on a loaded host (32,000 killed
  processes polled: p50 about 0.3 ms, p99 7 to 17 ms, max 38 ms; an
  earlier, looser probe saw 64 ms); one 100 ms gap was enough in every run.
  Reopen (lengthen or loop) if "left reported" recurs with a pid whose
  process was exiting.

## Verification

- The reproduction above: 0 of 30 concurrent iterations failed with the
  fixes for causes 1 and 2 (at c2040a3). On a busier machine the survivor
  test still failed until cause 3 was fixed; then all six scan and sweep
  tests passed in 8 of 8 concurrent iterations at a load of 210 to 250.
- `cargo test --locked -p autobahn-client --test supervisor` at a load of
  220 to 240: 275 passed, 6 failed, 1 ignored. None of the six is a sweep
  test. Rerun alone, three times each, they passed in 17 of 18 runs; the
  other run failed on a time limit.
- `cargo fmt --all -- --check` and
  `cargo clippy --locked --workspace --all-targets -- -D warnings` clean
  via `.autobahn/pre-handoff`.

## Left to do

- Nothing. If a sweep test flakes again, the message tells which cause
  recurred: a foreign temp dir in the cwd means the marker matched (cause
  1); an own sleeper in `left` means the exit race (cause 2); an empty
  `left` in the survivor test means its sleepers expired (cause 3).
