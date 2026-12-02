---
status: shipped
opened: 2026-12-01
updated: 2026-12-02
task: AB-48
branch: task/ab-48
prs: []
---
# Job supervisors: jobs that outlive the MCP process

Status: shipped. Stage 1 is implemented on `task/ab-48` (`supervisor.rs`,
`jobfiles.rs`, `procs.rs` in `crates/autobahn-client/src`). The design's
"Deviations in the implementation" lists where the code differs from the
text. Stage 2 is AB-52.

## Goal

Dispatched workers run as children of the `autobahn-client` MCP process, and
no other session can see, wait on or cancel a job (`docs/design.md`, "Job
supervisors", "Current behaviour"). When the client exits normally, only each
worker's pid is killed and the rest of its process group keeps running; when
the client is killed with SIGKILL, every worker and its group keep running
(read from the code, not observed; design.md, "Current behaviour"). In
neither case does anything finish the job or renew its lease, so the lease
expires and the task returns to `ready`. A client upgrade has no effect on
running jobs until the client restarts, which is one of the two exits above.

The owner chose a detached supervisor process per job, in two stages: stage 1
(AB-48) adds the supervisors, the state files, cancel, the queue and a
recovery that kills and releases; stage 2 (AB-52) adds recovery that finishes
jobs and watches live workers.

## Decisions

The design is `docs/design.md`, section "Job supervisors". Each decision is
marked "Decided" there; the owner's answers are marked "Decided (2026-12-01)".
The main ones:

- The supervisor is detached by a double fork and `setsid`, because the
  harness's handling of an MCP server's descendants is unknown (Overview).
- Liveness is a `flock` on `supervisor.lock`, not a pid (subsection 2).
- Recovery kills a dead owner's processes and a dead worker's leftover group
  only when a process carries the job's `AUTOBAHN_SUPERVISOR` or
  `AUTOBAHN_WORKER` value, compared as a whole environment entry (subsections
  2 and 3).
- Signals act only at named points: the stop path replaces the queue, start
  or worker stage's future, and after the worker's loop a signal only
  records `stopped_by` (subsection 3).
- Recovery uploads the failed attempt after a failed `finish` and fallback
  release, and removes the worktree of a recovered job whose work was pushed
  (second-round owner answers 2 and 3, subsection 2).
- A recovered job whose `finish` failed keeps the result rule's `end`
  (`failed` after a worker that succeeded, otherwise
  `finish_input.worker_end`) and `finish`'s error, not `supervisor_lost`
  (third-round owner answer, subsection 2, "The result").
- After a fallback release that was refused or got no response, the live
  supervisor runs the lease check. It retries the release once when the
  release got no response and the check passes. It writes a handoff with
  `write_handoff` when the check reports that only the lease expired, or
  when the check passes after a refusal and the push was made. The handoff
  carries the pushed commit when `finish`'s push succeeded ("After the
  worker", step 3). A push error is followed by an `ls-remote`, retried
  with the upload retry delays, so a push that reached the remote counts
  as made; its result is recorded as `push_check`.
- Every handoff the job writes without a pushed commit of its own (the
  stop path, recovery, and the fallback when the push was not made) has
  `code` set to `base_code`, the `CodeRef` the job started from, recorded
  in `spec.json`. `dispatch` takes the next job's base and push branch from
  the latest handoff's `code` alone (`dispatch.rs:477-510`), so without it
  the next job starts from the default branch and its push to the task
  branch is rejected. Today's "could not be pushed" fallback has the same
  problem (`dispatch.rs:888-905`); this fixes it for jobs that started
  from a handoff with `code` (subsection 1, "A handoff without the job's
  commit"). The stop path outside the worker stage writes no handoff, so
  the latest handoff stays as it was.
- Step 3 records `finish_returned` and `job.code` in a write before the
  fallback release, and `released` and `handoff_written` in a write after
  it. A supervisor that dies after its `write_handoff` then leaves
  `finish_returned` true, and recovery's branch for it skips a second
  handoff by the history test.

## Ruled out

Recorded in `docs/design.md` next to each decision. Two that a later reader
might retry:

- A blocking read in the worker's own `pre_exec` as the start gate: it blocks
  `Command::spawn` until `exec` ("The start gate"). Reopen if the gate moves
  out of `spawn`.
- On macOS, `kern.boottime` as a reboot test before a group kill: it is a
  wall-clock time and moves with a clock step, and the environment filter
  already excludes unrelated processes (subsection 2, step 1). Reopen if the
  filter is dropped.

## Review findings

Each draft had a design review. The leading findings of each, one line each
(the full lists are in the commits that answer them):

- 36c4aaf: recovery could not release a task whose supervisor died before
  its first `state.json` write; the group kill could hit an unrelated group
  after pid reuse; `dup2(k, k)` kept `FD_CLOEXEC` and dropped a lock at exec.
- eb21201: the lease check trusted a recorded `lease_expires_at` that
  `log_progress` by a non-holder overwrites; a finder with another actor's
  token would push and upload under that actor.
- 7a3f25b: the server's lease sweeper made every late recovery lose the
  lease; the start gate turned an unexecutable program into a successful
  dispatch.
- f6de245: an expired but unswept lease still showed the job's holder, so
  ownership moved to the task history; recovery never advanced its own
  phase.
- 108bb8f: the owner-group kill could kill a group that outlived its leader;
  the SIGTERM path ran in `finishing` and `uploading`.
- b68b511: a signal between the worker's loop and the `finishing` write took
  the stop path; recovery killed a worker's group only if the worker's pid
  was alive.
- ae44da7: the live supervisor's `write_handoff` after a refused fallback
  release could record a handoff without the pushed commit, or overwrite the
  correct one after a lost release response.
- e5e8fc2: a handoff without `code` (stop path, recovery, push not made)
  sent the next job to the default branch, where its push was rejected;
  recovery's duplicate-handoff skip was in the `finish_returned` true
  branch, which a supervisor dying before its step-3 write never reached.
- c1251e0 (approved by the owner on 2026-12-02 with eight non-blocking
  items): a refused fallback release after a push left the pushed commit
  out of every handoff; a failed `ls-remote` after a push that landed made
  every later job fail; the stop path outside the worker stage replaced
  the latest handoff; recovery's `ls-remote` rule had no test (row 61).

## Implementation and verification

The owner approved the design at c1251e0 on 2026-12-02. A headless worker
implemented it (b4a83de, 8d14496, 0b39d71, fbd1693, 485ab19, f69f7b7) and
timed out without a handoff; its attempt was reviewed and rejected. An
interactive session then:

- read the code against the design subsection by subsection and fixed what
  differed (ffecc5c): the slot check recovered a job in an unknown phase and
  recovered from a state copy read before it took the job's lock; recovery
  skipped the dead owner's group kill when `owner.start` was null; the
  status pipe's receiver was lost when a signal dropped the worker stage; a
  release the lease check stopped was not named in `job.error`; the
  failed-start cleanup could delete a branch the job never created;
- fixed two test races in `tests/dispatch.rs` that failed 3 of 13 full
  runs: the in-memory database was lost when a supervisor exited with a
  request in flight ("no such table: tasks"), and `resume_pending_attempts`
  ran while the finished supervisor still held its lock. 14 of 14 runs
  passed after;
- made rows 10, 19, 24 and part of 36 able to fail (8506547): row 19 and
  row 36's second group started the sleeper with `exec VAR=value cmd`,
  which `sh` runs as a program named `VAR=value`, so the process exited at
  once and row 19 passed with the owner kill removed.

Two more test races appeared in repeated runs of `tests/supervisor.rs`
under load (other builds on the machine): row 18 set a 1 s dispatch wait,
and when it expired before the supervisor reached `after_running`, the
cancel request made the job end `canceled`; row 29 allowed 3 s for
`started`. Row 18 now uses the normal wait; row 29 waits 30 s. (A check
that `dispatch` returned B's job as `running` was tried and is wrong: every
job of a worker with `max_jobs` passes through `queued`, so `dispatch` can
return `queued` with a slot free.) Both still go red under their
mutations.

Gates: `cargo fmt --all -- --check`, `cargo clippy --workspace
--all-targets -- -D warnings`, `cargo test --workspace --all-targets`.

### Per-row mutation results

Each row's mutation from the design's table was applied once to a copy of
the branch, the row's test run, and the copy restored. Rows 1-61, macOS
27.2. "Red" means the test failed; the failing assertion is the one the
design names unless noted.

| Rows | Result |
|---|---|
| 1-4, 6, 7, 9, 11-17, 20-22, 25-32 (29 rechecked after its fix), 34-39, 41-43, 45, 48, 49, 50a, 50b, 51-54, 57-61 | red |
| 5 | red (both `tests/dispatch.rs` failed-spawn tests) |
| 10 | red after 8506547 (before it, the mutated test waited forever) |
| 18 | red on `started` (before the row 18 change above, on `end`) |
| 19 | red after 8506547 (before it, green: the sleeper never ran) |
| 23 | green: the mutation has no effect. The side push names a commit id, and `git push --set-upstream` sets no upstream for a commit id (`git.rs`, `push`). With `HEAD` pushed and `set_upstream = true`, the test goes red on `branch.<b>.merge`. |
| 24 | red after 8506547, on the attempt check (a queued job has no push target, so the `side_branch` check cannot see the mutation) |
| 33 | red with both `AUTOBAHN_WORKER` checks removed (`mcp.rs` and `Dispatcher::may_find`); either alone keeps the test green |
| 40 | not run: Linux only |
| 8, 44, 46, 47, 50c, 55, 56 | red; an assertion before the one the design names fires first, on the same cause |

Tests added beyond the table: `cancel_job` from a second MCP client process
(the acceptance criterion names a process; row 7 uses two `Dispatcher`s in
one process), red with the worker loop's cancel check removed; and
`the_slot_check_does_not_recover_an_unknown_phase`, red with that check
removed.

Merging main after AB-45 (`test-support/hygiene.rs`) and AB-66 (project
rename) needed three changes:

- `tests/supervisor.rs` includes the hygiene module. Its sleeper is the
  test binary run again, and hygiene's start-up scrub removed
  `AUTOBAHN_TEST_SLEEP`, so the sleeper exited at once: rows 36 and 39
  failed, and each killed sleeper left its own sandbox in the parent's
  temp dir. The sleeper now sets `HYGIENE_SKIP`, which makes hygiene's
  `init` return before the scrub, the sandbox and the exit check.
- The test helper `alive` returns false for a zombie, as in
  `tests/dispatch.rs`. `gone` already did; before, `assert!(alive(pid))`
  passed on a zombie, which under hygiene's Linux subreaper is what a dead
  grandchild becomes. Row 41's `ppid` comparison is skipped on Linux,
  where the subreaper makes the test process the orphaned supervisor's
  parent; row 2 catches the same mutation there.
- `dispatch` resolves the typed task ref to the server's current ref before
  taking the task lock, so a former project key and the current one take
  the same lock (test `two_spellings_of_a_task_take_the_same_task_lock`).
  AB-66's in-session running-job check is not kept; the task lock covers it
  across processes.

The merge is 54decc4; the test fixes are 8cad695 and the commit after it.

The second merge of main (986ac7b) brought AB-50: a claim moves a task in
`review` to `in_progress`, and the sweeper returns an expired lease claimed
from `review` to `review`, leaving `blocked` as it is. Recovery of a job
whose worker had started, and the signal stop path, released into `ready`
whatever the prior state. Both now release into `review` or `blocked` when
the task was dispatched from that state and into `ready` otherwise
(`lost_state` in `supervisor.rs`), so the task ends where the sweeper
would have put it, and a SIGTERM and a crash end in the same state. Tests
`recovery_releases_into_review_or_blocked_when_dispatched_from_it` (also
`backlog` to `ready`; red when `lost_state` always returns `ready`, and
red when it keeps `backlog`) and
`a_sigterm_releases_into_review_when_dispatched_from_it` (red when the
stop path releases to `ready`). A job that ran to the end, a canceled one
included, keeps the rule `finish` had before AB-48: `review` after exit 0,
else `ready`. Recovery after a failed `finish` that did not release the
task releases to `ready`, as the live fallback release does.
`HYGIENE_SKIP`'s scope has a test in `tests/leftovers.rs`
(`hygiene_skip_is_honoured_only_in_a_sandbox_tmp`, red without the sandbox
check and red without the scrub).
`dispatch`'s step 3 also resolves the recorded ref of a job on a task
number it is dispatching, so a job started before a rename is found
(test `a_job_under_a_former_key_is_found_by_the_task_scan`, red with the
string-compare scan).

## Left to do

- A supervisor stopped by a signal before its worker ran (queued,
  starting, or a worker stage whose exec failed) writes phase `stopping`.
  If it dies before its release, recovery treats it like a job whose
  worker ran: `lost_state`, and a recovery handoff that says a worker ran
  and names a worktree that may not exist. Recovery from `queued` would
  release into the prior state with no handoff. The same happened before
  the AB-50 merge, when recovery released this case to `ready`. Reopen
  with AB-52, which rewrites recovery.
- Stage 2 (AB-52).
- A job started before a project rename is found by `dispatch`'s step 3,
  which resolves its recorded ref with `get_task`
  (`unfinished_on_resolved_task`). If that call fails the job is not
  counted, and only step 4's lease check can refuse. A rename-stable task
  id from the server would remove the call (`Task.id` is not serialised,
  `model.rs`). Reopen if a rename happens while a job's server is
  unreachable.
- Not changed from main and listed in the design's Deviations: `Tracker`
  resends a tool call once after a transport error, and tool calls have no
  timeout.
- Not done: a recovery reports some no-token and task-lock cases with a
  less specific reason than the design's wording (for example "found no
  claim by the job" when no claim was looked for).
