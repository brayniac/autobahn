---
status: shipped
opened: 2026-12-03
updated: 2026-12-03
task: AB-85
branch: task/ab-85
prs: []
---
# Release a failed, timed-out or canceled job into the state it was dispatched from

Status: shipped on branch `task/ab-85`; `prs` is left for the pull request.

## Goal

After AB-48 (#7), recovery of a lost job and the SIGTERM stop path released a
task into `review` or `blocked` when it was dispatched from there, as the AB-50
lease sweeper does (`lost_state` in `crates/autobahn-client/src/supervisor.rs`).
A failed, timed-out or canceled worker still released into `ready`, so a fix-up
job dispatched from `review` took the task out of the review queue.

## What landed

- `dispatch::finish` takes `failed_state` and releases into it when the worker
  did not succeed. The supervisor passes `lost_state(prior_state)`.
- The fallback release after a push or release error, its kept copy
  (`keep_release`), the kept release for an unreachable server, and the
  recovery release in `Finishing` use `lost_state` too, so cancel, timeout and
  failure take the same path as recovery.
- Test: `a_failed_timed_out_or_canceled_job_releases_into_the_dispatched_from_state`
  in `crates/autobahn-client/tests/supervisor.rs` covers failed, timed out and
  canceled from `review`, `blocked` and `ready`. With `finish` releasing into
  `ready` as before, it fails for the `review` case.
- `docs/design.md` (subsection 2, "Release rule") and
  `plugins/autobahn-skills/skills/delegate/SKILL.md` step 6 state the rule.

## Decisions

- A job whose worker never started (failed dispatch or start, cancel or signal
  while queued or starting) keeps `release_state`, which restores `backlog`.
  No worker output exists, so the task goes back where it was. The tech lead's
  decision (2026-12-02) named the failure, timeout and cancel outcomes; I read
  it as covering jobs with a worker. Reopen if `backlog` should become
  `ready` there too.

## Not changed

A supervisor signalled before its worker starts and then lost is recovered as if
the worker had run (AB-52, recorded in the AB-48 entry).
