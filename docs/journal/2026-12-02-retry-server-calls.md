---
status: shipped
opened: 2026-12-02
updated: 2026-12-03
task: AB-91
branch: task/ab-91
prs: [26]
---
# autobahn-client retries server calls across a server restart

Status: shipped.

## Goal

On 2026-12-02 a reboot of the server's host left the server unreachable
until 2026-12-03T00:36Z, and client calls failed at once with
`ECONNREFUSED` (task AB-91). Before this change `Tracker::call_raw` made two
tries with no wait, and a failure in `connect()` returned at once, so a
refused connection failed the call (`crates/autobahn-client/src/tracker.rs`
at ee5b0f3). `Tracker::post` did not retry; the attempt upload's own loop
waited 2, 10 and 30 s (42 s), which does not cover a reboot. A supervisor's
lease renewal was awaited inside the loop that watches the worker
(`supervisor.rs` at ee5b0f3, the `renew.tick()` arm of the run loop).

## What landed

- `RetryPolicy` and one retry loop in `Tracker` (`tracker.rs`): each failed
  try is classified as not sent, may have been applied, or refused, from the
  error chain (rmcp's `ClientInitializeError::TransportError` and
  `DynamicTransportError` are followed by hand, because `source()` does not
  return their inner error). Backoff doubles from 1 s to 30 s with jitter
  in the upper half. Budgets: 60 s for the MCP server's tracker
  (`RetryPolicy::INTERACTIVE`), 15 minutes for supervisors and for uploads a
  client resumes at start (`RetryPolicy::SUPERVISOR`). A call out of budget
  fails with `Unreachable`.
- Per-call repeat safety (`repeat_for_tool`, `repeat_for_path`):
  `log_progress`, `write_handoff`, reads and `POST /api/attempts` are sent
  again after a lost response; `claim_task`, `release_task` and any tool not
  listed are sent again only when the request was never sent.
- Renewal runs in its own task (`Renewer` in `supervisor.rs`), with a budget
  of the lease time left less 2 minutes. The estimate is updated from each
  renewal's `lease_expires_at`, which the server sends as RFC 3339
  (`lease_left`). The first version read it with `as_i64()`, so the estimate
  never moved and renewals after the 58-minute mark got no retries; found
  and fixed in review (da54007).
- A release in `finish` that runs out of budget is written to
  `release.pending.json`; `Dispatcher::resume_pending_releases` completes it
  at client start under the existing lease check
  (`supervisor::complete_pending_release`).
- `docs/design.md`, "Retrying server calls", lists every non-idempotent call
  and whether it is repeated.

## Decisions

- Repeat `write_handoff` after a lost response. A repeat stores a second
  handoff with the same body and code, and readers take the newest. A
  client-side dedup check (list the latest handoff before resending) was
  possible but adds a call and still races with another writer.
- Do not repeat `release_task` or `claim_task` after a lost response. A
  repeated release is refused once the first was applied, and the
  supervisor's fallback path already handles a release with no answer
  (`FinishFail::Release`, test hook `release_response_lost`). A repeated
  claim by the same actor records `lease_renewed`, which fails the
  job's lease check (condition 2 in `lease_check_on`). The old code did
  repeat any call once after a transport error on an open connection.
- Treat a release that ran out of budget as never applied, so the worker's
  own handoff is kept and the fallback release is skipped. This holds
  because a release is retried only after tries that were not sent; any
  other failure returns at once.
- Upload: the outer 2/10/30 s loop in `upload_attempt_with` now stops on
  `Unreachable` and keeps the pending file, and still handles 401, 408, 429
  and 500. Without the stop, a down server would cost four 15-minute
  budgets.
- Test knobs are debug-only: `Hooks::retry_first_delay_ms`,
  `retry_budget_ms`, `renew_every_ms`, and the env var
  `AUTOBAHN_TEST_RETRY_BUDGET_MS` for the MCP server's tracker. No
  user-facing setting was added.

## Ruled out

- Using the claim's `lease_expires_at` for the first renewal budget. The
  supervisor does not receive the claim response, so the estimate starts at
  the supervisor's start plus 60 minutes, and each successful renewal
  replaces it with the server's expiry. Reopen if the lease length per job
  becomes configurable.
- Keeping releases from `release_checked` and from recovery processes in
  `release.pending.json`. They carry no handoff (`release_checked`) or run
  in a process the next client restarts (recovery); the sweeper returns the
  task to the same state, except a task dispatched from `backlog`, which
  `release_state` would release to `backlog` and the sweeper sends to
  `ready` (corrected 2026-12-07, AB-100). Reopen if a recovery's handoff is
  found lost after an outage.

## Verification

`cargo test -p autobahn-client --test retry` (6 tests) and the three
`supervisor.rs` tests under "Retrying server calls" run against a proxy
(`tests/support/proxy.rs`) that is stopped and restarted mid-test. Mutation
checks run on this branch:

- Wait `Duration::ZERO` instead of the backoff:
  `a_call_made_while_the_server_is_down_succeeds_when_it_comes_back` fails
  with "701 retries".
- Classify `ToolError` as not sent: `a_tool_error_is_not_retried` fails
  after 20 s with "unreachable for 20 s (30 tries)".
- Await the renewal inside the run loop:
  `a_renewal_failing_for_several_intervals_...` fails with phase "running".
- Skip `keep_release`: both kept-release tests fail.

Review (attempt 01a23988-e6a8-7789-8cbe-f8919ebdab31) reproduced those four,
and added two:

- Classify a 500 as "may have been applied": nothing failed, so
  `a_500_is_not_retried` was added; it fails under that mutation.
- Read `lease_expires_at` with `as_i64()` again:
  `lease_left_reads_the_servers_rfc3339_expiry` fails.

The review of PR #26 found more:
- A queued job's lease check and `log_progress` for a free slot used the
  15-minute budget inside the queue loop, so a cancel was not seen during
  an outage. They now use 10 s (`QUEUE_CALL_BUDGET`).
  `a_queued_job_sees_a_cancel_while_the_server_is_down` fails with the
  15-minute budget restored.
- The renewal test passed with a `Renewer` that did nothing. It now waits
  for a renewal to reach the server after the restart, and fails under
  that mutation.

The `retried()` helper in `tests/supervisor.rs` hides a narrow race in the
client, not only in the tests. With it disabled, the kept-release test
failed 1 of 10 runs of the supervisor test binary. At the skip the job was
`Done`, and the lock was busy on an immediate retry but free 200 ms later,
with no holder in `lsof`. That fits a child forked (fork plus exec, for a
`pre_exec` spawn) while this process held the lock. Which process held it was
not identified. Filed as AB-96.

`overlapping_jobs_do_not_report_each_others_branch_config` did not fail in
12 runs of the dispatch test binary on main or in 12 on this branch. It
failed once in the worker's 6 full-suite runs. This change does not touch
the shared-config comparison; AB-92 covers the related warning.

The workspace gates (fmt, clippy, test) are in the handoff for this task.

## Left to do

- AB-96: client-start resumes skip a job whose lock a just-forked child
  holds for a moment.
- AB-97: the attempt of a job whose release was kept is uploaded as failed
  with no `handoff_id`.
- AB-98: the server answers SQLITE_BUSY with a 500, which the client does
  not retry, although the request was not applied.
- AB-100: only a client start sends a kept release, so one kept near the
  end of a long job usually misses the lease. Also: no test runs a restart
  that loses the MCP session.
- No test covers the 10 s budget on the queue's `log_progress`. The queue
  test keeps the server down from before the lease check, so it covers
  only the lease check. Covering `log_progress` needs a proxy that answers
  `get_task` and drops the next request.

- A `claim_task` whose response is lost leaves the task leased by the
  worker's actor until the lease expires (60 minutes), and `dispatch`
  returns the error. A check of the history for the job's claim (by
  `session_id`) before returning would let dispatch go on.
