---
status: shipped
opened: 2026-12-12
updated: 2026-12-12
task: AB-99
branch: task/ab-99
prs: []
commits: [dd1fd9c, d9320f8, ede2e6d, fd9d2ed]
---
# Do not re-report a failure the lead already received from wait_job or job_status

Status: shipped.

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
  `reported_profiles: BTreeSet<String>` (serde default, omitted when empty),
  so a record from an older client parses and behaves as before.
- `jobfiles::mark_reported(ctl, profile)`: takes the job's `supervisor.lock`
  (up to 5 s, then gives up), re-reads `state.json`, and adds the profile when
  the phase is `done` and the end is other than `succeeded`. It reads without
  the lock first, so a job that needs no mark never waits. It sets
  `ended_at_ms` if the record has none, because `write_state` moves
  `updated_at_ms`, which `notices` otherwise takes as the end time.
- `Dispatcher::note_delivered` (`crates/autobahn-client/src/dispatch.rs`),
  called by `job_with`, `jobs_with` and `wait_with`, which serve `job_status`,
  `wait_job` and `cancel_job`. A dispatched worker's own client does not mark.
  The profile is `jobfiles::profile_dir` of the client's `CLAUDE_CONFIG_DIR`
  and `HOME`, the function `dispatcher.profile` comes from.
- `notices::notice_for` (`crates/autobahn-client/src/notices.rs`) leaves out a
  done job's end when the reading profile is in the list. `Scope::Any` now
  holds the reader's profile, so `--any-profile` applies the same rule.
- Tests: `a_failure_already_delivered_through_wait_job_is_not_reported`
  (`crates/autobahn-client/tests/notices.rs`, the real binary as a Claude Code
  `Stop` hook) and
  `a_failure_read_by_another_profile_is_still_reported_to_its_dispatcher`
  (`crates/autobahn-client/tests/supervisor.rs`, two dispatchers with two
  profiles, through `wait`, `job` and `jobs`). Both failed with the check
  changed to "any profile received it".
  `a_job_past_its_timeout_is_killed_without_waiting`
  (`crates/autobahn-client/tests/dispatch.rs`) checks the waited-on and
  not-waited-on cases through a real supervisor.
- The two AB-123 profile-filtering tests in
  `crates/autobahn-client/tests/supervisor.rs` (`a_recovered_job_keeps_its_dispatchers_profile`,
  `a_job_dispatched_through_a_symlinked_profile_is_reported_to_that_profile`)
  waited for their job through `Dispatcher::wait`, which under AB-99 marks it
  reported, so their notice assertions saw nothing. They now wait on the
  record file itself (new `wait_done_record` helper): the job nobody waited
  on is still reported, filtered by profile as before.

## Decisions

- Option 1 of AB-99: record delivery in the job's own record.
- Marking lives in `Dispatcher`, not in `mcp.rs`, so every caller of those
  APIs marks, under the same `may_find()` worker guard as job lookup.
- The mark is per profile (owner decision 2026-12-13, AB-189). `notices`
  reports a job only to the profile that dispatched it (AB-123), and a mark
  with no profile let a client of another profile silence that notice.
- It is not per session: after one session of the profile reads the failure, no
  session of that profile is told. Per-session scoping would need the reading
  session recorded as well.
- `job_status` without an id marks every failure it lists, because the caller
  receives each one.

## Ruled out

- `Stop` adding `hookSpecificOutput.additionalContext` instead of blocking
  for jobs already returned through `wait_job`: with the record above the job
  is simply not reported, which is simpler and covers pi's
  `agent_before_settle` the same way.
- One mark per job (`reported_at_ms`, dd1fd9c): profile-blind, rejected in
  AB-189. It was not released.
- AB-95 per-session scoping: not needed for this cost.

## How to verify

`cargo test --workspace --all-targets --locked` passes (36 suites on
2026-12-12).
