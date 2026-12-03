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
  servers were children in `claude`'s group. Reopen if pi or Codex workers
  are stopped while a tool call runs: they may keep tool calls in their own
  group, which I did not check.
- An `extend_job` is not progress, so `last_progress_ms` shows the worker's
  real last activity.
- A worker's own client may extend only its own job.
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

## Left to do

- Not run on Linux; `child_outside_group` reads `/proc/*/stat` there and
  the tool-call test relies on `set -m` in `/bin/sh` (dash on Debian).
- `kill_group` signals only the worker's group, so a Claude Code tool call
  in its own group outlives a SIGKILL. SIGTERM first gives `claude` a
  chance to end its tool calls; I did not check that it does.
