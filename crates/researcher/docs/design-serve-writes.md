# Design: every timer writer writes through `serve`

Status: implemented, 2026-12-18 (AB-1530), revised after review: tasks 1
(AB-1624), 2 (AB-1625), 3 (AB-1626), 4 (AB-1627), 5 (AB-1628) and 6 (AB-1629)
are merged. The code is split into the tasks under "Implementation tasks". This
design extends [design-write-api.md](design-write-api.md) (AB-565), which moved
only the judge's verdicts, and replaces that doc's fallback rule ("When `serve`
is down") and its "Upgrades" table. The socket, its path, its mode, the `serve`
lock and `serve --read-only` stay as that doc describes them.

Tasks 1 and 2 ship in researcher 0.9.7 (autobahn 0.1.32), and tasks 3 to 6 in
researcher 0.9.8 (autobahn 0.1.33). 0.9.6, with protocol version 1 and the
AB-565 judge, was released in autobahn 0.1.31, so version 1 judges and a
version 1 `serve` are deployed.

## Why

On 2026-12-18 the daily run's `match judge` exited with
`Error: database is locked (Error code 5)` at 10,800 of 16,762 pairs, and
the hourly `match feedback` failed with the same error at 10:01 UTC. During
the daily failure, writes in three separate SQLite databases on the
research VM stalled at once for 8 to 32 s (15:02:40 to 15:04:33 UTC). Every
writer waits at most 30 s for the lock (`Db::open` sets `busy_timeout`), so
a stall over 30 s is an error in whichever process was waiting.

The VM ran a judge without the AB-565 change, so each verdict was its own
transaction, and the judge also updates its `runs` row every 100 pairs
(`judge.rs`, `update_progress(...).map_err(stop_on_error)?`). 10,800 is a
multiple of 100, so the failing write may have been that progress update or
the verdict before it; the log line does not say which.

These failures do not meet the reopen conditions of the AB-565 doc ("the
busy-error counts ... show errors from one of them"): those are about
errors counted after AB-565 ships, and neither failing process had it. The
reason for this design is the owner's decision of 2026-12-18:

- `serve` becomes the only writer for every command a timer runs: the daily
  run, a backfill judge, `match post` and `match feedback`. Several of them
  must be able to run at once, such as the daily run alongside a November
  backfill judge, without lock errors.
- Only the hand-run `mirror index`, `mirror fetch` and `mirror extract` stay
  direct, with the schema migration in `Db::open`.

What this design does and does not fix. Three databases stalling at the
same moment points at a cause below SQLite, such as the disk, rather than at
contention between our writers. That is an inference from the timestamps;
nothing measured it. A single writer does not make the disk faster. What it
changes is where a stall lands: the timer commands no longer wait on the
SQLite lock, so a stall shows as a slow reply from `serve`, which the client
retries (see "The retry rule"), instead of `database is locked` in the
client. The stalls themselves are handled separately, not by this design.

## Every writer, and which move

| Writer | When | Tables written | Moves? |
| --- | --- | --- | --- |
| `match judge` verdicts | daily run, retry run, backfill, by hand | `judgements` | yes (AB-565; retry rule changes here) |
| `match judge` run row | same; start, every 100 pairs, finish | `runs` | yes |
| `fetch` (OAI-PMH, RSS, Atom, stream pull) | daily run, retry run, by hand | `papers` (and `papers_seq` through its triggers), `paper_categories`, `harvests`, `harvest_subsets`, `oai_sets`, `stream_cursors` | yes |
| `match digest` | daily run, backfill | `digested` | yes |
| `match post` | every 2 minutes (`researcher-post.timer`), daily run | `posted` | yes |
| `match feedback` | hourly (`researcher-feedback.timer`), daily run | `feedback` | yes |
| `run start`, `run finish` | daily run (`daily.sh`) | `runs` | yes |
| `mirror index`, `mirror fetch`, `mirror extract` | by hand | `gcs_objects`, `gcs_prefixes`, `pdfs`, `texts`, `papers`, `runs` | no |
| `Db::open` | every command that opens the database, except `serve` | schema migration, `judgements_flags` index | no |
| `serve` | always | every table above but the `mirror` ones | becomes the only writer of the timer commands |

Two cells differ from the AB-565 table, which listed `runs` under `fetch`
and `posted` under `feedback`. No `fetch` code path calls `runs::start`
(its callers are `judge.rs`, `mirror.rs` and the `run` command in
`main.rs`), and `run_feedback` in `post.rs` only reads `posted`; its one
write is the `feedback` insert in `record`. The daily run's `runs` row comes
from `run start daily` in `daily.sh`.

`Db::open` stays direct: the migration must run in the first command that
opens the database (design-write-api.md, "Upgrades"). After the migration
it runs `CREATE INDEX IF NOT EXISTS judgements_flags` on every open
(`create_flags_index`); its doc comment in `db.rs` says an existing index
costs no write lock, and a failure there is a warning. Every open also runs
`PRAGMA journal_mode=WAL`, whose error is fatal; on a database already in
WAL mode it changes nothing. `daily.sh` opens the database about 8 times a
run (`run start`, `fetch`, `missing`, the judge, the digest, feedback,
post, `run finish`), so these are the direct touches left in a timer run.

### Operations each writer needs

Each write operation is one request and one transaction in `serve`.
"Reply" is the `result` object of an `ok` reply (see "Protocol"). Times are
sent by the client, so writing the same request twice stores the same
values.

Judge (`judge.rs`, `write.rs`):

| Operation | Arguments | Reply | Today |
| --- | --- | --- | --- |
| `judgements.upsert` | `rows`: up to 1,000 `VerdictRow` | `written`: rows sent, counting a row whose pair already had a verdict, which is kept (see "Two verdicts for one pair") | `write::upsert` |
| `runs.start` | `kind`, `done`, `total`, `url`, `at` | `id`: the new `runs` row id | `runs::start` |
| `runs.progress` | `id`, `done`, `total`, `at` | `changed`: 0 or 1 | `runs::update_progress` |
| `runs.finish` | `id`, `done`, `total`, `status`, `at` | `changed`: 1; no such row is `invalid` | `runs::finish` |
| `claims.take`, `claims.release` | see "Judge claims" | see there | `mirror::lock_runs(.., "judge")` |

`run start` and `run finish` (`main.rs`, called by `daily.sh`) use
`runs.start` and `runs.finish`; `run start` prints the `id` from the reply,
as it prints the row id today.

Fetch (`harvest.rs`, `rss_fetch.rs`, `atom_fetch.rs`, `stream.rs`,
`db.rs`):

| Operation | Arguments | Reply | Today |
| --- | --- | --- | --- |
| `papers.upsert_records` | `records`: OAI-PMH records, `at` | `written` | `Db::upsert_records` |
| `papers.upsert` | `papers`: `PaperUpsert` rows, `at` | `written` | `Db::upsert_papers` |
| `harvests.put` | `set`, `subset` (or null), `day`, `records`, `skipped`, `as_of` (or null), `error` (or null), `at` | `attempts`: the row's count after the write | `Db::put_harvest` (and `record_harvest`, `record_incomplete`) |
| `harvests.not_attempted` | `sets`, `days`, `error`, `at` | `inserted` | `Db::record_not_attempted` |
| `oai_sets.replace` | `base_url`, `sets`, `at` | `written` | `Db::store_listed_sets` |
| `stream.apply` | `source`, `papers`: stream `Paper` rows, `end` (or null), `at` | `written` | `stream::apply_page` (which stamps `pulled_at` with its own clock today) |
| `stream.forget` | `source` | `removed`: bool | `stream::forget_cursor` (`fetch --restart`) |

Digest (`digest.rs`):

| Operation | Arguments | Reply | Today |
| --- | --- | --- | --- |
| `digested.record` | `digest`: its name, `rows`: `paper_id`, `profile`, `verdict`, at most 20,000 | `written` | `digest::insert` |

Post (`post.rs`, `run_post`):

| Operation | Arguments | Reply | Today |
| --- | --- | --- | --- |
| `posted.insert` | `paper_id`, `profile`, `verdict`, `prompt`, `posted_at` | `inserted`: true and `same`: false, or `inserted`: false and `same`: true if an identical row was there; a different row is `conflict` | `insert_row` |
| `posted.stamp` | `paper_id`, `profile`, `posted_at` | `changed` | `stamp` |
| `posted.prepare` | `paper_id`, `profile`, `verdict`, `prompt`, `posted_at` | `changed`; the row becomes kind `flag` | the update in `create` before `create_task` |
| `posted.set_task_ref` | `paper_id`, `profile`, `task_ref`, `verdict` | `changed`; a `task_ref` already on another pair is `conflict` | `set_task_ref` |
| `posted.link` | `paper_id`, `profile`, `link_of`, `verdict`, `prompt`, `posted_at` | `changed`: the pair's row, if its `task_ref` is NULL, becomes kind `link:<link_of>` | `link` in `Linking::to`, from `create` |
| `posted.raise` | `paper_id`, `profile` | `changed` | the update in `raise` |

Feedback (`post.rs`, `run_feedback`):

| Operation | Arguments | Reply | Today |
| --- | --- | --- | --- |
| `feedback.record` | `paper_id`, `profile`, `source`, `answer`, `reason`, `task_ref`, `answered_at` | `inserted`: bool, `same`: bool, as for `posted.insert`; a different row for the `task_ref` is `conflict` | `record` |
| `feedback.revise` | `task_ref`, `source`, `answer` (`relevant` or `not-relevant`), `reason`, `answered_at` | `changed`: the row read from the task gets these values; 0 if the task has none (a web answer or a `missing` row is not changed) | `revise`, from `read_revisions` |

Each write operation is one function taking a `&mut Db` (or a transaction
on it) and its arguments. `serve` calls it on its write connection and the
direct path calls it on the command's own connection, so the SQL exists
once. The fetch operations' wire rows are new structs in `write.rs` that
carry the columns, not the parser types (`oai::Record`, `stream::Paper`),
so a parser change does not change the protocol.

`posted.insert` keeps today's meaning: the row is what stops a second task
for the pair, so a row already there is `conflict` and the client does not
call `create_task`. The one exception is a row identical to the request
(`task_ref` NULL and the same `verdict`, `prompt` and `posted_at`): that is
this request written before, its reply lost, and `serve` answers `ok` with
`same: true`. Two post runs cannot write the same row in the same second:
both hold `<db>.post-lock`. `feedback.record` treats the unique
`feedback_task` index the same way.

### The digest's rows and files

`digested.record` is the one write whose rows must land all or none,
because a digest's files and its rows must agree. Today the digest inserts
in a `BEGIN IMMEDIATE` transaction, writes its files, then commits, and
removes the files if anything fails (`digest::run`). Through `serve` it
writes its files, then sends the rows in one request:

- `ok`: done.
- A definite refusal (`invalid`, `storage`, or a direct write after
  `schema`, `protocol` or no `serve` that fails): the files are removed,
  but only if no earlier attempt of the same request had an unknown
  outcome: after the request was sent, no reply within the reply timeout,
  the connection closed, a reply that cannot be read, or an `ok` with no
  result. Such an attempt may still commit in `serve`, so its files are
  kept.
- Retries used up: the outcome is unknown. The files are kept and
  `match digest` exits with an error that says so. If the rows did not
  land, the next digest reports those flags again; a flag reported twice is
  better than a flag recorded as reported that is in no file.

"Retries used up" here means at least one attempt had an unknown outcome.
If every attempt was refused unwritten (`database`), nothing was recorded:
that is a definite refusal, and the files are removed. `pending` is not a
refusal; it only follows an attempt whose outcome is unknown.

`digested.record` is exempt from `MAX_ROWS` and from the client's split at
1,000 rows or 1 MiB (see "Limits"); its own cap is 20,000 rows, about
2 MiB of JSON, under `MAX_LINE`. A larger digest fails before it writes any
file, with an error that says to run that one digest with
`RESEARCHER_WRITES=direct`. A digest that large means weeks of flags
unreported; it is rare enough to handle by hand.

## Protocol

Protocol version 2. One JSON object per line in each direction. A write
connection carries one request, as in version 1; a claims connection
carries the judge's `claims.*` requests for its whole run (see "Judge
claims"). `handle` in `write.rs` already reads requests in a loop until the
connection closes.

Request:

```json
{"v": 2, "schema": 12, "id": "6f1c0e5a9b3d4e7f8a2b1c0d9e8f7a6b",
 "op": "runs.start",
 "args": {"kind": "judge", "done": 0, "total": 16762,
          "url": "http://127.0.0.1:8090/v1", "at": "2026-12-18T12:00:00Z"},
 "judgements": []}
```

- `op` names one operation from the tables above; its message type is the
  `args` object listed there, and its `ok` reply is the `result` listed
  there.
- `id` is 128 random bits in hex, made once per request by the client (a
  split write has one per chunk) and sent unchanged on every retry of that
  request (see "Replays").
- `judgements` is always present, empty except in a version 1 request. A
  version 1 `serve` requires the field to parse a request; with it, the
  request parses, and that `serve` answers its version check:
  `invalid`, `protocol version 2, not 1`. Without it, it answers
  `not a request: missing field`, which says nothing about versions.
- `schema` is the client's `SCHEMA_VERSION`, checked as in version 1.

Reply: `{"ok": true, "result": {...}}`, or
`{"ok": false, "kind": "...", "error": "..."}` with `kind` one of:

| `kind` | Meaning | Client |
| --- | --- | --- |
| `database` | `serve` did not write, and a later try may: busy or locked past its busy timeout, or `serve` stopping | retry |
| `pending` | an earlier attempt with this `id` is still being written | retry |
| `schema` | the request's, `serve`'s or the database's schema version differ | write directly |
| `protocol` | `serve` does not know `v` or `op` | write directly |
| `invalid` | the request is malformed, a row fails a check or a constraint, or `runs.finish` names a missing id | fail the write |
| `conflict` | the operation's own refusal (`posted.insert`, `posted.set_task_ref`, `feedback.record`) | the caller decides, as for the SQLite constraint error today |
| `storage` | the database cannot be written until someone acts: disk full, I/O error, corrupt, read-only | fail the write |
| any other | a kind a later `serve` added | fail the write |

A version 2 `serve` still answers a version 1 request, a `judgements` batch
from a 0.9.6 judge, as version 1 does, with the version 1 reply
(`{"ok": true, "written": n}`) and version 1's error kinds.

### How `serve` maps errors

Version 1 answers every write error `database` (`answer` in `write.rs`,
the `Err(e)` arm after the write), so an error that always recurs would be
retried for 10 minutes. Version 2 maps by the SQLite primary result code of
the failed statement or commit:

| Error | `kind` | Why |
| --- | --- | --- |
| `SQLITE_BUSY`, `SQLITE_LOCKED` | `database` | another connection holds the lock; it passes |
| `SQLITE_PROTOCOL` | `database` | SQLite gave up retrying a WAL lock race; a later try takes it |
| `serve` stopping | `database` | nothing was written; a retry can be |
| `SQLITE_CONSTRAINT` | `conflict` for the three operations above when it is their own unique index, else `invalid` | the same rows fail the same way every time |
| `SQLITE_MISMATCH`, `SQLITE_TOOBIG`, `SQLITE_RANGE`, a row that fails `serve`'s checks | `invalid` | as above |
| `SQLITE_FULL` | `storage` | recurs until space is freed; retrying holds the client for 10 minutes and writes nothing |
| `SQLITE_IOERR` (every extended code) | `storage` | on a local disk an I/O error is a device or filesystem fault, not a wait; the 2026-12-18 stalls were slow, not errors |
| `SQLITE_CORRUPT`, `SQLITE_NOTADB`, `SQLITE_READONLY`, `SQLITE_CANTOPEN` | `storage` | needs an operator |
| any other error | `storage` | unknown errors are not retried blind |

A `storage` refusal is logged by `serve` at error level. `serve` keeps
running and tries the next request, so it recovers when the cause is
fixed, without a restart. The client does not write directly after
`storage`: its own connection is on the same disk. Reopen the
`SQLITE_IOERR` row if `serve`'s log shows I/O errors that cleared within a
minute.

### Limits

- `MAX_ROWS` stays 1,000 rows per request, for every operation but
  `digested.record`, and `MAX_LINE` stays 4 MiB.
- The client splits a write over 1,000 rows, or whose JSON is over 1 MiB,
  into several requests, each in its own transaction and with its own
  `id`. It splits also when no `serve` listens and each request is written
  directly; only with `RESEARCHER_WRITES=direct` is each call one
  transaction. 1 MiB leaves room under `MAX_LINE` for a row whose author
  list runs to tens of kilobytes. The client does not send a request over
  `MAX_LINE`: `serve` answers `invalid` and closes after `MAX_LINE` bytes,
  and a client still sending then sees a closed connection, which it
  retries for `RETRY_FOR`. Such a write fails at once, or is written
  directly if no `serve` listens.
- `oai_sets.replace` is never split: the old list is deleted and the new
  one inserted in one transaction. arXiv lists a few hundred sets, far
  under `MAX_LINE`. `harvests.not_attempted` is split so that no request
  names more than 1,000 set days.
- Splitting is safe because every row operation is an upsert, and each
  writer writes its completion record after its rows, as today: a page's
  `harvests` row after its `papers` (`harvest.rs`, `rss_fetch.rs`). The
  stream pull's cursor goes only in the last chunk's `end`, so the cursor
  moves after every paper of the page is written. A stream page can hold up
  to 10,000 papers (`stream::MAX_LIMIT`); an RSS day goes in one
  `upsert_papers` call today. A fetch killed between chunks leaves papers
  with no harvest row or cursor, which the next fetch writes again.
- A `stream.apply` has no guard against a request that lands late. If `serve`
  stalls for longer than `RETRY_FOR` with a pull's request queued, the pull
  fails; a second pull during the stall can then write a newer copy of a paper
  and a later cursor. Should `serve` grant the first pull's request after the
  second's, the older copy replaces the newer one. If that request was its
  page's last, the cursor goes back with it, and the next pull writes the newer
  copy again. If it was an earlier one, it carries no cursor: the cursor stays
  past the paper, and the older copy stays until the producer changes that paper
  again. It needs a stall of over 10 minutes, a second fetch during it, and
  writes granted out of order. Ruled out in AB-1628: a guard is not built. It
  would have to be on every request of a page, such as the cursor that page
  started from, refused when the stored one differs; the pull's own starting
  cursor would refuse every page after its first. Reopen if a pulled paper
  differs from the producer's while the cursor is past it.
- `digested.record` is never split and takes up to 20,000 rows; see "The
  digest's rows and files".
- `MAX_CONNECTIONS` goes from 8 to 32. A write connection is short-lived,
  but during a stall each waiting write holds one. A claims connection lasts
  a judge run and counts against the 32; a few judges run at once, so most
  stay free for writes. A connection over the limit is closed, which the
  client retries.
- A `claims.take` carries one slice, at most 512 pairs (see "Judge
  claims"); `serve` refuses one over 512 with `invalid`. Its request is
  under 64 KiB. Its reply lists indexes into the slice, at most 512 of
  them, about 2 KiB, well inside the 64 KiB the client reads
  (`.take(64 * 1024)` in `send`). The slice, not the number of profiles,
  bounds it: a take for a whole 500-paper chunk would have passed 64 KiB at
  about 26 profiles.

## The retry rule

This replaces design-write-api.md "When `serve` is down" for every writer
in the table, the judge included. The judge no longer switches to direct
writes for the rest of its run after one refused batch (the `fell_back`
state `Writer` in `src/write.rs` had before task 2).

Each write is decided on its own. Nothing is remembered from one write to
the next, so a `serve` that comes back during a run takes the next write.

| Outcome of an attempt | Class | Action |
| --- | --- | --- |
| reply `ok` | done | |
| connect: `NotFound` (no socket file), `ConnectionRefused` (a socket left by a killed `serve`), or `InvalidInput` (a socket path too long for `sockaddr_un`) | no `serve` listening | write this request directly |
| reply `database` or `pending` | transient | wait, retry with the same `id` |
| no reply within `REPLY_TIMEOUT` (60 s), the connection closed or reset before a reply | transient | wait, retry with the same `id` |
| reply `schema` or `protocol`, or `invalid` whose `error` starts `protocol version` (a version 1 `serve`) | `serve` cannot take it | write this request directly; warn once per run, naming `researcher-serve` |
| reply `invalid`, `storage` or an unknown kind, a malformed reply, any other connect error (`EACCES`) | permanent | the write fails |
| reply `conflict` | operation's answer | returned to the caller |

A path too long to bind means no `serve` can listen on it. `Listener::start`
binds `<socket>.<pid>` and renames it (`bind_private`), so a path within a
few bytes of the limit also fails there; `serve` then warns and runs with
no write socket, and clients find `NotFound`. For a path too long to
connect, `UnixStream::connect` returns `InvalidInput`, which the client
treats as no `serve` listening.

`REPLY_TIMEOUT` bounds the send and the reply together. The connect is a plain
`UnixStream::connect`: `serve` accepts within 50 ms (`ACCEPT_POLL`) and hands
each connection to its own thread, so the listen backlog does not fill while
`serve` runs. If `serve` is frozen long enough to fill it, a connect blocks
until `serve` resumes or is killed; the units' `TimeoutStartSec` bounds the
timer commands.

The wait: 0.5 s before the first retry, doubling to at most 30 s. No attempt
starts once `RETRY_FOR` has passed since the first, and the write fails with
the last error. A wait that would pass `RETRY_FOR` is cut to the time left,
so the last attempt starts as `RETRY_FOR` ends. (Tasks 2 and 3 stopped
instead when the next wait would pass it, which ended a write up to one
wait early, and a short `RETRY_FOR` with uncapped doubling at about half;
task 4 changed `write::send`.) An attempt started just before that can
take `REPLY_TIMEOUT` more, so one write takes at most `RETRY_FOR` plus 60 s.

`RETRY_FOR` per writer:

| Writer | `RETRY_FOR` | Why |
| --- | --- | --- |
| judge verdicts, judge `runs.start`, `runs.finish` | 10 min | a failure ends a run of hours; the 2026-12-18 stalls lasted at most 32 s |
| judge `runs.progress` | no retry | the next update, 100 pairs later, carries the count |
| judge `claims.*` | see "Judge claims" | |
| `fetch`, `digest`, `run start`, `run finish` | 10 min | the daily service allows 23 h |
| `match feedback` | 10 min for the run | the unit allows 30 min |
| `match post`, all writes but `posted.set_task_ref` | until `POST_DEADLINE`, 3 min after the process starts | the unit allows 10 min and the timer starts a run every 2 min |
| `match post`, `posted.set_task_ref` | 180 s for each write (`REF_RETRY_FOR`), past the deadline too | `create_task` has already run |

In `match feedback`, `RETRY_FOR` is a budget for the whole run, not for each
write. All time spent in writes counts against it: every attempt, including
writes that succeed, and every wait between attempts. Once the budget is
spent, the run stops before it reads the next task, and exits with an
error.
Otherwise a `serve` that never answers would cost a run minutes for each
task it read.

`match post` has a deadline instead, `POST_DEADLINE`, 3 min after the process
starts (an `Instant` taken first thing in `main`, so opening the database,
the post lock and loading profiles count): no pair starts after it, and no
write but `posted.set_task_ref` starts an attempt after it. It bounds a run
of slow autobahn calls as well as one of slow writes, so it applies on the
direct path too. It runs on `Instant`, not on `run_post`'s injectable
`clock`, which keeps stamping rows; tests shorten it through a `PostPlan`
field.

`posted.set_task_ref` is the exception. It is written after `create_task`
has made the task, so a refusal there leaves a task with no ref, and the
recovery path in a later run finds it by title and link or, if it was
retitled or relabelled, creates a duplicate. It keeps today's 180 s of its
own (`REF_RETRY_FOR` in `post.rs`, used by `set_task_ref` through
`retry_busy`), counted from its first attempt, even past the deadline. On
the direct path (no `serve`) `set_task_ref` keeps `retry_busy`. The 180 s is
one allowance: a write that turns direct partway gives `retry_busy` only
what is left of it.

The unit's `TimeoutStartSec` is 10 min (`researcher-post.service`). The
bound, with each attempt at most 60 s and each autobahn call at most 60 s
(`TIMEOUT` in `autobahn.rs`):

- A pair that creates a task: its `posted.insert` and `posted.prepare`
  attempts start by 3:00 and end by 4:00; `create_task` ends by 5:00;
  `posted.set_task_ref` ends by 5:00 + 180 s + 60 s = 9:00.
- A pair recovered by `find`: `posted.stamp` ends by 4:00, `search_tasks`
  by 5:00, `posted.set_task_ref` by 9:00. If nothing is found, the
  `posted.prepare` before a new `create_task` cannot start after 3:00, so a
  late pair does not reach `create_task`.
- A raise: `posted.stamp` by 4:00, at most three autobahn calls by 7:00;
  `posted.raise` cannot start after 3:00, so a late raise leaves the row
  unchanged and the next run finds the task already at priority 2.

So no run can be cut by the unit between `create_task` and
`set_task_ref`, with one exception. An attempt that ends in `protocol` or
`schema`, from a `serve` not yet restarted after an upgrade, is followed by a
direct write, which can wait the 30 s busy timeout as well. If that happens to
both a late `posted.prepare` and the last `posted.set_task_ref`, the run ends
near 10:00 and may be cut before the ref is written; a later run then finds
the task by its title and link. The 1 min left covers `post.sh` before the
binary starts, including its `instance get post-from`, whose own database
open can wait up to the 30 s busy timeout.

Reaching the deadline is not a failure: the run prints how many pairs it left,
does not set `stopped`, and exits 0 unless a pair failed. A pair whose next
write the deadline stopped counts as left, not failed. The next timer run
posts the pairs not started, 2 minutes later, or the next daily run if they
are over 7 days old, which the timer skips (`--skip-old`). A pair already
inserted or stamped is tried again once its row is 30 minutes old
(`RETRY_AFTER`).

`match feedback` needs no deadline: each task's answer is one write, and a
run the unit stops leaves its unread tasks to the next run.

Direct writes remain only when no `serve` is listening, as the owner
decided, with one exception the lead decided on 2026-12-18: a `serve` that
answers `schema` or `protocol` is listening but can never take that write,
because it was built for another schema or protocol, and waiting does not
change that until it is restarted. Such a write goes directly. Failing
instead would stop every timer command between an upgrade and the restart
of `researcher-serve`; the package restarts it on upgrade from the release
that ships this change (see "Upgrades"), so the window is the upgrade
itself.

A `serve` that accepts connections and never answers costs each write
`RETRY_FOR`, and the write then fails.

What a failed write does is what a failed direct write does today:

| Writer | A write that fails after its retries |
| --- | --- |
| judge verdicts | the run stops its workers and ends with the error; its buffered verdicts are lost and judged again next run |
| judge `runs.progress` | a warning; the run goes on (today it ends the run) |
| judge `runs.start` | the run ends before its first request, as today |
| judge `runs.finish` | the run ends with the error |
| `run start daily` | `daily.sh` goes on without a run row, as today |
| `fetch` | `fetch` fails at the first write whose retries run out: the OAI-PMH and Atom walks stop there, and the rows written after it get one attempt each. `daily.sh` logs it and goes on to the judge, as today. An OAI-PMH page write that retries more than 5 min also trips `MAX_PAGE_LAG` (`harvest.rs`): the day is recorded incomplete and fetched again by the next run |
| `digest` | see "The digest's rows and files" |
| `match post` | the pair counts as failed and is tried again by a later run |
| `match feedback` | the task counts as failed and is read again next run |

After one judge write has used up its retries, the run spends no more time
on a `serve` it now knows to be stalled. The flush when `run_jobs` returns
(`judge.rs`) is not sent again for the buffer that just failed, and the
`runs.finish` with `failed` that follows is one attempt with no retry. So a
hung `serve` costs the run one `RETRY_FOR`, not three. A run that ends
`failed` for another reason, such as failed model requests, sends
`runs.finish` with the normal 10 min `RETRY_FOR`.

While a judge write is retrying, the judge's main thread waits, its workers
finish their current request and block on the bounded channel, and judging
resumes when the write succeeds. The judge keeps batching at 64 rows or
5 s whether a batch goes through `serve` or directly; a batch written
directly is one transaction. `--writes direct` still writes one verdict per
transaction.

Each command prints at the end of a run how many writes went through
`serve`, how many directly and how many retries it made.

### Replays

A retry can reach `serve` while the first attempt is still being written, or
after it was written, when the reply was lost or came after
`REPLY_TIMEOUT`. `serve` keeps the `id` of each write request in memory:

- The `id` is looked up and marked in progress in one step, under one lock,
  before its thread waits for the write connection. A retry that finds the
  mark is answered `pending` at once.
- An `id` answered `ok` or `conflict` keeps its reply for 15 minutes. A retry
  gets that reply and nothing is written again.
- Any other answer clears the `id`, and so does a write that panics: nothing
  was written, so a retry is written as new. Storing refusals would answer
  every retry with the same refusal.

`claims.*` requests carry no `id` and are not cached; each is idempotent
for its connection (see "Judge claims").

The cache is in memory, so a `serve` restarted between writing a request
and the client's retry writes it again; so does a direct write after an
attempt that timed out against a `serve` that then went away. For each
operation:

| Operation | Written twice |
| --- | --- |
| `judgements.upsert`, `digested.record`, `oai_sets.replace`, `runs.progress`, `runs.finish`, `posted.stamp`, `posted.prepare`, `posted.set_task_ref`, `posted.raise`, `harvests.not_attempted` | same values; no effect |
| `papers.upsert_records`, `papers.upsert`, `stream.apply` | same values, but the `papers_seq_update` trigger (`db.rs`) gives each updated paper a new `seq`, so stream consumers pull those papers again |
| `posted.insert`, `feedback.record` | answered `same: true`; no effect |
| `stream.forget` | the second answers `removed: false`; no effect |
| `harvests.put` | `attempts` counts one more; it chooses the parameter order of the next cached-empty retry (`harvest.rs`), so one order is skipped |
| `runs.start` | a second `running` row that is never finished; the runs page shows it stale once its kind's threshold passes (`runs::is_stale`) |

Ruled out: a durable request log, a table written in the same transaction as
each request. It closes the two gaps above but raises `SCHEMA_VERSION`,
which turns the `serve` path off for any `serve` not restarted after the
upgrade. Reopen if orphan `runs` rows or double-counted attempts show up in
practice.

## When `serve` is down or restarting

- No `serve` on the host (a laptop, `serve --read-only`, the unit stopped):
  every write finds no socket and is written directly, at the cost of one
  failed `connect` per write. The first is logged at info level with the
  socket path, once per run. A judge started then takes the exclusive judge
  lock (see "No `serve` listening"). A direct write keeps today's 30 s
  busy timeout and fails as a direct write fails today: several commands
  writing directly at once during a `serve` gap can still meet
  `database is locked`.
- `serve` restarting: `serve` handles no signal, so `systemctl stop` or
  `restart` kills it and its socket file stays. Writes in the gap get
  `ConnectionRefused` and go directly; a write in flight when it stopped
  gets a closed connection and is retried. Once the new `serve` has placed
  its socket, the next write uses it. `Restart=on-failure` with
  `RestartSec=5` makes the gap about 5 s after a crash. Judges lose their
  claims connection and take their claims again from the new `serve`; see
  "The claims connection closes".
- A judge that starts during that gap does not decide its lock mode on one
  refused connect: its start probe retries `ConnectionRefused` for 60 s
  (see "No `serve` listening"). `NotFound` is immediate: no socket file
  means no `serve` has run on this database since it was last removed.
  A `serve` stopped by hand leaves its socket file, so on such a host every
  judge start waits those 60 s; a backfill there should set
  `RESEARCHER_WRITES=direct`, which skips the probe.
- A request waiting in a `serve` that is killed is not written; its client
  sees the connection close, retries, and writes directly if the socket is
  refused by then. If `serve` gains a clean stop, it must answer or drop
  every waiting request before it removes the socket: removing the socket
  first lets a client write directly while older requests of its own are
  still waiting, and they would then land after it. (`Listener::shut`
  removes the socket without joining the connection threads today.)
- `serve` crashing in a loop: writes alternate between direct (no socket)
  and retries (closed connections); none is lost. Judges go on without
  claims while they cannot take any; see "The claims connection closes".
- `serve` up but stalled: writes wait and retry up to `RETRY_FOR`, then fail
  as in the table above. Claims are answered from memory and keep working.

Apart from the judge's start probe, the timer commands never wait for a
`serve` to appear: with no socket, they write directly at once.

## How `serve` writes

`serve` keeps the mutex around its one write connection that version 1 has,
so it is already a single writer:

- The connection thread that read a request checks it, looks up its `id`
  (see "Replays"), takes the mutex and writes the request in one
  `BEGIN IMMEDIATE` transaction, after the schema checks of version 1.
  `claims.*` requests touch no table and never take the mutex, so a stalled
  commit does not hold up claims.
- A request whose client has given up is still written. That is the unknown
  outcome the digest and `match post` handle. Its retry is answered
  `pending` and closes, so a stalled write holds one connection, not one
  per retry.
- `BEGIN IMMEDIATE` waits up to the busy timeout, 30 s as now, for another
  process's lock. Once all timer writers move, the only other writers are
  `mirror` runs by hand, a migration, and a direct write when no `serve` was
  listening. Past 30 s, `serve` rolls back and answers `database`, and the
  client retries.
- A write that stalls in the storage longer than the busy timeout, as on
  2026-12-18, is not bounded by it: the busy timeout covers waiting for
  another connection's lock, not a slow `fsync` or a slow page write on
  `serve`'s own connection. The thread waits for the stalled statement or
  commit; it is not cancelled, because the rows would only be written again.
  Requests behind it wait for the mutex, and their clients retry within
  their `RETRY_FOR`. If the stall ends in an error, that error is mapped as
  in "How `serve` maps errors"; if it ends in success, the next retry gets
  the stored `ok`. A stall longer than a client's `RETRY_FOR` fails that
  client's write, though `serve` may still commit it.
- `serve` logs each write with its operation, row count, wait for the mutex,
  lock wait and commit time, at warn level when the total passes 5 s. That
  gives the figure for waits below the error threshold that AB-565's open
  question 1 asked `match post` and `match feedback` to log.

Writing several waiting requests in one transaction (group commit) is left
out: a write takes milliseconds outside a stall. Reopen if the logged waits
show requests waiting behind each other outside stalls.

## Running at once

With every timer writer going through `serve`, none of them takes the
SQLite write lock, so `database is locked` can come only from `serve`
itself (answered as `database` and retried), from a direct write when no
`serve` is listening, or from `Db::open`.

The SQLite lock is not the only lock. Before task 3, `match judge` took
`<db>.judge-lock` exclusive and failed at once if another judge held it
(`mirror::lock_runs`, called in `main.rs` before the judge opened its
plan). A November backfill judge on the instance's database therefore
made the daily judge fail with `another judge run is using this
database`, whatever path the writes took. The lock exists so two judges do
not judge the same pair at once (design-realtime.md, section 1). This
design replaces it with claims per pair, held by `serve`; see "Judge
claims". Since task 3, `judge::run_judge` takes the lock, shared or
exclusive, after its start probe.

The two ranges in the owner's example do not overlap when the daily run
sets `START`: `daily.sh` judges from the later of today minus
`WINDOW_DAYS` and `START`, so with `START=2026-12-02` the daily judge
starts at 2 December and a November backfill ends before it. Claims are
still needed: without `START` the daily window is 60 days and covers
November, and a hand-run judge or `--labels` run can overlap either.

`match digest` takes `<db>.digest-lock` the same way, and a backfill runs a
digest after each day (`backfill.sh`), so a backfill digest and the daily
digest can collide. A digest holds the lock for seconds, so task 4 makes
`match digest` wait for the lock instead of failing: it tries
`File::try_lock` every second for up to 10 minutes, then fails with
today's `another digest run is using this database`. 10 minutes is
generous for a run of seconds. A digest that holds the lock longer is
stuck, for example on a hung `serve` write, and the waiting digest fails
instead of queueing behind it for the rest of the daily service's 23 h.

`fetch` takes `<db>.fetch-lock` the same way (`main.rs`), so a second
`fetch` during the daily fetch fails at once. Nothing on a timer runs two
fetches at once (the retry timer runs about 6 hours after the daily one),
so this design leaves it.

`match post` and `match feedback` keep their locks and `--if-free` as they
are: a skip there is intended (exit 3).

## Judge claims

The owner asked on 2026-12-18 for a lock per paper instead of the one
judge lock; the lead's decision was claims handed out by `serve` and held
in its memory. Many judges can then run on one database, with overlapping
ranges, without judging a pair twice. No table and no schema raise: a
claim lives only as long as the connection that took it.

### Key

A claim is on a pair: (`paper_id`, `profile`, `model`, `prompt`), the
`judgements` primary key and exactly what `done` in `judge.rs` checks. A
paper alone is not enough: two judges with different models, or different
profiles, or a profile edited between their starts (a new `prompt` hash),
write different rows and do not duplicate each other's model requests, so
they must not wait on each other. Two judges whose key matches would write
the same row, and only one of them should ask the model.

### The claims connection

A judge opens one connection to `serve` at its start and keeps it open for
the run: its claims connection. Every `claims.*` request goes on it, and
`serve` drops all of a connection's claims when the connection closes.
The kernel closes a process's sockets when it exits, so the claims of a
judge that is killed, crashes or is stopped by `timeout` in `backfill.sh`
are free at once. There is no expiry, no renewal and no holder id.

- A connection whose first request is `claims.take` is a claims connection.
  `serve` does not apply `IDLE_TIMEOUT` (60 s, `write.rs`) to it: a judge
  can go minutes between takes, and a judge blocked in a write retry sends
  nothing. A write request on it is `invalid`.
- It counts against `MAX_CONNECTIONS` (32).
- Verdict and `runs.*` writes keep using a new connection per request, as
  in "The retry rule"; they do not wait behind claims.
- A paused judge (`SIGSTOP`, `Ctrl-Z`) keeps its connection and so its
  claims, and no other judge can judge those pairs until it resumes or
  exits. The others defer them and fail after `CLAIM_WAIT` if it stays
  paused (see "Pairs another judge holds").

### Operations

| Operation | Arguments | Reply |
| --- | --- | --- |
| `claims.take` | `model`, `prompts`: list of {`profile`, `prompt`}, `papers`: list of paper ids, `pairs`: list of [paper index, prompt index], at most 512 | `granted`: indexes into `pairs` now held by this connection (already held by it counts); `held`: the rest, held by another connection |
| `claims.release` | `pairs` as in `claims.take` | `released` |

Both are idempotent for their connection: a `claims.take` sent twice
grants the same pairs, and a `claims.release` of pairs not held releases
nothing. The start probe is a `claims.take` with no pairs.

A connection's first request decides what it carries. A connection that
has carried a write answers a later `claims.*` request `invalid`, as a
claims connection answers a write: a write connection is not kept open, and
claims taken on it would be dropped when it closes.

### Slices

The window path reads `CHUNK_PAPERS` (500) papers at a time
(`window_chunk`) and turns them into jobs with `pending`, which drops
pairs already judged; the `--labels` path builds its jobs from the file and
drops judged pairs with `done`. Claims are taken in slices of at most 512
of those pending pairs, in `pending`'s order:

1. Read the chunk and compute `pending`, then apply `--limit` as today.
2. Send `claims.take` for the next slice.
3. Check `done` again for the granted pairs: another judge may have
   written and released a pair between step 1 and step 2. Release those.
4. Judge the granted pairs (`run_jobs`). Keep the `held` pairs as
   deferred.
5. Flush the buffer, so the slice's verdicts are committed, then send
   `claims.release` for the slice: a written verdict makes `done` true for
   everyone, and a pair whose request failed is free for another judge to
   try.

A slice, not a chunk, because a chunk over 17 profiles is 8,500 pairs:
about 75 min at 1.9 pairs/s (the daily rate in design-realtime.md) and up
to 3.8 h at the 0.62 pairs/s that the README's 60-day estimate implies
(535,000 pairs in about 10 days). Another judge that wants those pairs
waits that long. A slice of 512 takes 4.5 to 6 min at 1.4 to 1.9 pairs/s
and about 14 min at 0.62 pairs/s. The judge's workers drain at the end of each
slice, which costs at most one request per worker per slice.

A `--labels` run takes claims for its pairs the same way, in file order.
Labels runs share the lock with claims judges: claims cover them, and a
labels run beside the daily run is a normal case.

### The claims connection closes

The judge uses its claims connection only between slices, so it notices a
close, such as a `serve` restart, at its next release or take. It finishes
the slice in hand. Until then another judge can be granted the same pairs,
which costs at most one slice of duplicate model requests; the first verdict
is kept (see "Two verdicts for one pair").

A failed `claims.release` is not retried: the judge calls `shutdown(Both)` on
the connection, which frees every claim it held, and the next take opens a
new one.

When a `claims.take` fails for any reason, the judge calls `shutdown(Both)`
on the connection, opens a new one and sends the take once more. If that
fails too, it treats the slice as granted, judges it after the `done` check
in step 3, warns once per run, and tries for claims again at the next slice.
It keeps its shared lock. While `serve` is away, judges with overlapping
ranges can judge the same pairs: duplicate requests are a better outcome than
ending a run of hours.

### Pairs another judge holds

A judge must not report success while pairs in its range are unjudged
because the judge that held them stopped without judging them. So:

1. It skips `held` pairs and goes on with the rest of its range.
2. After its range, it goes back over the deferred pairs, at most once a
   minute: drop those now `done`, send `claims.take` for the rest in
   slices, and judge what is granted, through the same steps.
3. It waits while some deferred pair is still held. A live holder judges
   and releases them slice by slice; a dead holder's claims are freed when
   its connection closes, and the next take grants them.
4. The wait ends with an error after `CLAIM_WAIT` (1 h, a constant,
   settable for tests) in which the number of deferred pairs did not fall.
   The clock restarts whenever the number falls, so a slow holder that
   finishes a slice every 14 min never fails the other run; a paused or
   hung holder does. Pairs still held then are counted as `held` in the
   report. The run finishes with status `failed` and the command exits with
   an error that names the count and says another judge holds them, as it
   does for failed requests above the tolerated residue
   (`JudgeReport::error` in `judge.rs`).
5. A run that stopped after `MAX_CONSECUTIVE_FAILURES` (10) failed requests
   (`report.stopped`) skips the wait: its model is failing, and judging the
   deferred pairs would fail too. It reports them as `held`.

The judge logs, once a minute while it waits, how many pairs it is waiting
for, and sends `runs.progress` each minute with its unchanged `done`, so
the row's `updated_at` stays fresh and the runs page does not show it
`abandoned` after `JUDGE_STALE_SECS` (30 min, `runs.rs`). The row's `total`
still counts held pairs, so the page shows the run unfinished while it
waits.

### Two verdicts for one pair

The verdict upsert today is last write wins, not idempotent between judges:
`write::upsert` ends `ON CONFLICT ... DO UPDATE`, so a second judge's
verdict for the same pair replaces the first. Under the judge lock no
second verdict could arrive, since `pending` skips judged pairs and no path
judges a judged pair again (the `--labels` path checks `done` too). With
claims, a second verdict arrives only when two judges judged one pair while
one of them had no claims.

The first verdict is kept: the upsert becomes `ON CONFLICT ... DO NOTHING`,
on the direct path and in `serve`. The first verdict may already be in a
digest or behind a posted task; a second answer from the same model and
prompt is noise from the model, not new information, and replacing it would
change the verdict `match post` raises on. A replay of the same judge's own
batch stores the same values either way. `written` stays the number of rows
sent, because a 0.9.6 judge checks it against its batch.

### No `serve` listening

Without `serve` there are no claims, and a judge needs the exclusive file
lock as today. Both kinds of judge use the same file, `<db>.judge-lock`,
with two lock modes:

- At its start, a judge opens its claims connection and sends the start
  probe. `ok` means claims work: it takes the lock shared
  (`File::try_lock_shared`) for the whole run. Shared holders do not
  exclude each other.
- `NotFound`, `schema` or `protocol`, or `invalid` whose `error` starts
  `protocol version` (a 0.9.6 `serve`): it takes the lock exclusive
  (`File::try_lock`), as today, and judges without claims.
- `ConnectionRefused`: retried with the retry rule's backoff for 60 s
  before it counts as no `serve`, so a judge that starts while `serve`
  restarts does not hold the exclusive lock for its whole run. Then it
  takes the lock exclusive.
- Another transient outcome is retried for 10 minutes; then the run fails
  before its first request. Any other `invalid`, or `storage`, fails it at
  once.
- Either lock already held in a conflicting mode is an error at once, as
  today: `another judge run is using this database`.

A judge never changes its lock mode during a run:

- `serve` starts during an exclusive run: that judge keeps the exclusive
  lock, so no claims judge can start until it ends. Its writes go through
  the new `serve`; it takes no claims, since nothing can contend with it.
- `serve` stops during a claims run: the shared lock still excludes any
  judge that would take it exclusive. Claims judges go on without claims, as
  in "The claims connection closes".
- A judge from before this change takes the lock exclusive, so it and a
  claims judge exclude each other during an upgrade.

## Upgrades

This change raises `PROTOCOL` to 2 and does not raise `SCHEMA_VERSION`.

| Case | Result |
| --- | --- |
| New client, new `serve` | version 2 |
| 0.9.6 judge, new `serve` | the version 1 batch is taken as before; it holds the judge lock exclusive, so no new judge runs beside it |
| Client older than 0.9.6, new `serve` | never connects; writes directly as before |
| New client, 0.9.6 `serve` (not restarted) | `invalid`, `protocol version 2, not 1`: written directly, one warning naming `researcher-serve`; a new judge takes the exclusive lock |
| New client, `serve` older than 0.9.6 | no socket: written directly; a new judge takes the exclusive lock |
| Later, a `SCHEMA_VERSION` raise with `serve` not restarted | `schema`: written directly, one warning |
| `serve` started on a database at an older schema | exits; systemd starts it every 5 s until a command migrates the database (design-write-api.md, "Upgrades"); writes go directly until then |
| Downgrade to 0.9.6 | 0.9.6's postinst does not restart units, so the version 2 `serve` runs until someone restarts it and answers the 0.9.6 clients' version 1 requests; after its restart, both sides speak version 1 and old judges take the lock exclusive. A new claims judge still running then gets `protocol version 2, not 1` for each take and goes on without claims |

Before task 1, units were not restarted on upgrade: `Cargo.toml` set
`restart-after-upgrade = false` for every unit, `researcher-serve`
included, so postinst did not restart `serve`. This change needs it to:
until `serve` is restarted, a new client meets the old `serve`, gets
`protocol`, and writes directly, which is the state this design removes.
So task 1 sets `restart-after-upgrade = true` for `researcher-serve` only
(cargo-deb then generates a try-restart in postinst), and nothing that
uses version 2 is released without it. With it, the version 2 path is used
from the first timer run after the upgrade instead of from the next
reboot, which answers AB-565's open question 3.

A run in flight during the upgrade keeps its old binary; if it is a 0.9.6
judge, its batches go to the new `serve` as version 1. A claims judge in
flight loses its claims in the restart and takes claims again at its next
slice (see "The claims connection closes"). If a release raises
`SCHEMA_VERSION`, the restarted `serve` exits until a command migrates the
database; the post timer runs every 2 minutes, so `serve` is back within
about 2 minutes and the writes in between go directly.

Order: install the package; its postinst restarts `serve`. Nothing else is
needed, and the order of the timers does not matter.

### The switch

`RESEARCHER_WRITES=serve|direct`, read by every command that moves; the
default is `serve`. `direct` writes as before this design, never connects,
and makes the judge take the exclusive lock. The daily, post and feedback
units read `/etc/researcher/daily.env`, so one line there turns the new
path off for them without a release. `backfill.sh` runs by hand, not from
a unit, so a backfill needs the variable in its own environment.
`RESEARCHER_JUDGE_WRITES` and `match judge --writes` stay as the judge's
names for the same switch, and win over `RESEARCHER_WRITES` for the judge.
Today `--writes` has `default_value = "serve"` (`main.rs`), so it always
has a value; task 2 makes it optional so `RESEARCHER_WRITES` can reach the
judge. `RESEARCHER_JUDGE_WRITES` and `--writes` are removed once the new
path has run a week on the VM. `RESEARCHER_WRITES` stays: it is the way to
write a digest over 20,000 rows, and to write directly while `serve` is
broken.

## Showing it works

Count over 7 days before and after, as design-write-api.md "Showing the
contention is gone" does:

```sh
grep -c 'database is locked' <log directory>/daily/*.log
journalctl -u researcher-post -u researcher-feedback --since <day> \
    | grep -c 'database is locked'
```

`serve` is left out of the count: after this change it answers a busy
database with `database` and logs it, which is expected while a `mirror`
run or a migration holds the lock. Clients log a retried refusal without
the text `database is locked`, so the count is of errors that ended a write.

Prediction: 0 after, in the daily, post and feedback logs, with at least one
day on which a backfill judge ran beside the daily run. A
`database is locked` in a timer command's log after the change refutes the
design: it means that command wrote directly while `serve` was listening,
or its open did. A direct write's failure is logged with the reason it
went direct, so one made while no `serve` was listening (a restart gap)
is told apart and does not refute it. `serve`'s per-write lines give the
wait and commit times,
and the clients' end-of-run lines give retries and direct writes.

## Implementation tasks

Each is one worker's task. Task 1 comes first; task 2 depends on it; tasks
3, 4 and 5 depend on task 2 and not on each other; task 6 goes last.
Tasks 1 and 2 ship in one release (task 1's restart without task 2's
client changes nothing, and task 2 without task 1's restart writes
directly until a reboot), a researcher version after 0.9.6. Every task
runs the gates: `cargo fmt --all -- --check`,
`cargo clippy --locked --workspace --all-targets -- -D warnings` and
`cargo test -p researcher`, and mutation-checks each new test (break the
code it covers, see it fail, restore). Every task changes `crates/*/src`, so
per `AGENTS.md` each carries its own CHANGELOG entry and its own journal
entry (or an update to this design's entry) and passes
`.autobahn/pre-handoff`.

### 1. `serve`: protocol 2 and the request-id cache

- `write.rs`, `serve` side: the version 2 request and reply, the `op`
  dispatch with `judgements.upsert`, `runs.start`, `runs.progress` and
  `runs.finish` (each one function shared with the direct path), version 1
  requests answered as before, the error mapping table, the request-id cache
  with its in-progress mark and `pending`, `MAX_CONNECTIONS` 32, the
  per-write log line.
- `Cargo.toml`: `restart-after-upgrade = true` for `researcher-serve`
  only, and the comment above `systemd-units`, which says no unit is
  started or restarted by the package. Two README sentences said the same
  (the package section and the `researcher-serve` section) and are
  corrected with it.
- The judge's `Writer` keeps sending version 1 requests (`PROTOCOL_V1`)
  until task 2 moves it to version 2, so the judge keeps writing through
  `serve` between the two tasks.
- Tests reach `serve` through `write::Settings`, passed to
  `Listener::start_with`: `busy_timeout`, and a `before_commit` hook called
  inside each write's transaction before the commit, which can hold the
  write or return an injected SQLite error. Task 3's `IDLE_TIMEOUT` setting
  goes in the same struct.

Acceptance: `cargo test -p researcher --test write` passes, with new tests
that send raw lines (`send_raw`) and each fail without the code they cover:

- each operation of this task written and answered with its `result`;
- a version 1 request (`v: 1`, a `judgements` batch) to the version 2
  `serve` is written and answered in the version 1 shape;
- the same `id` sent twice: one row in `runs`, the second reply equal to
  the first;
- a `database` refusal (a second connection holding `BEGIN IMMEDIATE`
  past a shortened busy timeout) is not cached: the retry is written;
- a write held by a test hook: a second connection with the same `id` gets
  `pending` at once; after the hook lets go, a third gets the stored `ok`,
  and the row is written once;
- a constraint failure is `invalid` and a `failing_inserts`-style trigger
  is not `database`; a full-disk error injected through a test hook is
  `storage`;
- an unknown `op` and an unknown `v` are `protocol`.

And `cargo test -p researcher --lib write` passes with a unit test of the
error mapping function: `SQLITE_BUSY`, `SQLITE_LOCKED` and
`SQLITE_PROTOCOL` give `database`, `SQLITE_IOERR` and its extended codes,
`SQLITE_FULL` and `SQLITE_CORRUPT` give `storage`.

Existing tests that change, in `tests/write.rs`:

- `a_batch_under_another_schema_is_refused_and_written_directly`: an
  unknown version is `protocol`, not `invalid`.
- `one_row_request` builds `{"v": PROTOCOL, ...}` with no `op`; once
  `PROTOCOL` is 2 it is a malformed version 2 request. It becomes an
  explicit version 1 request (`"v": 1`), and every test that sends it
  through `send_raw` keeps its assertion.

And the package check, run in rack-ci or anywhere with `cargo deb`:
`cargo deb -p researcher`, then `ar x <the .deb>` and
`tar -xf control.tar.*` in an empty directory; then
`grep -c 'researcher-serve.service' postinst` is at least 1 on the restart
line that cargo-deb generates, and `grep -E 'restart' postinst | grep -v
researcher-serve` prints nothing. `dpkg-deb` is not needed, so the
check also runs on a Mac with `cargo-deb` installed. `tests/package.sh`
needs a disposable Debian VM (`DISPOSABLE_VM=1`), so the lead runs it
before release, not the worker.

### 2. Client: the retry rule, the judge's writes and `run start`/`finish`

- `write.rs`, client side: one function that sends an operation and
  applies the retry rule, with `RETRY_FOR`, `REPLY_TIMEOUT` and the backoff
  parameters settable by tests.
- Judge: verdicts and `runs.start`/`progress`/`finish` through it; the
  `fell_back` state removed; a failed progress update is a warning; no
  retry after a write has used up its retries (see "The retry rule").
- `run start` and `run finish` through it.
- `RESEARCHER_WRITES`, with `--writes` made optional.

Acceptance: `cargo test -p researcher --test write` passes with new tests
that each fail without the code they cover:

- a `serve` that answers `database` twice and then writes: the judge stores
  every verdict through `serve` and writes nothing directly;
- a `serve` that stops partway and starts again: the batches in the gap are
  written directly and the batches after it go through `serve`;
- a reply delayed past a shortened `REPLY_TIMEOUT`: the retry with the same
  `id` gets the stored reply, and `runs` has one row for the run;
- a `serve` that accepts and never answers: the write fails after the
  shortened `RETRY_FOR` plus at most one `REPLY_TIMEOUT`, nothing was
  written directly, and `runs.finish` was tried once;
- `schema` and `protocol` replies, and a version 1 `serve`'s
  `protocol version 2, not 1`: written directly, one warning;
- `invalid` and `storage` replies: the write fails and nothing is written
  directly;
- a socket path longer than `sockaddr_un` allows: written directly, info
  level;
- a progress update that fails does not end the run, and is sent once
  (the test's `serve` counts `runs.progress` requests);
- `RESEARCHER_WRITES=direct` makes the judge write directly with no
  connect, and `--writes serve` wins over it;
- `run start` through `serve` prints the id of the row `serve` wrote.

Existing tests that change, in `tests/write.rs`:

- `a_judge_run_whose_serve_stops_partway_keeps_every_verdict`: no
  `direct_writes` bound from a fallback; batches after the gap go through
  `serve` again.
- `a_failed_write_ends_the_run_with_an_error`: the `serve` case gets
  `invalid` from the trigger and writes nothing directly.
- `a_stale_socket_file_gives_direct_writes_at_info_level`: each write
  tries `serve` again.

And `bash crates/researcher/tests/scripts.sh` passes (`daily.sh` still
parses the id `run start` prints).

As built (AB-1625): the function is `write::send`, and `write::Client`
wraps it with the direct write, the counts and the once-per-run log lines.
The timings are a `write::Retry` carried by `Target::Serve`, so the judge's
plan needs no new field. `RESEARCHER_WRITES` is read by `Writes::from_env`.
`run start` keeps stdout for the id and logs its count line on stderr,
where `daily.sh` does not parse it.

### 3. Judge claims

- `serve`: `claims.take` and `claims.release`, answered by the connection
  thread from an in-memory map keyed by pair, each claim owned by a
  connection and dropped when it closes; claims connections exempt from
  `IDLE_TIMEOUT`; the 512-pair limit. `IDLE_TIMEOUT` becomes a `Listener`
  setting so tests can shorten it.
- Judge: the claims connection and its start probe, with
  `ConnectionRefused` retried for 60 s; the shared or exclusive
  `<db>.judge-lock`; slices of 512 per chunk and per labels file, released
  after their flush; a take that fails twice judged without claims; deferred
  pairs and `CLAIM_WAIT` restarting when the deferred count falls, skipped
  after `report.stopped`, with a progress update each minute; the `held`
  count in the report and the error. The probe window and `CLAIM_WAIT` are
  fields of `JudgePlan` that tests shorten; the tests run `judge::run_judge`
  in-process, as `tests/write.rs` does today.
- `write::upsert`: `ON CONFLICT ... DO NOTHING`.
- `runs::load_slot`: `current` is the newest active row among those read,
  even when a newer row has finished. Today it stops at the newest finished
  row, so a backfill day that ends after the daily judge started hides the
  daily judge on the runs page.

Acceptance: `cargo test -p researcher --test write` passes with new tests
that each fail without the code they cover:

- two judges on one database with the same window and model, at once,
  against a fake model that counts requests: every pair judged, and no
  pair requested twice;
- the same with two different models: both judge every pair and neither
  waits;
- a holder that dies while holding a slice (the test opens its own claims
  connection, takes pairs, and closes it): a judge over the same range
  takes those pairs at its next pass, judges them and reports success;
- a holder that keeps its connection open and never judges: the second
  judge ends after a shortened `CLAIM_WAIT` with an error naming the held
  count, and its runs row is `failed`; a holder that releases a slice
  within each shortened `CLAIM_WAIT` does not fail it;
- a claims connection left idle past a shortened `IDLE_TIMEOUT` keeps its
  claims;
- `serve` restarted while two judges run: both take claims again, finish,
  and every pair is judged; a pair judged by both keeps the first verdict;
- `serve` stopped for the rest of a claims run: every pair is judged and the
  run succeeds, with one warning;
- a fake `serve` that accepts a take and never answers: after a shortened
  `REPLY_TIMEOUT` the fake reads end of file on the old connection, and the
  judge sends the take on a new one;
- a start probe answered `protocol version 2, not 1` (a fake version 1
  listener): the judge takes the lock exclusive and judges;
- no `serve`: a judge takes the lock exclusive, and a second judge started
  while it runs fails with `another judge run is using this database`; a
  claims judge running makes a no-`serve` judge fail the same way;
- a judge started against a socket that refuses for less than the
  shortened 60 s, then a `serve`: it takes the lock shared;
- a `--labels` run beside a window run over the same papers: no pair
  requested twice.

And `cargo test -p researcher --lib runs` passes with a new test of
`load_slot`: an older running row and a newer finished one fill both slots.

As built (AB-1626): the claims table and the judge's claims connection are
in `src/claims.rs` (`Table`, `probe`, `ClaimsConn`); the connection sends
with `write::exchange`, the piecewise send and reply of `write::attempt`.
`run_judge` now takes `<db>.judge-lock` itself, so tests can run two judges
in one process: `JudgePlan` gained `lock`, the database whose lock it takes
(`None` for a database in memory), and `waits`, a `ClaimWaits` with
`probe_for`, `claim_wait` and `recheck_every`, the minute between passes
over deferred pairs, which tests shorten too. The deferred pairs get their
first pass as soon as the range ends. Pairs found judged at step 3 are
released with the rest of the slice after its flush, not at once, and are
taken off the run's `total`. At the end of a window, so are the pairs
another judge finished before this run read their chunk. A run that shares a
window then finishes with `done` equal to `total`; held pairs stay in it.
A holder whose model server hangs can go over an hour without a verdict (4
tries of 600 s for each request), and fails the others as a hung one does.
`JudgeReport` gained `claims`, `deferred`, `held` and `without_claims`, and
`JudgeReport::error` gives the error `match judge` exits with.

Existing tests that change: every `JudgePlan` literal (`src/judge.rs`,
`tests/write.rs`, `tests/autobahn.rs`) gets the new fields.
`mirror::lock_runs` keeps its exclusive behaviour for its other callers. A
test that writes one pair twice through `write::upsert` and expects the
second verdict, if any is found, now expects the first.

### 4. `match post`, `match feedback` and `match digest`

- The `posted.*`, `feedback.record` and `digested.record` operations, with
  `same: true` and `conflict` as above. `create_task` is still never
  called when `posted.insert` answers `conflict`.
- `match digest` refuses over 20,000 rows before writing a file, writes its
  files, then sends `digested.record`, removes the files after a definite
  refusal only when no attempt had an unknown outcome, and keeps them
  otherwise; it waits up to 10 minutes for `<db>.digest-lock`, in a
  function next to `mirror::lock_runs` with the wait as an argument.
- Feedback's run budget of 10 min, counting all time in writes; post's
  `POST_DEADLINE` of 3 min from process start, on the direct path too, with
  exit 0 when only the deadline ended the run; both on `Instant`, as plan
  fields tests shorten; `posted.set_task_ref` with its own 180 s through
  `serve`, and `retry_busy` kept on the direct path.

Acceptance: `cargo test -p researcher --test autobahn`,
`cargo test -p researcher --lib digest` and
`cargo test -p researcher --lib mirror` pass, with new tests (in
`tests/autobahn.rs`, where the fake autobahn server is, or in a shared
`tests/common` module it is moved to) that:

- run `match post` against the fake autobahn with a write listener: every
  `posted` row is written by `serve` and no task is created twice;
- run `match post` against a listener that stops answering after
  `posted.prepare`, with a shortened `POST_DEADLINE`: the pair whose
  `create_task` ran still gets its full `set_task_ref` retry, and no other
  pair starts after the deadline;
- run `match post` with a shortened `POST_DEADLINE` already passed after
  the first pair: no pair starts after it, no `posted.prepare` is
  attempted after it, the run prints how many pairs it left, and it exits
  0;
- run `match feedback` against a listener that never answers, with a
  shortened budget: the run stops once the budget is spent;
- replay a `posted.insert` and a `feedback.record` after the `id` cache is
  cleared (a restarted listener): `same: true`, and a differing row is
  `conflict`;
- refuse `digested.record` with `invalid` and find the digest files
  removed; time it out and find the files kept and the command failed;
  time out the first attempt, refuse the retry with `invalid`, and find the
  files kept; refuse every attempt with `database` until `RETRY_FOR`
  passes, and find the files removed and the command failed;
- a digest of 20,001 rows fails with the `RESEARCHER_WRITES=direct`
  message and writes no file;
- in `src/mirror.rs`, two threads taking the digest lock with the waiting
  function: the second gets it after the first drops it; a lock held past
  a shortened wait fails with `another digest run is using this database`.

As built (AB-1627): the operations' SQL is in `post.rs` (`posted_insert`,
`posted_stamp`, `posted_prepare`, `posted_set_task_ref`, `posted_raise`,
`feedback_record`) and `digest::insert_rows`. An operation's own refusal is
the error type `write::Conflict`, which `serve` answers `conflict`.
`Client::write_or_conflict` returns a `conflict` to the caller, and
`Sent::Direct` carries `unknown_outcome`; `Client::may_have_written` says
whether a failed write may have landed, which the digest reads. `PostPlan`
gained `writes`, `deadline` (`None` for no deadline; `main` sets the
process start plus `POST_DEADLINE`) and `ref_retry_for`; `run_feedback`
takes the target and the budget as arguments. `PostReport::left` counts
pairs the deadline stopped, and `PostReport::error` is `None` when only the
deadline ended the run. A pair is stopped both before it starts and before
each write, since every pair's first action is a write. The waiting lock is
`mirror::lock_runs_waiting`. `serve` refuses a version 2 line that ends at
the connection's close with no newline, since its client may have counted
it as not sent. A digest with no flags and no `--skip-empty` writes its
file and sends no request.

Existing tests that change: the tests in `tests/autobahn.rs` that build a
`PostPlan` or call `run_feedback` (a new `writes` field or argument, set
to `Target::Direct`), and the `src/digest.rs` tests that call `run`
(`run_records_only_after_the_digest_is_written`,
`skip_empty_writes_and_records_nothing_without_flags`,
`by_profile_writes_each_profile_its_own_flags`,
`a_failed_commit_removes_the_files` and the other `run` callers), which get
the same argument; their assertions stay. The `retry_busy` test in
`post.rs` (`a_busy_write_is_retried_until_the_time_is_up`) stays, since
`retry_busy` stays on the direct path.

### 5. `fetch`

- The `papers.*`, `harvests.*`, `oai_sets.replace` and `stream.*`
  operations, the wire row structs, and the splitting at 1,000 rows or
  1 MiB, with the stream cursor in the last chunk only.

Acceptance: the existing tests pass unchanged apart from the new `writes`
field (set to `Target::Direct`):
`cargo test -p researcher --test oai --test rss --test atom_fetch
--test stream`. And `cargo test -p researcher --test write` passes with new
tests, each with a write listener on the test database, that:

- pull a stream page of 2,500 papers through `serve`: three requests, the
  cursor written by the last;
- refuse the second chunk until `RETRY_FOR` passes: the cursor has not moved
  and the next pull writes the page again;
- upsert an OAI page with an older datestamp through `serve`: the stored
  row is kept, as `Db::upsert_records` keeps it.

Existing tests that change: every test in `tests/oai.rs`, `tests/rss.rs`,
`tests/atom_fetch.rs` and `tests/stream.rs` that builds a fetch plan
(`FetchPlan`, the RSS and Atom plans, `PullPlan`) gets a `writes` field;
the tests that call `Db::upsert_records`, `Db::store_listed_sets` or
`Db::put_harvest` directly stay, since those stay the direct path.

As built (AB-1628): the wire rows are `RecordRow`, `PaperRow` and `StreamRow` in
`write.rs`, with `write::split`. The SQL of each operation is one function on a
`&Connection`: `db::upsert_record_rows`, `db::upsert_paper_rows`,
`db::put_harvest`, `db::record_not_attempted`, `db::replace_listed_sets`,
`stream::apply_rows_on` and `stream::forget_on`; the `Db` methods of the same
names, and `stream::apply_page`, wrap them in a transaction.
`fetch_write::FetchWriter` sends them, splitting unless the target is
`Target::Direct` (`RESEARCHER_WRITES=direct`), where each call is one
transaction, as before; with no `serve` listening each request is written
directly, still split. `run_fetch`, `run_atom_fetch`, `run_rss_fetch` and
`stream::pull` write through their plan's `writes`; `Harvester::harvest_day`,
`harvest_slot`, `first_page_if_empty` and `AtomHarvester::harvest_day`, which
tests call, keep their signatures and write directly. An OAI-PMH or Atom page
whose write fails leaves the day's row incomplete with the error, as a failed
direct write did; an RSS fetch writes no row. Each report carries `writes`, the
counts `fetch` logs; an OAI-PMH run that falls back to Atom, and a `fetch
--restart` with its `stream.forget`, use one writer, so a `serve` that cannot
take them is warned about once. `write::send` refuses a request over `MAX_LINE`
before sending it, for every operation. Once a write has used up its retries
(`FetchWriter::retries_used_up`), the OAI-PMH and Atom walks stop, every later
write of the run (an incomplete row, the days not attempted) gets one attempt,
and the run fails, as the judge does; a `serve` that accepts and never answers
costs a run one `RETRY_FOR`, not two for each set-day. `Db::put_harvest` writes
in an explicit transaction: `INSERT ... RETURNING` read with `query_row` in
autocommit commits when the statement is reset, and rusqlite drops that error,
so a direct fetch whose row failed to commit exited 0.

### 6. Documentation

- README: what goes through `serve`, `RESEARCHER_WRITES`, judge claims and
  the shared judge lock, the upgrade paragraph; the judge-lock text in the
  daily section (a hand run "holds the judge lock", `match judge` failing
  when another judge holds `<db>.judge-lock`) and the backfill section
  (the lock held one day at a time, and a judge failing on the lock ending
  the walk), which become false; the unit comments;
  `match judge --help` (the lock and `--writes` text in `main.rs`).
- `scripts/backfill.sh`: the header paragraph that says a judge failing on
  the lock ends the walk and that the lock is released while each day's
  digest runs. The code that ends the walk on that error stays: a judge
  with no `serve` still takes the lock exclusive and still meets it.
- `docs/design-realtime.md`, the paragraphs in sections 1 and 5 that say
  `<db>.judge-lock` keeps two judges from judging one pair, so that `record`
  updates a verdict in place only in a race the lock prevents: claims make
  the race rare, not impossible, and the first verdict is now kept.

Acceptance: `bash crates/researcher/tests/scripts.sh` and
`.autobahn/pre-handoff` pass,
`cargo run -p researcher -- match judge --help` shows the shared and
exclusive judge lock and the new `--writes` text, and every line that
`grep -n 'another judge run is using this database\|judge.lock'
crates/researcher/README.md crates/researcher/docs/design-realtime.md
crates/researcher/scripts/backfill.sh` prints is true of both lock modes
(the reviewer reads each hit).

## Open questions

None for the owner.
