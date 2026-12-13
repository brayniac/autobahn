---
status: shipped
opened: 2026-12-02
updated: 2026-12-12
task: AB-78
branch: task/ab-78
prs: [27]
---
# Tell the lead when a dispatched job fails or times out

Status: shipped.

## Goal

Before this change, a lead learned that a dispatched job failed only if it
was blocked in `wait_job` or had an agent watching. On 2026-12-02 opus
workers were cut off at 3600 s more than once, and nothing told the lead
(AB-78, "Why"). The owner's decision (AB-78, 2026-12-02): use hooks in
Claude Code and pi so a lead hears about a failed or timed-out job. Defer
channels.

## What landed

- `autobahn-client notices` (`crates/autobahn-client/src/notices.rs`,
  dispatched from `main.rs` before the MCP CLI is parsed, so it needs no
  `--agent` or token). It reads `<state_dir>/supervisors/*/state.json`, the
  records AB-48 introduced (`crates/autobahn-client/src/jobfiles.rs`), and
  reports:
  - jobs that reached `done` in the last 24 h with an `end` other than
    `succeeded` (`reported()` lists the ends explicitly);
  - jobs not `done` whose `supervisor.lock` can be taken, which means no
    supervisor, dispatch or recovery process owns them (`supervisor_gone`);
  - jobs still `running` more than 120 s past `deadline_ms` (`overdue`).
  Each notice has the key `<job id>:<kind>`. The keys shown to a session are
  kept in `<state_dir>/notices/<sha256 of the session id>.seen`, written by temp file and
  rename under a per-session `flock`. The name is a sha256 so a session id
  of any length gives a valid file name. Keys whose record is gone are
  dropped on the next write. Marker and lock files untouched for 14 days are
  removed; each call refreshes its session's lock file. The command always
  exits 0. It prints nothing when `AUTOBAHN_WORKER` is set.
- `state.json` gains `deadline_ms`, written with `worker.exec_ok = true` in
  `worker_stage` (`crates/autobahn-client/src/supervisor.rs`). A record from
  before that falls back to `updated_at_ms + spec.timeout_ms`.
- Claude Code hooks: `plugins/autobahn-skills/hooks/hooks.json` runs
  `autobahn-client notices --hook claude` on `SessionStart`,
  `UserPromptSubmit` and `Stop`. `--hook claude` takes `session_id` from the
  hook input. It answers `additionalContext` for the first two events and
  `{"decision":"block"}` for `Stop`. When `stop_hook_active` is set it
  prints nothing and consumes nothing. Plugin version 0.3.0 → 0.4.0.
- pi extension: `plugins/autobahn-skills/pi/notices.ts`, listed in the root
  `package.json` under `pi.extensions`. It handles `before_agent_start`
  (message), `agent_before_settle` (append and continue), and a 60 s
  `setInterval` started in `session_start` that runs only when
  `ctx.isIdle()` and sends with `deliverAs: "followUp", triggerTurn: true`.
- `au:delegate` step 5: keep a `wait_job` or watcher on every job, and do not
  end a turn with an unwatched job. The hooks back this up.
  docs/agents.md, "Notices of failed jobs", documents the setup.
  docs/design.md documents `deadline_ms`.

## Verification

Unit tests in `notices.rs` (`cargo test -p autobahn-client --lib notices`, 8
passed in the worker's run, 11 after the review): a failed job, a timed-out job, a canceled job reported while a
succeeded one is not, a dead supervisor reported while a live one with its
lock held is not, an overdue job reported while one inside the grace is not,
nothing new printing nothing, the seen-marker reporting a job once per
session id, and the hook output shapes; the review added a long session
id, the `supervisor_gone` to `supervisor_lost` dedupe, and the per-call
cap.
`a_job_past_its_timeout_is_killed_without_waiting` in
`crates/autobahn-client/tests/dispatch.rs` checks the same path through a
real supervisor: `deadline_ms` is written, `notices` reports the timeout
with the attempt id, and a second call for the same session reports nothing.

Mutation checks, run on 2026-12-02 and reverted:
- `End::TimedOut` moved to the not-reported arm of `reported()`: 2 tests
  failed (`a_timed_out_job_is_reported`,
  `the_seen_marker_reports_a_job_once_per_session_id`). Removing the arm
  instead does not compile, because the match is exhaustive.
- Lock check disabled (`if false && ...`): 1 test failed
  (`a_job_whose_supervisor_died_without_a_final_state_is_reported`).

Review, 2026-12-03 (each mutation reverted after the run):
- The two mutations above reproduced with the same failing tests.
- The `supervisor_gone` branch deleted from `notice_for`: 1 test failed
  (`a_job_whose_supervisor_died_without_a_final_state_is_reported`).
- The lock check replaced by `if true` (every unfinished job reported as
  gone): 2 tests failed (that one and
  `a_job_running_past_its_deadline_is_reported_as_overdue`).
- `crates/autobahn-client/tests/notices.rs` runs the binary with
  `AUTOBAHN_WORKER` set: the plain command and `--hook claude` for `Stop`
  and `UserPromptSubmit` print nothing and write no seen-marker, and the same
  calls from a lead then print the notice. With the worker check disabled it
  fails.
- The seen-marker name was the hex of the session id, so a session id over
  about 120 bytes made a name longer than 255 bytes, every marker write
  failed, and each call repeated every notice. It is now a sha256;
  `a_long_session_id_gets_a_working_seen_marker` fails with the hex name.
- The installed client 0.1.7 rejects `notices` (clap: unexpected argument)
  with exit 2 and a message on stderr; the hook command's `|| true` makes it
  exit 0 with empty stdout. Claude Code never shows a hook's stderr to the
  model when it exits 0 (code.claude.com/docs/en/hooks, "Exit code 0").
- `pi install <repo>` into a scratch `PI_CODING_AGENT_DIR` loaded the
  extension from the root `package.json`; a `pi -p` run on
  local-mac/inkling-2-mini quoted the notice from a scratch job record, and
  the same run with `AUTOBAHN_WORKER=1` replied that it saw none.

End to end, 2026-12-02, against a scratch autobahn-server on
127.0.0.1:7499 with a temporary database, a scratch repository, and a
worker `slow` (`sh -c 'exec sleep 600'`, `timeout_minutes = 1`). The lead
was `claude -p` (Claude Code 2.1.335, sonnet) with `--plugin-dir plugins/autobahn-skills`
and `--resume` for each later prompt. The pi session was pi 1.5.0 with only
this extension, on the local qwen3.8-27b.

Claude Code, notice on the next prompt. Job `6b10bc35` ended `timed_out` at
00:48:50.7Z while the lead was idle. The lead's next prompt
(`--resume`, 00:48:58.9Z) got it from the `SessionStart` hook, and
`UserPromptSubmit` then had nothing new:

```
HOOK SessionStart exit 0 stdout: {"hookSpecificOutput":{"additionalContext":"autobahn: 1 dispatched job(s) on this machine need attention:\n- E2E-1 job 6b10bc35-60880-0-8f4d58fd: worker slow timed_out: worker timed out after 60s (attempt 01a23960-1ff9-76c1-bf60-db6feb85ba95)\n...","hookEventName":"SessionStart"}}
HOOK UserPromptSubmit exit 0 stdout:
ASSISTANT: 2+2 is 4.  Job `6b10bc35-60880-0-8f4d58fd` for E2E-1 timed out after 60s ...
HOOK Stop exit 0 stdout:
```

Claude Code, `Stop` blocks once. The lead dispatched job `6b10bc88` and
then ran a 100 s command, during which the job timed out:

```
HOOK Stop exit 0 stdout: {"decision":"block","reason":"autobahn: 1 dispatched job(s) on this machine need attention:\n- E2E-1 job 6b10bc88-26928-0-dd936ace: worker slow timed_out: worker timed out after 60s (attempt 01a23961-625f-722c-8710-ec7044533117)\n..."}
USER: Stop hook feedback: autobahn: 1 dispatched job(s) on this machine need attention: ...
ASSISTANT: Job `6b10bc88-26928-0-dd936ace` timed out after 60s ... ending my turn.
HOOK Stop exit 0 stdout:
```

pi, interactive and idle (tmux, no prompt typed). The first timer tick, 63 s
after start, delivered the three earlier timeouts and started a turn. After
that turn was interrupted, job `6b10bfe9` was dispatched from the Claude lead.
It ended at 1796259878.5 (epoch s), and the idle pi session showed it at
1796259925, 47 s later:

```
 [autobahn-notices]
 autobahn: 1 dispatched job(s) on this machine need attention:
 - E2E-1 job 6b10bfe9-17799-0-a8e04169: worker slow timed_out: worker timed out after 60s (attempt 01a2396e-9685-74dd-b794-f960dabcb55a)
── ⠹ Working ──
```

`pi -p`: `before_agent_start` delivered the notices the new session had not
seen. In a second run, job `6b10c27b` timed out while the model ran
`sleep 100`. At the end of the run, `agent_before_settle` appended the
notice (an `entry_appended` event with that job id) and the run continued
once (two `agent_start` events), and the model's reply named the job and its
attempt. The timer gives nothing under `-p`, because pi exits when the run
ends.

## Decisions

- Read job records, not the server. The records are on disk since AB-48,
  so the command needs no token and works when the server is down. The hook
  environment has no token anyway.
- Report every job in the state directory, not only this session's. A job
  record does not say which session dispatched it. Two leads on one machine
  each see the other's failures once. The tech lead accepted this for now
  (2026-12-03) and filed AB-95: record the dispatching session in `Spec` and
  filter on it.
- A lead may act on a notice. A turn started by a notice handles the failure
  as `au:delegate` describes; the notice text says so and lists the steps
  (check the job with `job_status`, review its attempt, then re-dispatch,
  take the task over, or release it). The tech lead decided this
  (2026-12-03) after the pi test model acted on a notice without being told
  to. Workers never see notices: the command prints nothing when
  `AUTOBAHN_WORKER` is set, and `tests/notices.rs` checks it.
- Report every non-success end, not only failed, timed-out and canceled.
  `start_failed`, `terminated` and `supervisor_lost` also leave work for the
  lead. An unknown end from a newer client is reported rather than dropped.
- Keep the seen-marker as a set of keys, not a timestamp. A job can produce
  two notices (`overdue`, then `timed_out`), and each should reach the lead.
- `--hook claude` does the JSON in Rust, so the hook needs no `jq`, and the
  `stop_hook_active` check happens before anything is consumed.
- The pi timer runs only when the session is idle. The first version also
  polled during a run. A notice taken then was marked seen and queued as a
  follow-up, and pressing Escape dropped the queue. The third test job's
  notice was lost that way (seen in its `.seen` file, absent from the session
  file). Fixed by checking `ctx.isIdle()` and `ctx.hasPendingMessages()`.
  `agent_before_settle` covers runs in progress.

## Ruled out

- Channels (Claude Code), per the owner's decision. They are a research
  preview, need a development flag that works only in interactive sessions
  (ignored under `-p`), and drop events silently if the channel does not
  register. Reopen if channels leave the preview with custom-server support,
  or if the idle gap below matters in practice.
- The server's `failed_attempt` attention items (optional in AB-78). This
  needs the lead's token in the hook's environment, and the hook does not
  have it. Not built; see Left to do.

- Not tried: Claude Code's `asyncRewake` command-hook field, which the
  hooks reference (code.claude.com/docs/en/hooks) describes as running the
  hook in the background and waking Claude on exit code 2. It may close the
  idle gap below. Untested here; I do not know whether the wake starts a
  full model turn. Reopen if the idle gap matters in practice.

## Known gap: an idle Claude Code lead

A Claude Code session with no prompt and no turn running gets nothing until
its next prompt or the end of its next turn, because these hooks do not
start a turn. The worst case is unbounded: it is the time until the next prompt. In
the test above, the job ended 8 s before the next prompt, and that prompt
reported it. If the lead is mid-turn, the delay is at most the rest of the
turn. In the `Stop` test, the job ended about 44 s before the turn's end
(state written at 1796259013, transcript written at 1796259057). pi has no
such gap: an idle pi session hears within about 60 s (47 s and 63 s
measured).

## Second review, 2026-12-03

A fresh reviewer read 48e1021. Findings and what was done:

- Fixed: `notice_for` read `state.json` before taking the lock, so a job
  that wrote `done` and exited in between was reported `supervisor_gone`.
  It now re-reads under the lock, as `try_slots` in `supervisor.rs` does.
  No test reaches that window.
- Fixed: following a `supervisor_gone` notice with `job_status` starts the
  recovery. When the phase gives no outcome it ends the job
  `supervisor_lost`, and that was a second notice for the same failure. A
  session that saw `supervisor_gone` no longer gets `supervisor_lost` for
  that job. When the outcome is known (after `finish` returned, or while
  uploading), the recovery ends the job with the worker's result, which is
  still reported because it carries the attempt id
  (`a_recovered_supervisor_gone_job_is_not_reported_again_as_supervisor_lost`).
- Fixed: at most 15 notices per call (`MAX_PER_CALL`); Claude Code replaces
  hook output over 10,000 characters with a path and a preview
  (`at_most_max_per_call_notices_are_printed_and_the_rest_wait`).
- Fixed: `AUTOBAHN_SESSION` took precedence over the hook input's
  `session_id`, so an exported value merged every Claude session's marker.
  The hook's id now comes first
  (`a_hook_keys_the_marker_on_its_own_session_id_over_autobahn_session`).
- Fixed: the `.seen` file of a session in use is refreshed like its lock
  file, so the 14-day prune removes neither.
- Fixed: tests for the `stop_hook_active` guard
  (`a_stop_already_continued_by_a_stop_hook_ends_and_consumes_nothing`) and
  for the value of `deadline_ms` (`a_job_past_its_timeout_is_killed_without_waiting`
  now bounds it). Each fails under its mutation: guard disabled, and
  `deadline_ms = Some(0)`.
- Fixed: the pi timer checked `ctx.isIdle()` before `await take()`. A run
  that started during that call got a follow-up an abort could drop. Text
  taken after a run started is now held and delivered by the next
  `before_agent_start` or `agent_before_settle`. Not tested by a run.
- Fixed in docs: the client version the hooks need (0.1.8 shipped without
  `notices`), "a hook cannot start a turn" (see `asyncRewake` above),
  `notices` as a lock reader that does not recover (docs/design.md, "A dead
  supervisor"), `AUTOBAHN_SESSION` and `AUTOBAHN_STATE_DIR` for the hooks.
- Third review (38b1510), fixed: an unreadable record on the re-read under
  the lock is skipped instead of reported `supervisor_gone`; the pi
  extension drops held text when a new session starts; wording of the
  client version and the dedupe's scope.
- After merging AB-91 (#26): a job whose release got no response keeps it
  in `release.pending.json` and ends other than `succeeded` (`failed`, or
  the worker's own end) with an error naming the file, so the notice for
  that end covers it. When a later client start cannot
  send it, the file is renamed `release.rejected.json` and the job record
  does not change, so nothing told the lead the worker's handoff never
  reached the server. `notices` now reports that as `release_rejected`
  (within 24 h of the rename, read from the file's ctime because the
  rename keeps the mtime of the pending file;
  `a_rejected_kept_release_is_reported_after_the_failure`).
- Fourth review (43030da), fixed: `deadline_ms` was written once in wall
  time while the supervisor's timer runs on a clock that stops during a
  suspend, so a job that ran across a laptop sleep was reported `overdue`
  while healthy. The worker stage's 1 s poll now writes it again when it
  drifts more than 5 s. No test covers the drift update; it needs a
  suspend or a clock offset hook.
- Fifth review (3970230), merge with small findings, fixed: the
  `release_rejected` test compared a kernel ctime with the wall clock,
  which can lag by a tick on Linux, and now compares two ctimes; a failed
  drift write is retried on the next tick; wording.
- Deferred to AB-99: a lead that got a failure from `wait_job` is told
  again by the `Stop` hook, which costs one forced continuation. Nothing
  records that `wait_job` returned the job. Landed 2026-12-12: see
  2026-12-12-notices-already-reported.md.

## Left to do

- Optional: when the server is 0.1.7 or later and a token is available,
  also report the server's `failed_attempt` attention items for tasks this
  actor dispatched.
- Release an `autobahn-client` with `notices`, and update the plugin in each
  profile (`claude plugin update autobahn-skills@autobahn`). Until then, the
  hooks find no `notices` subcommand and print nothing.
