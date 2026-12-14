---
status: shipped
opened: 2026-12-13
updated: 2026-12-14
task: AB-52
branch: task/ab-52
prs: []
---
# Recovery finishes a dead supervisor's job (job supervisors, stage 2)

Status: open. The design is written in `docs/design.md`, "Stage 2: recovery
that finishes jobs (AB-52)" (531c7e8, 847b6d1), revised for design review
round 1 (1e5765e) and round 2 (1f3f4c1). Round 3 (attempt 01a270c0) found
it ready, and the owner agreed it on 2026-12-13, choosing option (a) of
every S14 question. It is implemented on `task/ab-52`, with every S13 row
as a test; the findings of implementation review rounds 1 and 2 are fixed
(S42 to S50 added); it has not been merged.

## Goal

Stage 1 (`2026-12-01-job-supervisors.md`) recovers a job whose supervisor
died by killing what is left and releasing the task with no push
(`docs/design.md`, "Job supervisors", subsection 2). On 2026-12-13 a reboot
of the owner's Mac killed every supervisor. Four jobs in phase `finishing`
had a finished worker whose work stayed in the kept worktree while the task
went back to `ready` (named in the AB-52 task body). Stage 2 makes recovery
watch a live worker, run `finish`, push, release and upload.

## Decisions

- Owner decisions of 2026-12-01 carried from AB-48, listed in the design's
  stage-2 subsection.
- Lease ownership is decided from `get_task`'s history (design S1), because
  `lease_holder` ignores expiry (`TASK_SELECT`,
  `crates/autobahn-server/src/service/tasks.rs:13-24`) and body edits record
  `task_updated` without a state (`tasks.rs:465-471`).
- Every release by a job carries the note `autobahn job <id>`, so a later
  owner recognises its own release in the history (S1, S8).
- Recovery's deadlines use `CLOCK_UPTIME_RAW` / `CLOCK_MONOTONIC` values
  recorded in `state.json` (S6), so time asleep does not count, as for the
  live supervisor.
- An owner whose retry budget runs out before a push or release exits at
  its resume point and sets no `lease_lost`, so the next recovery retries
  (S2 step 5). The 847b6d1 draft treated it as a lost lease, which after a
  reboot with the server down sends every job's work to its side branch.
  Owner's choice: S14 question 6.

## Design review round 1 (1e5765e)

Findings that changed the design:

- A side handoff could be written twice: it follows a `Touched` event, so
  the next recovery classified `Touched` again. S3 step 2 now skips it when
  one of the job's handoffs (tagged with `agent.session_id` = job id) is
  after the event in `lease_lost`; S8's claim that `OwnHandoff` caught it
  was false. Row S17 corrected.
- A stage-1 release has no job note, so it classified as `Touched` and a
  side handoff was written over the real one. `own_release`
  (`supervisor.rs:680-701`) stays as the fallback for releases with no
  note; S11 agrees with S3. Row S33.
- An unreachable server was both a lost lease and a pending release; now
  S2 step 5 (above). Row S28 rewritten.
- A side handoff could extend another session's lease of the same actor
  (`handoffs.rs:254-264`); S3 step 2 skips it after such a claim. Rows S14
  and S32.
- `claim_task` and `release_task` are `UnsentOnly`
  (`tracker.rs:217-226`); S2 restarts from step 1 instead of retrying them.
- The `Released` path sets `job.code` from the handoff.
- S5 step 2 writes `kill_reason = canceled` before killing on a `cancel`
  file. Row S34.
- `CONFIG_LOCK_WAIT` is raised from 5 s to 30 s for concurrent recoveries
  (S10).

Findings that corrected text or tests only:

- Row S16 used `after_released`, which fires after the step-3 save
  (`supervisor.rs:3812`); it now uses a new `after_release_call`.
- Row S29's offset was below the 55 minutes a 60-minute claim needs; now
  56 minutes, and the skew paragraph is corrected.
- Row S9 uses a new `after_first_signal`; stage 1's `after_kill`
  (`supervisor.rs:4019`) keeps its meaning.
- Row S26 compares with the time `go` was created; the handoff file is gone.
- S12 uses the review's own numbering (review 01a23381) and maps findings
  3, 4, 9 and 13 to where stage 1 fixed them.
- S10's claim about `--set-upstream`: no job push sets it (`set_upstream:
  false` at every `PushTarget`); measured with git 2.54.0 that `git push
  --set-upstream` and `git branch -D` exit 0 with `.git/config.lock` held.
- S14 restated with options and recommendations; question 2 marked as an
  amendment of a carried decision; questions 6 (unreachable server) and 7
  (recovery from `stopping` uses the side branch) added.

## Design review round 2 (1f3f4c1)

The same reviewer found the round-1 fixes hold. Findings that changed the
design:

- S7 decided `succeeded` from the handoff file, recorded only
  `worker_end = unknown`, and removed the file; S9 derived `succeeded` from
  `worker_end`, so a recovery resumed from `finishing` sent a usable
  handoff to `ready`. S7 now records `finish_input.succeeded`, and S9 uses
  it when `finish_input.recovered` is true. Row S35.
- A stage-1 client drops unknown fields when it rewrites `state.json`
  (`State` has no catch-all field, `jobfiles.rs:145-`), and its finder
  writes the file in `start_recovery` (`supervisor.rs:574-578`) and then
  recovers with its own executable. Stage 2 writes `schema = 2`, which
  stage 1 refuses to recover, cancel or sweep (S11 lists the paths). A
  stage-2 finder upgrades a schema-1 job and sets `stage1_owned`, which
  replaces round 1's `stage` field. Rows S36, S37; stage-1 row 35 moves its
  newer-schema fixture to 3.
- The `own_release` fallback applies only to `stage1_owned` jobs: for a
  schema-2 job a release with no note is another session's. The fallback
  keeps `own_release`'s event filter, which ignores body edits, because the
  release it finds already put the work on the task branch. Row S38.
- S2 step 5 (exit at the resume point on server silence) applies only
  before a push, a release or S3 step 2's calls; a renewal with no response
  logs a warning and the watch goes on, as stage 1's `Renewer` does
  (`supervisor.rs:1576-1580`). Row S39.
- S3 step 2 with no response exits at the resume point; the next
  recovery's existing test for one of the job's handoffs stops a second
  side handoff. Row S40.
- Only the first watch of a job adds an idle period
  (`watch_started_mono_ms`), so S14 question 5's "at most one more idle
  period" holds when a recovery dies. Row S41.

Findings that corrected text only:

- S14 questions 3(a) and 7(a) are marked as amending the carried
  decisions ("writes a handoff that names it"; "a usable handoff sends the
  task to `review`").
- S11's "a stage-1 client ignores the new fields" holds for reading only;
  stage 1's "Stage 2 adds fields within schema 1" sentence now points to
  S11.

## Owner's agreement and design review round 3

Round 3 (attempt 01a270c0) found the design ready with three points, fixed
in the design before implementation:

- The recovery process itself upgrades a schema-1 state file to 2 and sets
  `stage1_owned` (S11). A stage-1 MCP process started before an upgrade
  writes schema 1 and starts recovery with `current_exe()`, which then
  points at the stage-2 binary, so an upgrade only in the finder misses it.
- S3 step 2's third test (another session of the worker's actor) also
  counts any release that is not the job's own, and any handoff by
  `worker_actor` not tagged with the job's `session_id`, after `C0`. Row
  S38 also checks that the newest handoff is `H`.
- Row S41's margins widened to idle 10 s, SIGKILL at 5 s, check at about
  13 s; a 2 s margin flakes on a loaded machine
  (`2026-12-13-chatty-worker-idle-flake.md`).

The owner chose option (a) of every S14 question on 2026-12-13; the design
records each.

## Implementation

Commits 747585f (code), then tests 9b1fd17, ffd779b, fc0d315 and ce6eb89
and later ones on `task/ab-52`.

- S1 and S2 are in `crates/autobahn-client/src/lease.rs` (`classify`,
  `side_handoff_skip`, `Secure::run`), so `supervisor.rs` calls them before
  every push and release and from the `Renewer` (S4).
- `dispatch::finish` now only commits and pushes; the release is
  `dispatch::release_after_finish`, called by the supervisor after S2.
  Recovery from `finishing` calls the same `finish_job` as the live
  supervisor.
- The watch is `procs::ExitWatch` (kqueue `EVFILT_PROC`/`NOTE_EXIT`, or
  `pidfd_open` and `poll`), opened before the start time is compared, so a
  reused pid is seen as exited.
- Found while implementing, beyond the design:
  - `extend_job` refused a job in `recovering`, though S6 reads extension
    requests; it now accepts a job recovering from `running` (row S7 found
    it).
  - When recovery builds the handoff body for `finish`, it puts the
    stopped-after-result and after-worker-limit notes first, as the live
    supervisor does; the AB-110 and AB-126 tests found it.
  - Stage-1 rows 50, 51 and 57 change expectation as well as the rows the
    design listed; the design's S13 paragraph now names them.
  - Stage 2 writes no `release.pending.json`, so the tests of
    `complete_pending_release` use a debug-only hook,
    `stage1_keep_release`, that writes the file a stage-1 owner left.
- A first mutation script ran `cargo test -- --exact` with partial test
  names; a filter that matched nothing counted as red. Every mutation was
  run again with a script that requires a test to run and fail.
  The re-run found five mutations that survived (S14, S16, S20, S22,
  S27). S14, S20 and S22 got assertions on what the mutation changes (the
  task branch stays put; the scan finishes jobs without a `wait_job`; no
  attempt is built for a queued job). S16 and S27 got mutations that
  reach the code the row describes: `is_own_release` returns false, and
  `side_path` pushes to the task branch. All 40 runnable mutations then
  turned their test red. S21 is a Linux-only unit test and was not run on
  this Mac. Its mutation, dropping the `boot_id` comparison in
  `ExitWatch::open`, cannot turn it red: `StartTime` equality already
  includes `boot_id`.
- Manual check from the S13 "Not tested" list: the 0.1.25 binary's
  `job_status`, on a schema-2 job left in `running` with its supervisor and
  worker dead, listed the job with the warning "state.json has schema 2,
  newer than this client's 1 ... not recovered or canceled by this client",
  and the job's `supervisors/<id>/` directory was unchanged afterwards.

## Implementation review round 1

A fresh review of e42fcdb confirmed most of the design and found ten points;
the fixes are in 183ebcb and ad9a545, after merging origin/main (caa815c,
which brings AB-80's `[sweep] keep`; recovery reads `spec.sweep` from
`spec.json`, so its job-end sweep keeps the listed daemons).

- A `whoami` with no response at recovery start, for a job resumed from
  `running`, was treated as a missing token, so the job ended `done` with
  nothing pushed or released (the reviewer's probe test). Recovery now keeps
  the token, watches the worker, writes `finish_input` and asks again; with
  no response it exits at `recovering_from = finishing` (S42).
- An `ExitWatch::open` error (EMFILE, or EPERM/ENOSYS from `pidfd_open`
  under seccomp) killed a worker whose identity matched. Recovery now polls
  the worker's start time every 1 s instead (S43, hook `watch_open_fails`).
- `stop()` and recovery from `stopping` ended the job `done` when the
  release or the side-branch handoff got no response. `release_checked_r`
  now tells no response apart from a refusal, and both exit at `stopping`
  after the side-branch push (S44, S45). Recovery's releases from `queued`,
  `starting` and `stopping` without a worker follow the same rule.
- The watch's renewal task is aborted when a signal drops the watch.
- A signal during the watch writes `kill_reason = terminated` before the
  kill (asserted in S24).
- Row 43's leftover kill is named in a job warning again, from
  `KillReport.killed`; row 57 asserts its single failed attempt again.
- S21's mutation is now "`StartTime` equality ignores `boot_id`", and the
  test asserts the inequality directly. It is Linux-only; not run on this
  Mac. The Linux target builds with `cargo zigbuild` and passes clippy.

Mutations, each with a script that requires exactly one test to run and
fail: S42 (whoami no response sets `no_token`), S43 (an open error returns
as if the worker exited), S44 and S45 (a release with no response treated as
refused), S24 (no `kill_reason` before the kill), row 43 (no leftover-kill
warning). All six turned their test red.

## Implementation review round 2

Round 2 (attempt 01a271b2) reviewed b655d52 and confirmed the round-1
fixes. Its findings, fixed in 6803f5d, d645faa and 37085f4:

- Blocking, confirmed by probe: `kill_reason = terminated` was not honoured.
  A recovery that got a signal while it watched wrote the reason and killed
  the group, then could die before the stop path wrote `stopping`. The next
  recovery resumed from `running`, found the worker gone with its handoff
  file, and `record_finish_input` set `succeeded = true`, so the task went
  to `review`. Fixed two ways. `recover_main` now resumes `running` with
  `kill_reason = terminated` as `stopping`, so the side-branch push, the
  release into `lost_state` and the handoff naming the branch happen as for
  a stopped worker. `record_finish_input` sets `succeeded` only with no
  kill reason, and both it and `recovered_end` map `terminated` to
  `End::Terminated`. A recovery that ends from `stopping` now takes its end
  from `kill_reason` (`recovered_end`), so this case ends `terminated`;
  S23 and S44 still end `supervisor_lost`. Row S46.
- The `Dispatching` arm and the `Finishing` arm with `finish_returned` true
  called `release_checked`, which reports no response as a refusal, and went
  on to `done`. Both now use `release_checked_r` and exit at their resume
  point. Rows S47 and S50, each with a new pause point after whoami
  (`recovery_before_finish_release`, `recovery_before_dispatching_release`);
  without the pause, whoami got no response first and the test passed with
  the mutation in place.
- `same_process` counted an unreadable start time as the worker. It now
  treats `kill(pid, 0) == EPERM` as another user's process (`pid_not_ours`
  in `procs.rs`). Row S49 tests `pid_not_ours` only; the `same_process`
  branch needs `proc_pidinfo` to fail with `EPERM`, which no test arranges.
- Recovery's watch now runs the AB-80 engine check every
  `ENGINE_CHECK_EVERY`, as the supervisor's loop does. Row S48.

Mutations, each run with a script that applies one edit, runs the one
test, and reverts: S46 (resume from `running` whatever `kill_reason`
says), S47 and S50 (no response treated as refused), S48 (no engine check
in the watch), S49 (`pid_not_ours` returns false). All five turned their
test red. The `succeeded = reason.is_none() && usable` change has no
mutation that a test can see: with the resume as `stopping`, no path calls
`record_finish_input` with a reason other than `timed_out` or `canceled`.

## Flaky recovery tests (2026-12-14)

PR #150's rack-ci test run failed
`sigterm_to_a_recovery_outside_the_watch_is_recorded`: the wait for
`pause.paused` ran out after 30 s. The same test failed once locally under
load. Running the supervisor suite at `--test-threads=64` with 8 CPU hogs
failed 4 of 14 runs. Two other tests from this branch failed the same way:
`no_response_to_the_release_from_dispatching_is_retried` and
`no_response_during_recovery_from_stopping_is_retried`. In every failure,
state.json showed that no recovery had started (`recovering_from` null).

The cause is in the tests. Each called the finder (`Dispatcher::job`)
once and then waited for the pause. The finder takes `supervisor.lock`
with a non-blocking `flock` (`Dispatcher::observe`) and starts nothing if
the lock is held at that moment. The SIGTERM test had a known holder:
`exit_point` creates `hook-exited-<point>` before it SIGKILLs the
supervisor, so the test's finder could run while the supervisor was still
alive. A 500 ms sleep before the kill made that test fail 3 of 3 runs.
For the other two tests I did not identify the holder. The owner was
recorded as `dispatch` (the test process itself), so the lock was held
only for a short time. A client's next `job_status` or `wait` call would
find the job again, so the product's behaviour is unchanged.

Fix (883cf70, 9160728): `find_until_paused` calls the finder until the
pause file appears. Seven tests use it. It also prints the job's phase,
owner, warnings and the end of supervisor.log when the file does not
appear. With the probe in place, the SIGTERM test passed 3 of 3. Under the
same load the suite passed 10 of 10 runs (179/179 each), and the SIGTERM
test alone passed 20 of 20 in a loop with 32 CPU hogs.

## Ruled out

- The f6de245 draft's re-claim condition "no `lease_holder`, newest handoff
  is `start_handoff`": it refuses the job's own expired, unswept lease and
  allows a re-claim after a body edit (review attempt
  01a23377-8ece-75f3-9f52-c61be097753c, findings 1 and 2). Reopen if the
  server's history stops recording `task_updated` for edits.
- Inferring a kill reason from an existing `cancel` file or a passed
  deadline (draft open question 3): it labels a worker that exited on its
  own. Reopen if `kill_reason` cannot be written before the signal.
- Treating a spent retry budget as a lost lease (847b6d1's S2 step 4): the
  server being down is not evidence that anyone else took the task. Reopen
  if the owner picks option (b) of S14 question 6.
- Keeping `schema = 1` and adding stage-2 fields within it (round 1): a
  stage-1 finder rewrites the file without them and recovers the job as
  stage 1. Reopen if `State` gains a catch-all field that every client
  version in use preserves.

## Left to do

Nothing for stage 2. Implementation review round 3 (attempt 01a2755c, head
5d290cb) accepted it: the round-2 findings are closed and rows S46-S50 each
go red under their mutation. AB-51 (a long-running local runner) is to be
rescoped against what stage 2 now covers.
