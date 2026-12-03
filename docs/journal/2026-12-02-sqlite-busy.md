---
status: shipped
opened: 2026-12-02
updated: 2026-12-02
task: AB-74
branch: task/ab-74
prs: [20]
---
# SQLITE_BUSY on the token `last_used_at` update under concurrent requests

Status: shipped. A 30 s busy timeout, and `last_used_at` written at most
once a minute per token.

## Goal

AB-74: `create_task` failed with `database is locked` (SQLite code 5)
while several agents used the server at once. Reproduce it in a test,
fix it, and mutation-check the test. The task named `create_task`; the
log showed the failures in `authenticate`, which every API and MCP
request runs.

## Evidence

The production server's journal (`journalctl -u autobahn-server`) on
2026-12-02, times in UTC:

- Request failures with `(code: 5) database is locked` at 19:11:04 (three
  within 0.4 s), 22:34:40 to 22:34:45 (four) and 22:42:03.
- Each failure is preceded, in the same millisecond, by a sqlx
  slow-statement warning for `UPDATE tokens SET last_used_at`, with
  `rows_affected=0` and an elapsed time of 5.006 s to 5.007 s. That is the
  5 s busy timeout the pool had (`busy_timeout(Duration::from_secs(5))` in
  `service/mod.rs`). Every failed request failed in `authenticate`, before
  reaching `create_task` or any other handler.
- The same UPDATE also succeeded after 10.8 s (22:34:42), 11.1 s and
  12.7 s (21:04). I don't know how a statement exceeded the 5 s timeout
  and still succeeded.
- `lease sweep failed ... database is locked` at 21:04:17 and 21:05:17.
- 115 slow-statement warnings that day; all of them were the token UPDATE.

What held the write lock for more than 5 s is not identified; the
slow-statement log names only the waiting statement. A lead, not
confirmed: three of the four episodes were followed within 8 s by an
attempt being recorded (`attempts.created_at`, set at the INSERT just
before commit): 21:05:17 then 21:05:22, 22:34:45 then 22:34:47 (a 1.1 MB
trajectory), 22:42:03 then 22:42:11. The 19:11:04 episode had no attempt
between 19:07:40 and 19:18:16.

## Reproduction

A first test ran 8 writers by 25 rounds of authenticate plus
`create_task` or `catch_up` against a file database. It passed on the old
code in 9 runs, so it was dropped: short write transactions never held the
lock near 5 s.

`requests_wait_out_a_long_write_lock`
(`crates/autobahn-server/tests/concurrency.rs`) opens a separate
connection, runs `BEGIN IMMEDIATE`, holds the lock for 7 s, and sends 8
requests (authenticate, then `create_task`) meanwhile. Half the tokens are
used just before, so their authenticate does not write and their
`create_task` itself waits for the lock. On the old code all 8 failed with
`database is locked`, the same error as production.

## What changed

- The busy timeout is 30 s (`BUSY_TIMEOUT`).
- `authenticate` reads `last_used_at` and writes it only when it is at
  least 60 s old (`LAST_USED_INTERVAL_MS`). Before, every request wrote it,
  and the write was the statement that waited. An UPDATE takes the write
  lock even when it changes no row, so the read comes first.
- If that write fails, `authenticate` logs a warning and returns the actor.
- docs/design.md "Docs and concurrency" states the pool, the timeout and
  the `last_used_at` interval.

## Tests and mutation checks

`last_used_is_written_at_most_once_per_interval` uses the manual clock:
the first request writes, a request 59.999 s later does not, one at 60 s
does.

| Mutation | Result |
| --- | --- |
| Old behaviour: 5 s timeout, every request writes, write errors fail the request | both tests fail; the lock test with 8 `database is locked` errors |
| 5 s timeout, new `authenticate` | lock test fails: the 4 writers whose authenticate skipped the write fail in `create_task` |
| 30 s timeout, old `authenticate` | interval test fails |
| No interval (always write) | interval test fails |
| A failed `last_used_at` write fails the request | `a_failed_last_used_write_does_not_fail_the_request` fails |

That last test makes the write fail with a trigger that raises an error on
`UPDATE OF last_used_at`.

Verification: `cargo test -p autobahn-server --test concurrency --locked`,
3 passed.

The failure recurred while this change was in review. A Codex run for
AB-73 (thread 01a23967-8032) failed at `pickup`: the server returned
HTTP 500 to autobahn-client's MCP `initialized` notification. The
server's log from 00:57:20 to 00:57:28 UTC on 2026-12-03 shows six
`database is locked` failures on the `last_used_at` UPDATE. An earlier
run (thread 01a2394e-c6b8) failed with the same client error; I did not
check the server's log for it.

The busy timeout also holds pool connections longer. In one run by the
round-1 review of PR #20, with the lock held for 7 s and 8 writers
waiting, a read-only `authenticate` sent 0.5 s later took 6.51 s, against
4.82 s with the 5 s timeout, because the waiting writers kept all 8
connections. docs/design.md states this.

## Decisions

- A longer timeout over retrying in the handlers: the timeout covers every
  statement, including the lease sweeper, with one setting. The bound is
  per statement; autobahn-client's MCP tool calls set no timeout, and its
  HTTP uploads time out at 120 s. I don't know the MCP tool timeout of
  Codex or Claude Code. Reopen if a request is seen to wait close to 30 s;
  then the long writer needs finding.
- Throttle `last_used_at` rather than drop it: `token-list` shows it and
  it is how an owner sees an idle token. A minute of staleness is enough
  for that.

## Ruled out

- `catch_up` and `create_task` contention on their own: the 8 by 25 test
  never failed. Reopen if a failure is seen with no long transaction
  holding the lock.

## Left to do

- Identify the transaction that held the lock past 5 s in production,
  starting with attempt recording (the lead above). Timing each
  `write_tx` from begin to commit and logging the slow ones would show it.
