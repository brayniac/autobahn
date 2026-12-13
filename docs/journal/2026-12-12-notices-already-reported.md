---
status: open
opened: 2026-12-12
updated: 2026-12-12
task: AB-99
branch: task/ab-99
prs: []
commits: [dd1fd9c, d9320f8, ede2e6d]
---
# Do not re-report a failure the lead already received from wait_job or job_status

Status: open.

## Goal

AB-78 deferred this: a lead that follows `au:delegate` blocks in `wait_job`,
gets a job's failure, handles it and ends its turn is told the same failure
again by the Claude Code `Stop` hook as `{"decision":"block"}`, which forces
one extra continuation; pi's `agent_before_settle` does the same. Nothing
recorded that the failure had already reached the lead through
`wait_job`/`job_status` (see 2026-12-02-failure-notices.md, "Deferred to
AB-99").

## What landed

- `State` (`crates/autobahn-client/src/jobfiles.rs`) gains
  `reported_at_ms: Option<u64>` (`#[serde(default,
  skip_serializing_if = "Option::is_none")]`), so a record from an older
  client parses and behaves as before.
- `jobfiles::mark_reported(ctl)`: takes the job's `supervisor.lock` (up to
  5 s, then gives up silently), re-reads `state.json`, and sets
  `reported_at_ms` when the phase is `done`, the end is other than
  `succeeded` and the field is not set yet. Only the lock holder writes
  `state.json` (docs/design.md, "Job supervisors"); after `done` the lock is
  free, so the caller takes it, writes and releases. Gives up silently on a
  lock error or timeout: the job is then reported by `notices`, as before.
- `Dispatcher::note_delivered` (`crates/autobahn-client/src/dispatch.rs`),
  called by `job_with`, `jobs_with` and `wait_with` — the three paths the MCP
  tools `job_status` and `wait_job` use — before returning a job whose end is
  other than `succeeded`, and only when `may_find()` (a dispatched worker's
  own client does not mark: it is not the caller the notice is for).
- `notices::notice_for` (`crates/autobahn-client/src/notices.rs`): a `done`
  record with `reported_at_ms` set is not reported, for any hook event. The
  record says the failure reached the dispatcher, which is who the notice is
  for, so the suppression is one per job, not per session.
- Tests: `a_failure_already_delivered_through_wait_job_is_not_reported`
  (`crates/autobahn-client/tests/notices.rs`) runs the real binary as a
  Claude Code hook: the `Stop` hook blocks on a job nobody waited on and not
  on one marked delivered. `a_job_past_its_timeout_is_killed_without_waiting`
  (`crates/autobahn-client/tests/dispatch.rs`) now checks both sides through
  a real supervisor: the waited-on job produces no notice for the lead, and a
  second dispatched job nobody waited on is still reported once per session.
- The two AB-123 profile-filtering tests in
  `crates/autobahn-client/tests/supervisor.rs` (`a_recovered_job_keeps_its_dispatchers_profile`,
  `a_job_dispatched_through_a_symlinked_profile_is_reported_to_that_profile`)
  waited for their job through `Dispatcher::wait`, which under AB-99 marks it
  reported, so their notice assertions saw nothing. They now wait on the
  record file itself (new `wait_done_record` helper): the job nobody waited
  on is still reported, filtered by profile as before.

## Decisions

- Option 1 of AB-99: record delivery in the job's own record. The mark is
  written by the client that returned the done state, through the same
  lock-guarded write `gc.rs` uses for kept warnings.
- Marking lives in `Dispatcher`, not in `mcp.rs`, so every caller of those
  APIs marks, and the worker-side guard (`may_find()`) is the same one the
  rest of the lookup uses.
- Suppression is global per job, not per session: the failure reached the
  dispatcher, and a second session on another machine would hear about it from
  its own `wait_job` or not at all. Per-session scoping would need AB-95 (the
  dispatching session in `Spec`).

## Ruled out

- `Stop` adding `hookSpecificOutput.additionalContext` instead of blocking
  for jobs already returned through `wait_job`: with the record above the job
  is simply not reported, which is simpler and covers pi's
  `agent_before_settle` the same way.
- AB-95 per-session scoping: not needed for this cost; the record is one per
  job.

## Left to do

- Merge, and update the index entry's status when it lands.

## How to verify

`cargo test --workspace --all-targets --locked` passes. The two tests above
cover the suppression and the once-only report of a job nobody waited on.