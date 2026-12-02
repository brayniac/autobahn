---
status: open
opened: 2026-12-01
updated: 2026-12-01
task: AB-48
branch: task/ab-48
prs: []
---
# Job supervisors: jobs that outlive the MCP process

Status: open. Outcome open: the stage-1 design is written and under review;
nothing is implemented.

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

## Left to do

- Owner review of the design. No question for the owner is open; "Open
  questions" in the section lists what was not measured.
- The implementation, its tests (subsection 8, rows 1-61), and the docs
  listed under "Docs to change with the implementation".
