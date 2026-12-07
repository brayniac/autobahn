---
status: shipped
opened: 2026-12-07
updated: 2026-12-07
task: AB-96
branch: task/ab-96
prs: []
commits: []
---
# Client-start resumes skipped a job whose lock a forked child held

## Goal

`Dispatcher::resume_pending_releases` and `resume_pending_attempts`
(`crates/autobahn-client/src/dispatch.rs`) skipped a control directory when
`procs::try_lock_existing` on its `supervisor.lock` returned `Ok(None)`. A
`flock` lock belongs to the open file description, so a child forked while
this process holds the lock keeps a copy until its exec closes the
`O_CLOEXEC` descriptor. Every spawn with a `pre_exec` (the supervisor launch
in `supervisor.rs`, worker spawns using `FdPlacement::pre_exec`) forks. A
skipped job's kept release or pending attempt waited for the next client
start. AB-91 worked around it in `tests/supervisor.rs` with a `retried()`
helper that called each resume until it did something, for up to 10 s.

## Cause

The AB-96 task body records the AB-91 diagnostic: lock busy on an
immediate retry, free 200 ms later, no holder by the time `lsof` ran. The
holder was not identified by capture here either. One observation points
at a forked child of the test process: the first version of the new test's
helper took the job's lock with a single `try_lock_existing` right after
`resume_pending_releases` had dropped it, and that take failed 2 of 15
runs of the supervisor test binary ("the lock is free" expectation). No
other process works on a job whose supervisor has exited, so the holder was
a process forked from the test binary during the release pass.

## Measurements

All on a 16-CPU Mac shared with other sessions. "Run" is one run of the
whole `supervisor` test binary. ffe2ee8, 183b874, 80adee5 and 9a8de4c name
the worker's builds before the branch was rebased for merge; they are not
in the tree. The code that shipped is this change's squash commit.

| Build | Runs | Failed | What failed |
| --- | --- | --- | --- |
| b9f9552 with `retried()` calling once | 21 | 3 | `a_release_that_fails_past_its_budget_is_completed_at_the_next_client_start` (2), `an_attempt_waits_for_its_kept_release_when_the_release_gets_no_response` (1) |
| ffe2ee8 (fix, first helper) | 20 + 15 | 2 + 2, plus 1 run with 2 `sigterm_*` tests | the new test's helper precondition, every time; see Cause |
| 183b874 (helper waits for the lock) | 10 | 0 | then run 11 stalled, see below |
| 80adee5 (183b874 rebased onto ffab1bc) | 28 | 2 | run 8: `a_job_survives_its_client_exiting`, `a_job_survives_its_client_being_killed`, see below; run 28: `gc_keeps_a_worktree_whose_dot_git_links_to_its_gitdir_and_a_fifo_without_running_git`, see below |

Run 11 on 183b874 took 507 s instead of about 25 s and failed 11 tests:
every job they started began in the same second (10:21:45 local), stayed
in `running` or `finishing` with an empty `supervisor.log`, and the tests
timed out in `wait_done` (`tests/supervisor.rs:437`) or at 60 s. None of
those tests calls either resume function, and the new test passed in that
run. `2026-12-03-flaky-client-tests.md` records step times that rise with
machine load without a found mechanism; I don't know whether this is the
same thing. The run with two `sigterm_*` failures on ffe2ee8 took 74 s and
overlapped a `cargo clippy` build; its panic messages were not kept.

Runs 1-7 and 9-27 of the 28 runs on 80adee5 passed: 26 passed, 19 of them
consecutive (9-27). Load average was 50 to 140 on 16 CPUs during the loop.
Neither failure is in a test that calls either resume, and the new test
passed in every run.

- Run 8 hung for 600 s. The two tests' `autobahn-client` child processes
  were stuck in `_dyld_start` (sample(1), 128K footprint) from launch and
  never reached `main`. Another session's freshly built build script on the
  same machine (pid 23347) was stuck in `_dyld_start` at the same time. I
  killed the two clients by pid. I don't know whether the run-11 stall above
  had the same cause, or what stalls the launches.
- Run 28: gc kept the job with "its supervisor lock is held by another
  process". This is the same forked-child mechanism in `gc::sweep`. AB-128
  (b4af53b) added `sweep_now_unlocked` to retry it in the test helpers, but
  the fifo tests' shared body in `tests/supervisor.rs` calls `sweep_now`
  directly, so it can still see a fork-held lock. That exists on main and is
  outside this task.

Mutation checks of the new test, on ffe2ee8 and again on 9a8de4c (the
rebased fix; 3 runs of each mutation, all failed):
- `RESUME_LOCK_WAIT` set to 0 (the old skip in both resumes): fails at the
  release assertion, `left: 0, right: 1`.
- Only the attempt pass's retry removed (`CtlLock::Busy if false`): fails
  at the attempt assertion, `left: 0, right: 1`.

## What shipped

- `RESUME_LOCK_WAIT` (1 s), `CtlLock`, `lock_ctl` and `LockRetry` in
  `crates/autobahn-client/src/dispatch.rs`. Both resumes try a held lock
  again every 50 ms until 1 s after the first round that found one held.
  `resume_pending_releases` moved its per-job body into
  `resume_release`.
- `retried()` removed from `tests/supervisor.rs`; each kept-release test
  calls each resume once.
- Test `client_start_resumes_wait_for_a_lock_a_forked_child_holds`: a job
  with a kept release; for each resume, a child forked with the job's lock
  keeps it for 100 ms while the parent's copy is closed; each resume must
  take the job. The helper waits until it holds the lock before it forks,
  and the child closes every other inherited descriptor before it waits.
- `docs/design.md` (kept releases; "Who finds dead jobs") and `CHANGELOG.md`
  Unreleased, Fixed.

## Decisions

- Option 1 of the task, retry a held lock, over option 2, one pass taking
  each lock once. One pass removes the case where the attempt pass follows
  the release pass's own lock, but not a copy made by a fork during any
  other holder's lock (a test's wait loop, `notices`, `gc`, a dispatch step).
  The retry covers both.
- The wait is shared by all held directories in one call (rounds every
  50 ms until 1 s after the first round that found a held lock), so a client
  start with many live supervisors waits at most about 1 s per resume.
- `resume_pending_attempts` retries only a held directory that has an
  `attempt.pending.json`. A live supervisor's directory usually has none, so
  a start does not wait for it. Other held directories are skipped at once
  as before; that only delays `clean_stale_tmp`.
- `resume_pending_releases` processes each directory with its lock held, as
  before, and re-checks that the release file is still there after taking it.

## Ruled out

- Option 2 alone, for the reason above. Reopen if a measurement shows the
  attempt pass right after the release pass is the only collision.

## Left to do

- The fifo gc tests in `tests/supervisor.rs` call `sweep_now` instead of
  `sweep_now_unlocked` and can fail on a fork-held lock (run 28 above); a
  separate task.
- None else for this task. A client start now waits up to 1 s per resume when a
  job with a kept release or pending attempt has its lock held by a live
  owner.

## How to verify

```sh
cargo test -p autobahn-client --test supervisor --locked -- client_start_resumes_wait_for_a_lock_a_forked_child_holds
for i in $(seq 20); do cargo test -p autobahn-client --test supervisor --locked 2>&1 | grep 'test result'; done
```
