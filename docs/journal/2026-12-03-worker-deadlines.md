---
status: shipped
opened: 2026-12-03
updated: 2026-12-11
task: AB-65
branch: task/ab-65
prs: [34]
---
# Stop a dispatched worker when it is idle, not at a fixed time

Status: shipped in PR #34.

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
  `timeout_minutes` and never writes `idle_timeout_minutes` (the supervisor
  reads `Spec::idle_timeout_ms`), so a 0.1.9 client still parses it. A 0.1.9
  client refuses a client.toml with either new key.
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
  directory. `worker_runs_and_hands_off_for_review` asserts it.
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

### Second round (fresh /cs:review of b36cc8f, verdict fix first)

- MCP tool calls: the reviewer reported that a Claude Code worker inside a
  long MCP call is silent and would be stopped at 20 minutes, citing
  1447-1800 s silences in past trajectories. Disputed with the same files:
  job 6b104e46's `stdout.jsonl` has a `tool_progress` line with
  `"heartbeat": true` every 30 s throughout a
  `mcp__systemslab__wait_for_experiment` call, `elapsed_time_seconds` 30 to
  1440, so the log grows and the probe sees output. The docs now say how
  MCP calls count (design.md "Worker deadlines", README, CHANGELOG
  "Upgrading from 0.1.9"); the worker prompt is unchanged.
- `worker_config.idle_timeout_minutes` is no longer serialized, so a 0.1.9
  binary can read the `spec.json` of a job whose worker sets it
  (`config.rs`, test `max_minutes_takes_the_old_name_and_writes_it`).
- The CHANGELOG and README now say a 0.1.9 client refuses `max_minutes` as
  well as `idle_timeout_minutes`, and advise `timeout_minutes` for a shared
  file.
- `extend_job` refuses a job past its `deadline_ms` (its worker is being
  stopped; asserted in `cancel_during_the_sigterm_grace_takes_effect_at_once`),
  and the not-applied warning names the possible causes.
- `term_then_kill` waits for the whole group, not only the worker process,
  so an agent under a wrapper that dies on SIGTERM gets the grace period.
  `procs::group_has_live_member` skips zombies, because the test binary is a
  child subreaper on Linux and leaves them unreaped. Test
  `an_agent_under_a_wrapper_that_dies_on_sigterm_gets_the_grace_period`
  fails when the wait ends at the worker's exit.
- Stale docs: docs/inference-gateway.md still described the 60-minute
  timeout; history phrasing in design.md; a misplaced doc comment in
  `config.rs`; the `OVERDUE_GRACE` comment in `notices.rs`.
- Not changed: design.md "Current behaviour" keeps describing stage 1 with
  its line citations, with the note that "Worker deadlines" supersedes what
  it says about the timeout; that subsection is a record of the code AB-48
  started from.

## Left to do

- `kill_group` and `term_then_kill` signal only the worker's group, so a
  Claude Code tool call in its own group outlives a stop, and a
  background process a tool call leaves as a direct child of the worker
  keeps the worker running to its cap. Filed as AB-104, with the open
  question of whether Claude Code ends its tool calls on SIGTERM. Done in
  AB-104 ([2026-12-11-stop-tool-calls.md](2026-12-11-stop-tool-calls.md)):
  the stop signals those groups; the background-child rule was kept.
- Not run on Linux locally. The PR's rack-ci run on the pi target is the
  first Linux run; `child_outside_group` reads `/proc/*/stat` there.

## Follow-ups from the final review (AB-107)

The final /cs:review of PR #34 (head 778e0f9) left seven findings for a
follow-up. What was done with each:

1. An `extend_job` in the last second before the idle deadline was lost:
   `worker_stage` read `extend.*` only on its 1 s poll, and the deadline
   branch went straight to `term_then_kill`. Fixed: the deadline branch now
   calls `apply_extends` and `probe.check()` first and continues if the
   deadline moved (`supervisor.rs`). Test
   `extend_job_just_before_the_idle_deadline_keeps_the_worker` extends
   500 ms before the deadline; with the deadline-branch `apply_extends`
   replaced by an empty list it failed 5 runs in 5 on macOS (the tool
   returned the "worker stopped before the supervisor applied the
   extension" warning). The test detects the regression only while the
   supervisor's poll ticks fall less than 500 ms after each whole second
   from the spawn; the review measured 35-173 ms on macOS. On a host where
   the offset passes 500 ms the test passes without the fix rather than
   failing with it. Not changed: a hook to offset the poll, as
   `queue_poll_offset_ms` does for the queue, would remove the dependence;
   add one if the offset on the pi is found near 500 ms.
2. `extend_job_moves_the_deadline_up_to_the_cap` had about 0.9 s of slack.
   Its idle timeout is now 5000 ms (about 4 s between the extension and the
   idle deadline) and the check that the worker outlives the idle timeout
   waits 6 s instead of 4 s.
3. A suspend during the 60 s SIGTERM grace could make `notices` report
   `overdue`. Fixed rather than documented: `grace_check` in
   `supervisor.rs`, run once a second by `term_then_kill`, compares wall
   time with the grace timer and moves `deadline_ms` later by the
   difference once it exceeds 5 s (`DEADLINE_DRIFT`). Only the arithmetic
   (`suspended_ms`) has a unit test; a suspend cannot be produced in a test,
   the same limit as the worker stage's existing drift rewrite. The
   `OVERDUE_GRACE` comment in `notices.rs` describes the rewrite.
4. design.md: "kills it at its timeout" now says it stops the worker at its
   deadline; the `timeout_ms` hook overrides the cap (`max_minutes`).
5. `procs::child_outside_group` and design.md "Worker deadlines" say a
   double-forked daemon is reparented to a process outside the worker's
   group (init, or a subreaper such as `systemd --user`).
6. Not changed: the worker prompt's "then SIGKILL 60 seconds later". The
   wording changes `prompt_template_version`; change it with the next
   prompt edit, to "up to 60 seconds later, if the group is still running".
7. The `AUTOBAHN_STATE_DIR` override is added to the 0.1.10 CHANGELOG entry
   that introduced it, rather than to Unreleased, because 0.1.10 to 0.1.13
   have shipped with the behaviour; it is not a change in the next release.

## Follow-ups from the review of AB-107 (AB-143)

1. A suspend with less than a poll tick left on the idle timer left
   `deadline_ms` in the past during the grace period: the deadline fires on
   wake before a poll tick moves `deadline_ms`, and `grace_check` counts
   suspended time only from the SIGTERM on. `write_before_stop`
   (`supervisor.rs`) writes the deadline fields as of now, when they differ
   from the last write by more than the drift. `worker_stage` calls it
   before both of its SIGTERM sites: the deadline branch (before
   `stop_after_result` and `term_then_kill`) and the `result_timer` branch
   (before `stop_after_result` with `StopBy::Grace`). Test
   `the_deadline_is_written_before_the_grace_period` (tests/dispatch.rs)
   uses a new debug hook, `stale_deadline_ms`, which at the deadline moves
   the recorded `deadline_ms` two minutes earlier, as such a suspend leaves
   it. The worker script touches a marker file on SIGTERM and the test
   reads state.json only once the marker exists, so a stop path reached
   late cannot leave the first-written deadline in place and pass. With the
   write removed from the deadline branch, state.json held the value
   120 000 ms before the first-written deadline and the test failed. The
   `result_timer` call has no test: the hook applies only in the deadline
   branch, and a test would need a `claude-stream-json` worker that prints
   a result and stays alive. A real suspend still cannot be produced in a
   test.
2. `extend_job_just_before_the_idle_deadline_keeps_the_worker` drops a junk
   `extend.probe` file into the control directory; the poll removes it
   after its state.json write, which gives a poll tick's wall time. The
   test calls `extend` 50 ms after the estimated last tick before the
   deadline and fails with "too close to test the deadline branch" if that
   leaves under 150 ms. The estimate is late by the test's wake-up delay
   (9-71 ms under load, per the review of the first attempt), and a tick
   can fall in the last 20 ms before the deadline, so the poll can still
   read the request. The first fix, a check 20 ms before the deadline that
   the request file was still there, passed with the deadline-branch read
   removed at an injected offset of 905 ms, where a tick fell about 15 ms
   before the deadline. The deadline branch now logs "extend_job applied
   at the deadline" (the poll logs "extend_job applied"), and the test
   requires that line in supervisor.log, so a request read by the poll
   fails the test whatever the phase. `apply_extends` no longer logs for a
   file that does not parse as a request, such as the probe. The idle
   timeout is 4000 ms (was 3000) to leave room for the probe.
   Checked on macOS with the poll patched to `interval_at(now + offset,
   1 s)` in `worker_stage` and the deadline-branch `apply_extends` replaced
   by an empty list: it failed at offsets 0, 600 and 990 ms on the
   extension warning, at 905 and 950 ms on the supervisor-log assertion,
   and at 925 ms on the "too close" guard. With the fix and the offset
   patch it passed at 950 ms (twice) and failed on the "too close" guard at
   905 ms; without the patch, by reading the code, the tick falls about 1 s
   minus the supervisor's start-up time before the deadline, far from that
   guard. Both tests passed 10 runs in 10 with 16 busy loops on a 16-core
   machine. A RUST_LOG that hides the supervisor's info lines fails this
   test. Not done: a permanent poll-offset hook, since the probe measures
   the phase instead.

## The probe's estimate still lost a race (AB-160)

The AB-143 test estimated the poll's phase and sent `extend` 50 ms after
the last tick before the deadline. On rack-ci it failed on the
supervisor-log assertion twice on 2026-12-10 (PR #104 at c206cfc, PR #107
at 52c2e06; PR #104 changes no client code), so a poll tick still read
the request on a loaded host. Any estimate of the phase from the test
process is late by the test's scheduling delay.

Fix: a debug-only hook `poll_ignores_extends` (`supervisor.rs`, `Hooks`)
makes the poll tick skip `apply_extends`, so only the deadline branch can
apply a request. The test sets it, calls `extend` once the deadline is
recorded and needs no phase estimate; `poll_tick_ms` and the "too close"
guard are removed. The log assertion stays. No behaviour changes outside
debug builds. This reverses the AB-143 decision against a hook: the probe's
estimate is late by the test's own wake-up delay, which a hook does not
depend on.

Verified on macOS: 200 runs (8 at a time, with one `yes` per core) passed;
with the deadline branch's `apply_extends` replaced by an empty list the
test fails on the `v.warnings.is_empty()` assertion (the worker stopped
before the supervisor applied the extension). Not checked: the
history of earlier rack-ci runs of this test beyond the two failures named
in the task.
