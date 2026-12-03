---
status: shipped
opened: 2026-12-02
updated: 2026-12-02
task: AB-91
branch: task/ab-91
prs: []
---
# autobahn-client retries server calls across a server restart

Status: shipped on the branch; the PR is not open yet.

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
  of the lease time left less 2 minutes.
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
  claim by the same actor records a second `task_claimed`, which fails the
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
  task to the same state. Reopen if a recovery's handoff is found lost after
  an outage.

## Verification

`cargo test -p autobahn-client --test retry` (5 tests) and the three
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

The workspace gates (fmt, clippy, test) are in the handoff for this task.

## Left to do

- A `claim_task` whose response is lost leaves the task leased by the
  worker's actor until the lease expires (60 minutes), and `dispatch`
  returns the error. A check of the history for the job's claim (by
  `session_id`) before returning would let dispatch go on.
