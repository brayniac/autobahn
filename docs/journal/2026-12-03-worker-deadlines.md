---
status: shipped
opened: 2026-12-03
updated: 2026-12-03
task: AB-65
branch: task/ab-65
prs: []
---
# Stop a dispatched worker when it is idle, not at a fixed time

Status: shipped on branch `task/ab-65`; the PR is not open yet.

## Goal

A dispatched worker was killed at a fixed time after its spawn,
`timeout_minutes` (default 60), with SIGKILL. On 2026-12-02 a Claude Code
worker waiting on a VM test run that passed was killed at 3600 s with
commits ready and no handoff written (AB-65, "Problem"). The owner's rule:
keep a long job running while it makes forward progress.

## What landed

- `idle_timeout_minutes` (default 20, 0 for none) and `max_minutes`
  (default 240, alias `timeout_minutes`) in `WorkerConfig`
  (`crates/autobahn-client/src/config.rs`). `spec.json` writes the cap as
  `timeout_minutes`, so older clients still parse it.
- `progress.rs`: `Deadline` (the earlier of last progress plus idle, or an
  extension, and the cap) and `Probe`, which every 10 s compares
  `worker.log`, the trajectory directory, `HEAD` and the handoff file, and
  checks `procs::child_outside_group`.
- `worker_stage` in `supervisor.rs`: resets its timer as the deadline
  moves, applies `extend.*` request files from the control directory,
  writes `deadline_ms`, `max_deadline_ms`, `last_progress_ms` and
  `last_progress` to `state.json`, and at the deadline sends SIGTERM, waits
  up to 60 s, then SIGKILL (`term_then_kill`).
- `Dispatcher::extend` and the `extend_job` MCP tool; `Job` carries the
  deadline fields, so `job_status` and `wait_job` show them.
- The worker prompt tells workers about the idle stop, SIGTERM, keeping the
  handoff current and `extend_job` (template version pinned again in
  `dispatch.rs`).
- Design: docs/design.md, "Worker deadlines".

## Decisions

- Long tool calls: a member of the worker's process group with a live
  child in another group counts as progress. Observed on this machine on
  2026-12-03 with `ps` on a dispatched Claude Code worker: the Bash tool's
  `bash -c` ran as a child of `claude` with its own pgid, and the three MCP
  servers were children in `claude`'s group. pi 1.5.0 spawns its bash tool
  with `detached` set on every platform but Windows
  (`dist/core/tools/bash.js:65`; in the `@earendil-works/pi-coding-agent`
  0.79.10 package installed on this machine it is line 41, checked in the
  lead review), so it has its own
  group too (found by the review). Codex is not checked; reopen if Codex
  workers are stopped while a tool call runs. A child that an MCP server
  starts in its own group also counts, and keeps the worker to its cap.
- An `extend_job` is not progress, so `last_progress_ms` shows the worker's
  real last activity.
- A worker's own client may extend only its own job.
- `cancel_job` during the SIGTERM grace period ends the job `canceled` at
  once; `term_then_kill` checks the cancel file every second (review
  finding).
- The write threshold for the deadline fields is 5 s, or half the check
  interval when shorter, so tests running at 200 ms checks see each move.

## Ruled out

- CPU time of the process group: the Claude Code tool calls are outside
  the group, and a wait on a remote run uses little CPU. Reopen if a
  per-tree CPU reading is needed for an agent whose tool calls stay in its
  group.
- "Any child process": Claude Code's MCP servers are always children.

## Verification

`cargo test --locked --workspace --all-targets`, `cargo fmt --all --
--check` and `cargo clippy --locked --workspace --all-targets -- -D
warnings` pass on macOS. Five tests in `tests/dispatch.rs`
(`a_worker_that_keeps_printing_runs_past_its_idle_timeout`,
`an_idle_worker_is_stopped_with_sigterm_and_its_work_committed`,
`a_busy_worker_is_stopped_at_its_cap`,
`extend_job_moves_the_deadline_up_to_the_cap`,
`a_running_tool_call_keeps_a_quiet_worker_alive`) were each seen failing
under a mutation: output not counted, tool call not counted, extensions
ignored, SIGKILL in place of SIGTERM, and `deadline_ms` written as the cap.
`cancel_during_the_sigterm_grace_takes_effect_at_once` fails when the grace
period ignores the cancel file. The six new deadline tests in
`tests/dispatch.rs`, and `a_job_past_its_timeout_is_killed_without_waiting`,
also pass with `/bin/dash` as `sh` on `PATH`; with the earlier `set -m` script
the tool-call test failed under dash, which is why it uses perl's `setpgrp`.

## Lead review

The worker's branch (547b2af) was reviewed against its handoff before
merging. Changes made in review:

- `AUTOBAHN_STATE_DIR` is now set in every dispatched worker's
  environment to the dispatching client's state directory
  (`dispatch.rs`, next to `AUTOBAHN_JOB_DIR`), so a worker's `extend_job`
  and `job_status` find its job when the lead uses a non-default state
  directory. `dispatch_runs_worker_and_records_handoff` asserts it.
- The own-job rule for `extend_job` is `mcp::extend_target`, with a unit
  test. It is a check in the worker's client only; a worker running as
  the same user can write a request file itself.
- `extend_job_moves_the_deadline_up_to_the_cap` now also asserts that an
  extension leaves `last_progress_ms` and `last_progress` alone, and that
  1441 minutes is refused. Before this, recording an extension as
  progress (`dl.progress(now)` after `dl.extend`) passed all six deadline
  tests.

Mutations reproduced in review, each against the six deadline tests:
tool call not counted (only the tool-call test fails); extensions ignored
(only the extend test fails); SIGKILL in place of SIGTERM (the idle,
cap and cancel-during-grace tests fail); the cap dropped from
`Deadline::at` (the cap and extend tests fail); an extension counted as
progress (no test failed before the assertion above was added).

## Left to do

- `kill_group` and `term_then_kill` signal only the worker's group, so a
  Claude Code tool call in its own group outlives a stop, and a
  background process a tool call leaves as a direct child of the worker
  keeps the worker running to its cap. Filed as AB-104, with the open
  question of whether Claude Code ends its tool calls on SIGTERM.
- Not run on Linux locally. The PR's rack-ci run on the pi target is the
  first Linux run; `child_outside_group` reads `/proc/*/stat` there.
