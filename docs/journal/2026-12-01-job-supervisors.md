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

Dispatched workers run as children of the `autobahn-client` MCP process, so a
`/mcp` reconnect, the end of a session or a client upgrade kills every running
job, and no other session can see, wait on or cancel a job (`docs/design.md`,
"Job supervisors", "Current behaviour"). The owner chose a detached supervisor
process per job, in two stages: stage 1 (AB-48) adds the supervisors, the
state files, cancel, the queue and a recovery that kills and releases; stage 2
(AB-52) adds recovery that finishes jobs and watches live workers.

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

Design reviews of 108bb8f and b68b511 returned "accept with fixes". The
fixes to b68b511's findings are in the commit that adds this entry; the
handoff of that attempt lists each finding and its fix.

## Left to do

- Owner review of the design and the remaining open question ("Open
  questions" in the section).
- The implementation, its tests (subsection 8, rows 1-50), and the docs
  listed under "Docs to change with the implementation".
