---
status: shipped
opened: 2026-12-15
updated: 2026-12-15
task: AB-571
branch: task/ab-571
prs: []
---

# Stopping a post run when autobahn is unreachable

Status: shipped with this branch, as researcher 0.9.4. Task 4 of
`crates/researcher/docs/design-realtime.md`.

## Goal

A `match post` run against an autobahn that accepts connections and never
answers spent 60 seconds on each candidate until its unit's 10-minute limit.
End it after 3 consecutive pairs that fail with `CallError::Unreachable`.

## What shipped

- `run_post` and `run_feedback` (`crates/researcher/src/post.rs`) count
  consecutive `Unreachable` failures, stop at 3 and set `stopped` in their
  reports; the command exits 1. A completed pair or read task resets the
  count. Any other failure, a failed `posted` write (AB-1078) included,
  neither counts nor resets it.
- `set_task_ref` retries on `SQLITE_BUSY` for 3 minutes.
- `Projects::visible` no longer keeps an unreachable result. Kept, one failed
  search would have counted once for each later task of that project.

## Decisions

- A connection closed with no response is `Unreachable` (`CallError::send` in
  `crates/researcher/src/autobahn.rs`); it was `Transport`. Two tests in
  `crates/researcher/tests/contract.rs` stop the in-process server during a
  run. Reached directly, the stopped server refuses the next connection, which
  already counted. Behind a TCP forwarder that still accepts, every call fails
  with "connection closed before message completed", and before this change the
  run went through every candidate.
- A response cut off partway through its body stays `Transport`: the server
  had begun to answer that call.

## Ruled out

- Leaving the closed connection as `Transport` because a restart is short
  (`RestartSec=2` in `autobahn-server.service`): the forwarder case lasts as
  long as the outage. Reopen if one pair's request makes the server close the
  connection, and such pairs end runs while others would succeed.
- A stop rule for a locked database. Each failed write waits the 30-second busy
  timeout, so about 20 pairs reach the unit's 10-minute limit; the design
  records this. Reopen if post units are seen killed at the limit with
  "database is locked" warnings.

## Verification

`cargo test -p researcher` and `bash crates/researcher/tests/scripts.sh` pass.
Each new test was checked by reverting the change it guards.

## Left to do

- A failed `feedback` insert still ends a `match feedback` run.
