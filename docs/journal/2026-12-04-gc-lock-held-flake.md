---
status: shipped
opened: 2026-12-04
updated: 2026-12-04
task: AB-128
branch: task/ab-128
prs: []
commits: [ee2c7a8]
---
# gc tests: a forked child held a done job's supervisor lock

## Goal

`gc_skips_a_done_job_whose_supervisor_lock_is_held`
(`crates/autobahn-client/tests/supervisor.rs`) failed once at its final
`assert_eq!(removed_paths(&r), vec![jd])`, on a loaded machine, with the
its report was not captured (AB-128). Find which rule kept the job directory and fix
the test or gc.

Outcome: the rule was rule 1, "its supervisor lock is held by another
process", held by a forked child of the test process. Test fix in
ee2c7a8; gc is not changed apart from exporting the reason string.

## How the runs were made

One macOS machine, 16 cores, shared with other agents' builds. Loops ran
the supervisor test binary directly (`/tmp` scripts, not committed).

- Full binary, `--test-threads=32`: 6 runs alone with 16 busy loops, then
  three or four copies of the binary at once (15, 18 and 32 runs): 71 runs
  in all. The target test passed every one. Sibling gc tests failed 5
  times: `gc_keeps_a_job_whose_files_this_client_cannot_read` 4 times and
  `gc_never_removes_a_worktree_with_unpushed_work` once. The 4 failures
  whose output was kept (one log was overwritten) all show the kept reason
  "its supervisor lock is held by another process". Other tests unrelated
  to gc also failed under that load (below).
- An amplifier, a temporary `#[ignore]` test (not committed): 24 copies of
  the target test's steps at once on a 16-thread runtime, in one process,
  each with its own state directory. Before the fix, 17 of 144 copies
  kept the job directory on the sweep after `drop(lock)`, each with "its
  supervisor lock is held by another process", even though the supervisor
  process had already exited. With one copy at a time, 0 of 48 did.
  `lsof` on the lock file, run when a copy failed, found no holder.

## Mechanism

`procs::try_lock` and `try_lock_existing` (`crates/autobahn-client/src/procs.rs`)
open the lock file with `O_CLOEXEC` and take a `flock`. The test process
starts supervisors through `supervisor.rs`'s launch, which sets a
`pre_exec` closure, so std forks there instead of using `posix_spawn`. A
child forked while some thread of the process holds a `flock` inherits
the open file description, and with it the lock, until it calls `exec`. Closing the parent's descriptor does not release the lock
while the child holds it. A Python check (fork, parent closes, child
sleeps 1 s before `execv`) showed the lock held after the parent's close
and free after the child's exec.

So in the target test, any other test's dispatch that forked while the
test held `supervisor.lock`, and had not reached `exec` when the test
dropped it, made the next sweep keep the job. The same applies after the
dispatcher or a sweep opened the lock, which is how a second sweep in the
sibling tests could find it held. The siblings could also sweep before the
supervisor itself exited: it writes `done` before it drops the lock, and
`builder_job` returned at `done`.

The one-copy control (0 of 48) and the lack of a holder in `lsof` a moment
later fit this: no other copy forked, and the holder had exec'd by the
time `lsof` ran.

## Fix

The `sweep` test helper (and `sweep_now_unlocked`, for the one test that
sweeps without waiting for process cwds) repeats the sweep for up to 10 s
while the report keeps a job for `gc::LOCK_HELD`. A sweep that finds a
job's lock held returns before touching that job, so repeating it is safe;
for a real sweep, earlier passes' removals are carried into the report. The
target test's first sweep, which must see the lock it holds, uses
`sweep_now`. `gc::LOCK_HELD` is the reason string, exported so the helper
does not copy it.

Interleaved amplifier runs, 5 pairs of 48: the old steps failed 2, 8, 3, 3
and 7 (23 of 240); the new helper failed 0 of 240.

## Ruled out

- Rule 3 (a process with its cwd in the job directory) and rule 5 (work
  not on a remote): every captured report gave the lock reason, none gave
  these.
- Waiting for the supervisor pid to exit in `builder_job`: tried, then
  dropped. The amplifier's `try_lock` right after the supervisor had exited
  still found the lock held, because the holder was a forked child.
- Probing the lock until it can be taken, then sweeping once: the probe
  opens the file too, and a fork during the probe holds it. In the
  amplifier it cut failures from 11 of 144 to 3 of 144. Reopen if the
  retry in the helper is ever unwanted.
- Changing gc to retry on a held lock: in production a job kept for a
  held lock is swept at the next hourly sweep, so nothing is lost. Reopen
  if a production lock check (recovery, a client start skipping a held
  control directory) is found to misread a forked child's lock as a live
  supervisor.

## Verification

- 51 full runs of the supervisor binary with the fix, three copies at once,
  `--test-threads=32`: the target test passed 51 of 51 and no gc test
  failed. In one run another test's output split the target's result line,
  but that run printed no `FAILED`. The same runs had `the_queue_is_fifo`
  fail 3 times and `recovery_kills_a_dead_workers_leftover_group` once.
- `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets
  --locked -- -D warnings` pass. `cargo test --workspace --all-targets
  --locked` failed once on `the_queue_is_fifo` (AB-124) at load average
  about 100 from other agents' work, then passed with `--no-fail-fast` on
  the next run.

## Left to do

- Other tests that failed under three or four concurrent copies of the
  supervisor binary, not investigated here: `the_queue_is_fifo` (5 times,
  at its 60 s wait; AB-124), `slots_are_per_worker` (2),
  `recovery_kills_a_live_worker_and_releases` (1),
  `recovery_kills_a_dead_workers_leftover_group` (1),
  `the_finder_does_not_wait_for_recovery` (1).
- The same fork inheritance applies to any lock the MCP client process
  holds while it launches supervisors, gc's `gc.lock` included (`lock_gc`
  already retries for 5 s for this reason). The review of this change
  traced every consumer of "lock held" by reading: `observe` behind
  `job_status` and `wait_job` (dispatch.rs), queued supervisors'
  `find_if_dead`, dispatch's job check, notices, gc, and the client-start
  passes `recover_dead_jobs` and `resume_pending_*`. Each skips the job
  for that pass and tries again later. None skips it for good. The longest
  delay is a pending release or attempt, which waits for the next client
  start.
- Done in AB-133: `gc_cli` (tests/supervisor.rs) re-runs
  `autobahn-client gc` for up to 10 s while stdout contains
  `gc::LOCK_HELD`, carrying forward the `removed` lines of earlier real
  passes. Before this it ran once, so
  `gc_dry_run_changes_nothing_and_lists_what_gc_removes` could see a
  job's lock held for the reason above.
