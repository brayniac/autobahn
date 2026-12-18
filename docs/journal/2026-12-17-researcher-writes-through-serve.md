---
status: shipped
opened: 2026-12-17
updated: 2026-12-18
task: AB-565
branch: task/ab-565
prs: []
---

# researcher: the judge writes its verdicts through `serve`

## Goal

Several processes on the VM write to the instance's SQLite database: the
daily run (`fetch`, `match judge`, `match digest`), `match post` every 2
minutes and `match feedback` hourly. The judge wrote one autocommit
transaction per (paper, profile) verdict. The owner decided on 2026-12-15 to
route the judge's writes through `researcher serve` without measuring the
contention first (task AB-565).

## What shipped

- The design, `crates/researcher/docs/design-write-api.md`, written and
  reviewed by a fresh agent before any code (commits 59ae1387, 83ed9829).
  It lists every writer and moves only the judge's `judgements` rows.
- `src/write.rs`: `serve` listens on a Unix socket at `<db>.write.sock`
  (mode 0600, bound at a temporary name and renamed after the chmod) and
  writes each batch in one `BEGIN IMMEDIATE` transaction, after checking that
  the request's schema version, its own and the database's `user_version`
  are equal. One `serve` per database owns the socket, under
  `<db>.serve-lock`.
- `src/judge.rs`: the judge buffers verdicts and writes them at 64 rows, when
  the oldest is 5 seconds old, and whenever `run_jobs` returns (a stop and an
  error included). A batch `serve` does not take is written directly, and
  the rest of the run writes directly.
- `match judge --writes serve|direct` (`RESEARCHER_JUDGE_WRITES`), default
  `serve`; `direct` is the path from before. `serve --read-only` opens no
  write connection.
- The `researcher-serve.service` comment says `serve` writes; the unit
  already had `ReadWritePaths=/var/lib/researcher` and `AF_UNIX`.

## Decisions

- A Unix socket, not an HTTP route on the LAN listener. `serve --listen`
  binds the LAN address on the VM, so a loopback-peer check would need a
  second listener that any local user could reach. A socket file with mode
  0600 is reachable only by the `researcher` user. See the design,
  "Interface".
- Fall back to direct writes for the rest of the run after any failure. The
  reviewer found that retrying a hanging `serve` every 60 seconds would halve
  the judge's throughput (design review finding 4).
- `judged_at` is set by the judge when it receives a verdict, so writing a
  batch twice (a reply lost after `serve` committed) stores the same values.
- A `serve` whose write socket cannot be set up (another `serve` holds the
  lock, the database is not writable, the path is too long) serves its pages
  and logs a warning instead of failing to start. Found when
  `tests/portal.rs` `serve_command_serves_the_pages` ran `serve` on a long
  temporary path.
- The stale-socket removal was dropped: mutation M8 below showed `rename`
  already replaces a socket left by a stopped `serve`.
- One connection per batch, and `serve` closes a connection idle for 60
  seconds, so idle clients cannot hold the 8 connection slots and a judge
  never sends on a connection `serve` has closed.
- No socket file is logged at info level, not as a warning, since a backfill
  or a laptop run has no `serve` (code review finding 2).

## Review findings

The code review of 3d6cfa5f found that a failed write inside the receive
loop hung `run_judge`: the loop received from `rx` by reference, so an
early `?` left `rx` alive, the workers blocked sending to the full bounded
channel, and `thread::scope` waited on them. `main` returned the error,
because its `for … in rx` moved `rx` into the loop. Fixed by moving `rx`
into the scope closure and setting the stop flag on the error;
`a_failed_write_ends_the_run_with_an_error` covers it (M10). The same
review found `Listener::stop` could hang when the socket file was gone
(fixed by a polled accept, M12).

A second review, of 270f6a8e, found that `receive` read the batch size
once, so after a fallback the judge kept buffering 64 rows until
`run_jobs` returned, contrary to the docs. The size is now read for each
verdict, and `JudgeReport::direct_writes` lets
`a_judge_run_whose_serve_stops_partway_keeps_every_verdict` check it
(M13).

## Ruled out

- Batching in the judge with direct writes and no `serve`. It gives the same
  number of transactions with no socket, fallback or unit change. Ruled out
  by the owner's decision that the writes go through `serve`. Reopen if the
  owner prefers the simpler option (design, "Open questions" 2).
- Moving the judge's `runs` rows, `match post`, `match feedback`, `fetch`
  and `match digest`. They write a few transactions per run each. Reopen if
  the busy-error counts show errors from one of them.

## Busy-error counts

Not yet measured on the VM, before or after. The commands are in the
design, "Showing the contention is gone".

The design predicts a "before" count of 0 from the judge: it held the lock
for milliseconds per row, and another writer reports `database is locked`
only after waiting 30 seconds (`busy_timeout` in `Db::init`, src/db.rs). A
count of 0 before and after says nothing about this change. `serve` now logs
each batch's lock wait (`lock_wait_ms`), which has no "before" figure.

## Verification

`cargo test -p researcher` passed. `tests/write.rs` (10 tests) covers: a judge
run writing through `serve`; `--writes direct`; the LAN listener refusing
POST and PUT of a write request on four paths, and the socket's mode; no
`serve`; `serve` stopped partway (400 papers); a run stopped after 10
consecutive failures with 22 verdicts buffered; a batch under another
schema or protocol version; a second `serve`; a failed write ending the run
with an error, directly and through `serve`; a stop with idle connections
open and the socket file removed.

Mutations, each run against `tests/write.rs` and each seen failing:

| # | Mutation | Test that failed |
| --- | --- | --- |
| M1 | the writer never sends to `serve` | `a_judge_run_writes_its_verdicts_through_serve` |
| M2 | socket mode 0755 instead of 0600 | `the_lan_listener_refuses_a_write_and_the_socket_is_private` |
| M3 | the LAN listener accepts any method | same |
| M4 | a fallback does not write the batch | `a_judge_run_with_no_serve_keeps_every_verdict`, `a_judge_run_whose_serve_stops_partway_keeps_every_verdict` |
| M5 | no flush when `run_jobs` returns | `a_stopped_judge_run_writes_the_verdicts_it_buffered` |
| M6 | no check of the database's `user_version` | `a_batch_under_another_schema_is_refused_and_written_directly` |
| M7 | no check of the request's schema version | same |
| M8 | no removal of a stale socket | none: `rename` replaces it, so the removal was dropped |
| M9 | `hard_link` in place of `rename` | `a_second_serve_runs_without_a_write_socket` |
| M10 | `rx` borrowed, not moved, in the receive loop | `a_failed_write_ends_the_run_with_an_error` (hangs, times out at 20 s) |
| M11 | a stop does not shut open connections | `stop_closes_idle_connections_without_the_socket_file` |
| M12 | a blocking accept loop | same |
| M13 | the batch size fixed at 64 after a fallback | `a_judge_run_whose_serve_stops_partway_keeps_every_verdict` |

## Follow-ups from the review (AB-1283)

- A `serve` started on a database at an older schema version never reaches
  `Listener::start`: `stream::Server::start_with` refuses the version first
  and `serve` exits, and the unit restarts it every 5 s until the database is
  migrated. A first fix, `write::Retry`, retried `Listener::start` every 60 s;
  it answered a case that cannot happen and was removed. The README's
  upgrade paragraph now names `missing` as a cheap command that migrates.
  Ruled out: making `serve` wait for the migration; the documented upgrade
  migrates first and systemd's restart covers a missed step. Reopen if the
  owner wants `serve` to survive an unmigrated start.
- A `serve` killed without a clean stop leaves `<db>.write.sock` behind, and
  the judge got `ECONNREFUSED` and logged a warning. The judge now treats it
  like a missing socket (info level, direct writes), in `write.rs`; chosen
  over a SIGTERM handler in `serve` because it is one match arm and also
  covers SIGKILL and crashes. Test:
  `a_stale_socket_file_gives_direct_writes_at_info_level`, which fails
  without the arm.
- A process running as `researcher` can hold the 8 connection slots for 60 s
  and push the judge to direct writes for a run. No data is lost; unchanged.
- README sentence on when leftovers are written corrected for `--labels`
  runs; `serve_command_serves_the_pages` kills its child on drop.

## Left to do

- Run one daily cycle on the VM with the new path, then count busy errors
  and read `serve`'s `lock_wait_ms` lines and the judge's "verdicts written"
  line.
- After that cycle, remove `--writes direct` (the task keeps it until then).
- The owner's open questions in the design: a lock-wait log in `match post`
  and `match feedback` for a "before" figure; batching without `serve`;
  try-restarting `researcher-serve` in postinst after an upgrade.
