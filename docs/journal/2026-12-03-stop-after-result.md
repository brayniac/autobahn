---
status: shipped
opened: 2026-12-03
updated: 2026-12-03
task: AB-110
branch: task/ab-110
prs: []
---
# Stop a Claude Code worker at its final result when the process does not exit

## Goal

A dispatched `claude -p` worker printed its final stream-json `result`
event and its process stayed alive for 20 more minutes, during which the
supervisor waited and the job showed `running` (AB-110, "Observed"). The job
then succeeded. Find why the process stayed, and make the supervisor treat
the final result as the end of a `claude-stream-json` worker.

## Cause

Established from the job's trajectory and reproduced.

- The job (`6b116cd6-41961-26`, IX-7) ran with client 0.1.9. Its
  `trajectory/stdout.jsonl` line 1045 is a `ScheduleWakeup` tool call with
  `delaySeconds: 1800`, reason "fallback in case the background review
  agent's completion notification never arrives". The tool answered "Next
  wakeup scheduled for 06:39:00".
- The review agent's notification arrived first. The worker finished, wrote
  its handoff, and three `result` events (`result_index` 0, 1, 2) were
  written at 14:19:01Z (06:19:01 PST).
- Line 1190, at 14:39:00.118Z, is `{"type":"command_lifecycle","state":"started","wakeup_source":"loop_wakeup",...}`,
  then a new `system/init`, one turn ("This wakeup found nothing left to
  do"), a fourth result (`result_index` 3) at 14:39:13.678Z, a
  `command_lifecycle` with `state: completed`, and exit.
- Reproduction, 2026-12-03 with the `claude-worker` wrapper and Sonnet:
  `claude -p --output-format stream-json --verbose --allowedTools
  ScheduleWakeup` with a prompt to schedule a 90 s wakeup and end the turn.
  The result was written at 14:50:32Z; the process stayed alive with its
  three MCP servers (`systemslab mcp`, `rezolus mcp`, `autobahn-client`) as
  children in its process group, at 0.0-0.3 % CPU; `sample` showed the main
  thread in `kevent64`. At 14:53:00Z the wakeup fired (same
  `command_lifecycle` line), a second result was written at 14:53:01Z, and
  the process exited 0 at 14:53:02Z. The capture, cut to the fields the
  supervisor reads, is
  `crates/autobahn-client/tests/fixtures/claude-p-scheduled-wakeup.jsonl`.

Ruled out: an MCP server that does not exit on stdin EOF. In the
reproduction `claude` had not closed its MCP servers while it waited, and it
exited within 1 s of its last result once the wakeup had run. Reopen if a
worker with no wakeup or cron job pending outlives its last result.

Inferred from the IX-7 trajectory alone: Claude Code holds back result
events while a background task runs. The first turn ended (line 1047)
while the background review agent was running, and its result was written
only at 14:19:01 with the others. A pending wakeup does not hold them back.

## What landed

- `ResultWatch` in `crates/autobahn-client/src/progress.rs` reads what was
  appended to the stream at each progress check. A `result` line is final
  until a line other than `result`, a non-`started` `command_lifecycle`, or
  non-JSON follows it.
- `worker_stage` in `supervisor.rs`: for a `claude-stream-json` worker, once
  a final result has stood for `result_grace_seconds`, `stop_after_result`
  runs `term_then_kill` (AB-65's SIGTERM, then SIGKILL after 60 s). The end
  comes from the event (`failed` if `is_error` or `subtype != "success"`),
  `exit_code` is null, and the job gets `stopped_after_result: true` and a
  warning. When the idle deadline or the cap fires while a final result
  stands, the same path runs, so the job is not `timed_out`.
- Worker key `result_grace_seconds` (default 60, 1-3600, 0 off), carried
  in `spec.json` as `result_grace_ms` and never in `worker_config`, so a
  0.1.9 client can read the spec. Test override `Hooks::result_grace_ms`.
- The worker prompt says a worker that ends its turn with no tool call or
  background task running is treated as finished, even with a wakeup
  scheduled (`prompt_template_version` re-pinned).
- docs/design.md "Worker deadlines" ("The final result"), README, CHANGELOG.

## Decisions

- A new turn after a result cancels the rule. IX-7's extra turn did
  nothing, but a wakeup or notification that fires within the grace period
  could start real work; clearing on the `command_lifecycle` `started`
  line, or any other non-result line, leaves such a worker running as
  before. An unknown line type after the final result also clears it, so a
  format change in Claude Code makes the rule fire less, never more.
- The grace period is counted from the check that read the result (every
  10 s), not from the event's `written_at`, so clock skew and a stream file
  read late do not shorten it.
- A worker that exits on its own during the grace period ends by its exit
  status, as before. Only the killed process's status is replaced.
- The prompt sentence is in the shared template, though only Claude Code
  has wakeups: for pi, ending the turn already ends the run.

## Other formats

Not changed (out of scope). pi has no run-level end event; the last
assistant message of a finished `pi-session-jsonl` session has
`"stopReason": "stop"` (three finished jobs checked on 2026-12-03).
`codex exec --json` prints JSONL events (`codex exec --help`, 0.173.0);
which event ends a run was not checked.

## Verification

Tests in `crates/autobahn-client/tests/dispatch.rs`:

- `a_claude_worker_alive_after_its_result_is_stopped_and_succeeds`: a
  worker writes a handoff and work, prints a success result and sleeps 300
  s; the job ends `succeeded` with the commit pushed and the worker's
  duration in 1000-5000 ms (grace 1 s).
- `a_result_event_with_is_error_ends_the_job_failed`.
- `a_worker_past_its_result_is_not_idle_stopped`: idle timeout 1 s, grace
  20 s; the job ends `succeeded`, not `timed_out`.
- `a_new_turn_after_a_result_keeps_the_worker_running`.

Unit tests in `progress.rs` (including one on the captured fixture) and
`config.rs`.

Mutations, each run against the five result tests in `tests/dispatch.rs`:
the rule turned off (the first three fail; the first runs to its 30 s cap
and ends `timed_out`); a `started` lifecycle line not clearing the result
(only the new-turn test fails); the outcome ignoring `failed()` (only the
`is_error` test fails); the deadline branch not checking for a result (only
the idle test fails).

`cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets
--locked -- -D warnings` and `cargo test --workspace --all-targets
--locked` pass on macOS.

## Left to do

- Not run on Linux locally.
- A worker that waits with only a `ScheduleWakeup` is now stopped. If
  workers need wakeups, the supervisor could read the pending wakeup's
  time from the stream (the `ScheduleWakeup` tool result) and wait for it.
