---
status: shipped
opened: 2026-12-28
updated: 2026-12-28
task: AB-3651
branch: task/ab-3651
prs: []
commits: []
---
# A later pass skipped a done role job's revocation when a forked child held its lock

## Goal

Deflake `roles::token_files_left_on_a_done_job_are_revoked_by_a_later_pass`
(`crates/autobahn-client/tests/supervisor/roles.rs`). It failed once in the
v0.1.36 release tag's test run at the final `assert_revoked` (roles.rs:143,
"files left: true, tokens (4, 2)": the two planted tokens unrevoked), on a
tree whose PR run had passed.

## Cause

`Dispatcher::revoke_finished_jobs` (`crates/autobahn-client/src/dispatch.rs`)
took each control directory's `supervisor.lock` once with `lock_ctl` and
skipped the job when it was held. The same `service::pass`
(`crates/autobahn-client/src/service.rs`) takes and drops that lock a few
milliseconds earlier: `resume_pending_attempts` calls
`done_pending_attempt_dirs`, which locks every job, and the service mode's
`recover_dead_jobs_with_tokens` locks every job too. A `flock` lock belongs to
the open file description, so a child that another test thread forks while
the pass holds the lock keeps a copy until its exec closes the `O_CLOEXEC`
descriptor (the AB-96 mechanism,
`2026-12-07-resume-lock-forked-child.md`).

The failing interleaving: the pass's earlier step takes the job's lock;
another test thread forks (a supervisor, worker or `git` spawn); the pass
drops its descriptor; `revoke_finished_jobs` finds the lock held by the
child, which has not yet exec'd, and skips the job. The service and
client-start arms run one pass, so the files and tokens stay and the final
`assert_revoked` times out after 15 s. The running-client arm passes every
100 ms and is not affected.

## Measurements

On a 32-CPU Linux host shared with other jobs, load average 37 to 106.

- Unfixed code with a probe line on each Busy skip in
  `revoke_finished_jobs`: 9 full runs of the `supervisor` test binary, the
  test passed in all 9. One run (run 5) logged one Busy skip of a job with
  token files, in a test that did not fail. Runs 4, 5 and 8 failed only
  `a_process_that_exits_after_the_last_scan_is_not_reported_left_running`
  (and in run 4 `a_process_that_survives_the_kill_is_reported_left_running`),
  the AB-195 family, see Ruled out. The natural rate is too low for a
  20-run sweep to serve as a control, so the control is the injected fault
  below.
- Injected fault (positive control): the test now has a child forked with
  the job's lock (`held_by_a_forked_child`, from AB-96, holding 400 ms)
  across each one-shot pass. On the unfixed code it failed at once with the
  release run's signature, roles.rs:143, "files left: true, tokens (4, 2)",
  and the probe logged the Busy skip. With the fix's retry disabled and only
  the client-start arm run, it failed the same way, so both one-shot arms
  bite.
- With the fix, the test alone: 3 of 3 passed (about 5.4 s each).
- With the fix (9a0cd0b), 20 full runs of the `supervisor` test binary,
  load average 12 to 42: the test passed in 20 of 20. Fourteen runs passed
  whole. Five (runs 2, 7, 15, 18, 19) failed only
  `a_process_that_exits_after_the_last_scan_is_not_reported_left_running`
  ("round N: left reported [pid]", supervisor.rs:2859), and run 14 failed
  only `release_resumption_uses_a_token_rotated_after_start`
  (supervisor.rs:4847 in `keep_a_release`: the job's error was an HTTP 401
  from `get_task` where "unreachable for" was expected). Neither test
  dispatches a role job or calls `revoke_finished_jobs`, and the second
  failed in its setup, before any resume; see Left to do. The injected fault, which
  bit on the unfixed code, ran in every one of the 20 runs.

## What shipped

- `revoke_finished_jobs` retries the held lock of a job whose `state.json`
  reads `done`, every 50 ms for up to `RESUME_LOCK_WAIT` (1 s) after the
  first round that found one, with the existing `LockRetry`. A held lock of a
  job that is not done is skipped at once, as before: its owner revokes.
- The test forks a child holding the job's lock across the service and
  client-start passes, and no longer has 77dc2f6's `wait_lock_free`.
- `docs/design.md` (the revocation paragraph of the role tokens section) and
  `CHANGELOG.md` Unreleased, Fixed.

## Decisions

- Fix the consumer in `src/`, not the test: a real client start or service
  pass can collide the same way with a child the client forks (a dispatch
  spawning a supervisor), and the tokens then stay valid until the next pass
  or their lease. The retry is the shape AB-96 chose for the resumes.
- Retry only done jobs, so a pass with live role jobs (whose supervisors
  hold their locks for the job's life) does not wait 1 s.

## Ruled out

- The owner still holding `supervisor.lock` when the test plants the tokens
  (the rejected 77dc2f6): the owner drops the lock before its post-main
  revocation removes the files, so the lock is free before the first
  `assert_revoked` passes; a probe found it held in 0 of 90 arms (from the
  rejected attempt's handoff; the probe is not in the tree). Reopen with a
  reproduction showing it held there.
- The pass's revocation call running out of its 10 s budget
  (`REVOKE_BUDGET`, `crates/autobahn-client/src/roles.rs`): the injected
  fault reproduces the exact failure with the server answering, and the
  probe shows the Busy skip. Not excluded for the release run itself, whose
  service log was not examined; reopen if a failure recurs with the fix and
  its log has "its tokens are not revoked yet".
- The AB-195 process-scan flake as the same mechanism: it is a
  `sweep_job_processes` start-time race
  (`2026-12-14-job-end-sweep-left-race.md`), not a lock. It failed in 3 of
  the 9 control runs here; that is outside this task.

## Left to do

- `a_process_that_exits_after_the_last_scan_is_not_reported_left_running`
  failed in 5 of the 20 runs above (and 3 of 9 control runs, once with
  `a_process_that_survives_the_kill_is_reported_left_running`), so the
  `supervisor` binary does not pass 20 runs in a row on this host. A separate
  task. It passed 12 of 12 runs alone, and 6 of 6 full runs with a probe that
  printed the reported pid's `/proc/<pid>/stat` (not kept). A lead, not
  checked: a sleeper that exits by itself stays a zombie until the test reaps
  it after the sweep (the test binary is a subreaper,
  `group_has_live_member` in `crates/autobahn-client/src/procs.rs`). A zombie
  keeps its start time, so the AB-195 re-read in `sweep_job_processes` still
  counts it, and `signal_process` sends it nothing because its `cwd` cannot
  be read. That would not explain why it fails only in the full suite.
- `release_resumption_uses_a_token_rotated_after_start` failed once (run
  14) with an HTTP 401 where it expected "unreachable for"; not looked into.

## How to verify

```sh
cargo test --locked -p autobahn-client --test supervisor -- --exact \
  roles::token_files_left_on_a_done_job_are_revoked_by_a_later_pass
for i in $(seq 20); do
  cargo test --locked -q -p autobahn-client --test supervisor 2>&1 | grep 'test result'
done
```

Mutation: in `revoke_finished_jobs`, make the `CtlLock::Busy` guard `false`;
the test fails at roles.rs:143 with "files left: true, tokens (4, 2)".
