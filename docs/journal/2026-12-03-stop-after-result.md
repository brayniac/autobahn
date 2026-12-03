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

Corrected (round 2): round 1 inferred from the IX-7 trajectory alone that
Claude Code holds back result events while a background task runs. A
capture refutes this for background Bash. Claude Code 2.1.335 under
`claude -p --output-format stream-json`, 2026-12-03, started `sleep 75 &&
echo done` with `run_in_background` and ended its turn. It wrote
`system/background_tasks_changed` with the task in `tasks`, `task_started`
(`is_backgrounded: true`), and its `result` 1 s later, while the task ran.
Nothing followed for 74 s, then `task_updated` (`status: completed`),
`task_notification`, `background_tasks_changed` with `tasks: []`, a new turn,
a second result, and exit. With a 60 s grace period the round-1 rule would
have sent SIGTERM while the task ran. The capture, cut, is
`crates/autobahn-client/tests/fixtures/claude-p-background-bash.jsonl`.
IX-7's `background_tasks_changed` lines listed its background review
agents with `"task_type": "local_agent"` until 14:15:38Z (lines 646, 655,
665 and 1025). IX-7 does not settle the case of a background agent: its
`background_tasks_changed` list was empty from 14:15:38Z (line 1134), and
results 0-2 were written together at 14:19:01Z. Lines 1048-1050 suggest a
turn ended while the agent ran with no result written, but assistant lines
carry no timestamp or stop reason there, so this is not established.

Checked (round 3): the round-2 claim that each `background_tasks_changed`
line carries the full task list rested on a one-task capture, which cannot
tell a full list from a delta. A second capture (Claude Code 2.1.335,
`claude -p --output-format stream-json --verbose`, Haiku, 2026-12-03)
started `sleep 20 && echo first-done` and `sleep 50 && echo second-done`
with `run_in_background` and ended its turn. The lines listed one task,
then both; the result was written at 19:50:04Z. When the first ended at
19:50:23Z, Claude Code wrote `task_updated`, `task_notification` and
`background_tasks_changed` listing only the second, then a turn and a
result at 19:50:24Z. When the second ended at 19:50:53Z the list was `[]`,
and the last result followed at 19:50:54Z. So each line is the full list.
The capture, cut, is
`crates/autobahn-client/tests/fixtures/claude-p-two-background-bash.jsonl`.

## What landed

- `ResultWatch` in `crates/autobahn-client/src/progress.rs` reads what was
  appended to the stream at each progress check. A `result` line is final
  until a line other than `result`, a non-`started` `command_lifecycle`, or
  non-JSON follows it. It keeps the `tasks` list of the last
  `background_tasks_changed` line, and a `result` read while that list is
  non-empty (or not an array) is not final (round 2).
- `worker_stage` in `supervisor.rs`: for a `claude-stream-json` worker, once
  a final result has stood for `result_grace_seconds`, `stop_after_result`
  runs `term_then_kill` (AB-65's SIGTERM, then SIGKILL after 60 s). The end
  comes from the event (`failed` if `is_error` or `subtype != "success"`),
  `exit_code` is null, and the job gets `stopped_after_result: true` and a
  warning. When the idle deadline or the cap fires while a final result
  stands, the same path runs, so the job is not `timed_out`. The warning
  names the trigger: "(result_grace_seconds)", "at its idle deadline" or
  "at its cap" (round 3).
- The handoff the job records on the server starts with "**Stopped after
  its final result:** the worker had not exited <n> s after its last result
  event (<trigger>) and was stopped; check the handoff for work it meant to
  resume (a wakeup or cron job)." Before, the attempt was a plain success and
  the stop showed only in `state.json` and `job_status` (round 3). When the
  push or the release fails and the supervisor records its fallback
  handoff, the note heads the worker's part of it (round 4). A supervisor
  that dies after the stop and before it saves the handoff body has
  recovery add "The worker was stopped after its final result event" to
  the recovered handoff, from `stopped_after_result` in `state.json`
  (round 4).
- The delegate skill (plugin 0.4.3) tells the reviewer to check the
  handoff for work the worker meant to resume when `job_status` shows
  `stopped_after_result: true` (round 3).
- Worker key `result_grace_seconds` (default 60; 0 turns the rule off;
  values above 3600 are clamped to 3600), carried
  in `spec.json` as `result_grace_ms` and never in `worker_config`, so a
  0.1.9 or 0.1.10 client can read the spec. Test override `Hooks::result_grace_ms`.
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
- Background tasks are read from `background_tasks_changed`, not counted
  from `task_started` and `task_notification`. Each `background_tasks_changed`
  line carries the full list, so one missed or unparsed line is corrected by
  the next. `task_started` is also written, with `is_backgrounded: false`,
  for foreground Bash calls (37 in IX-7). Both sources agreed in the capture
  and in IX-7. Reopen if Claude Code stops writing `background_tasks_changed`.
- Round 2 added a branch that reset the result timer when it fired and read
  a newer result than the one that set it. No test covered it, and removing
  it changes nothing observable: the next progress check sets the timer to
  the newer result. Round 3 deleted it.
- A worker waiting on a `ScheduleWakeup` alone is stopped; the supervisor
  does not read the wakeup's time and wait for it (owner decision, round 3).
  The prompt tells workers to wait in a tool call or a background task, and
  the stopped job's handoff says it was stopped.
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
- `a_worker_with_a_running_background_task_is_not_stopped_at_its_result`:
  the worker prints a non-empty `background_tasks_changed`, a result, then
  sleeps 4 s (grace 1 s) before the task's end, the work and a second result;
  the job ends `succeeded` with exit code 0 and `stopped_after_result`
  false (round 2).

Round 3 extends two of them. The first asserts the "Stopped after its final
result" note in the handoff recorded on the server, ahead of the worker's
handoff; with the note not added, it fails. The idle test asserts the
warning says "at its idle deadline" and not "result_grace_seconds", and
the recorded handoff says "(at its idle deadline)"; with the deadline branch
passing the grace trigger, it fails at the warning assertion.

Round 4 adds three tests, each seen failing with its fix reverted:

- `a_worker_past_its_result_at_its_cap_names_the_cap` (dispatch.rs): cap
  1.5 s, no idle timeout, grace 20 s; asserts the warning says "s later at
  its cap;" and the recorded handoff says "(at its cap)". With the deadline
  branch reporting `StopBy::Idle` for the cap, it fails at the warning
  assertion.
- `a_refused_push_keeps_the_stop_note_in_the_handoff` (dispatch.rs): the
  remote's `pre-receive` hook refuses the push; asserts the recorded
  handoff says "could not be pushed" and carries the stop note ahead of
  the worker's handoff. With the `!kept` fallback leaving the note out, it
  fails.
- `recovery_after_a_stop_after_result_says_so_in_the_handoff`
  (tests/supervisor.rs): pauses the supervisor at `in_finishing` after the
  stop, checks `stopped_after_result` is set and `finish_input.body` is
  null, SIGKILLs the supervisor and lets another client recover the job;
  asserts the recovered handoff has the line. With the line not added, it
  fails.

Unit tests in `progress.rs` (one on each of the three captured fixtures, and one on a
`background_tasks_changed` line whose `tasks` is missing, null or an object)
and `config.rs`.

Round-1 mutations, each run against the four result tests in `tests/dispatch.rs`:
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
