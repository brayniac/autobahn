# Design: every timer writer writes through `serve`

Status: proposed, 2026-12-18 (AB-1530), revised after review. Design only;
the code is split into the tasks under "Implementation tasks". It extends
[design-write-api.md](design-write-api.md) (AB-565), which moved only the
judge's verdicts, and replaces that doc's fallback rule ("When `serve` is
down") and its "Upgrades" table. The socket, its path, its mode, the
`serve` lock and `serve --read-only` stay as that doc describes them.

## Why

On 2026-12-18 the daily run's `match judge` exited with
`Error: database is locked (Error code 5)` at 10,800 of 16,762 pairs, and
the hourly `match feedback` failed with the same error at 10:01 UTC. During
the daily failure, writes in three separate SQLite databases on the
research VM stalled at once for 8 to 32 s (15:02:40 to 15:04:33 UTC). Every
writer waits at most 30 s for the lock (`Db::open` sets `busy_timeout`), so
a stall over 30 s is an error in whichever process was waiting.

The VM ran a judge without the AB-565 change (0.9.6 is not released), so
each verdict was its own transaction, and the judge also updates its `runs`
row every 100 pairs (`judge.rs`, `update_progress(...)
.map_err(stop_on_error)?`). 10,800 is a multiple of 100, so the failing
write may have been that progress update or the verdict before it; the log
line does not say which.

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
| `judgements.upsert` | `rows`: up to 1,000 `VerdictRow` | `written` | `write::upsert` |
| `runs.start` | `kind`, `done`, `total`, `url`, `at` | `id`: the new `runs` row id | `runs::start` |
| `runs.progress` | `id`, `done`, `total`, `at` | `changed`: 0 or 1 | `runs::update_progress` |
| `runs.finish` | `id`, `done`, `total`, `status`, `at` | `changed`: 1; no such row is `invalid` | `runs::finish` |
| `claims.take`, `claims.renew`, `claims.release` | see "Judge claims" | see there | `mirror::lock_runs(.., "judge")` |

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
| `digested.record` | `digest`: its name, `rows`: `paper_id`, `profile`, `verdict`; `part`, `parts`, `batch` when split | `written` (0 for a part before the last) | `digest::insert` |

`digested.record` is the one write whose rows must land all or none,
because a digest's files and its rows must agree. Today the digest inserts
in a `BEGIN IMMEDIATE` transaction, writes its files, then commits, and
removes the files if anything fails (`digest::run`). Through `serve` it
writes its files, then sends the rows (split into parts only above 20,000
rows; see "Limits"):

- `ok`: done.
- A definite refusal (`invalid` or `storage`, or a direct write after
  `schema`, `protocol` or no `serve`, that fails): nothing was recorded, so
  the files are removed, as today.
- Retries used up: the outcome is unknown, since the request may still be
  in `serve`'s writer and commit later. The files are kept and `match
  digest` exits with an error that says so. If the rows did not land, the
  next digest reports those flags again; a flag reported twice is better
  than a flag recorded as reported that is in no file.

Post (`post.rs`, `run_post`):

| Operation | Arguments | Reply | Today |
| --- | --- | --- | --- |
| `posted.insert` | `paper_id`, `profile`, `verdict`, `prompt`, `posted_at` | `inserted`: true; `same`: true if an identical row was there; a different row is `conflict` | `insert_row` |
| `posted.stamp` | `paper_id`, `profile`, `posted_at` | `changed` | `stamp` |
| `posted.prepare` | `paper_id`, `profile`, `verdict`, `prompt`, `posted_at` | `changed` | the update in `create` before `create_task` |
| `posted.set_task_ref` | `paper_id`, `profile`, `task_ref`, `verdict` | `changed`; a `task_ref` already on another pair is `conflict` | `set_task_ref` |
| `posted.raise` | `paper_id`, `profile` | `changed` | the update in `raise` |

Feedback (`post.rs`, `run_feedback`):

| Operation | Arguments | Reply | Today |
| --- | --- | --- | --- |
| `feedback.record` | `paper_id`, `profile`, `source`, `answer`, `reason`, `task_ref`, `answered_at` | `inserted`: bool, `same`: bool; a different row for the `task_ref` is `conflict` | `record` |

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

## Protocol

Protocol version 2. One JSON object per line in each direction, one request
per connection, as in version 1.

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
| `database` | `serve` did not write, and a later try may: busy or locked past its busy timeout, a request queued too long, or `serve` stopping | retry |
| `schema` | the request's, `serve`'s or the database's schema version differ | write directly |
| `protocol` | `serve` does not know `v` or `op` | write directly |
| `invalid` | the request is malformed, a row fails a check or a constraint, or `runs.finish` names a missing id | fail the write |
| `conflict` | the operation's own refusal (`posted.insert`, `posted.set_task_ref`, `feedback.record`) | the caller decides, as for the SQLite constraint error today |
| `storage` | the database cannot be written until someone acts: disk full, I/O error, corrupt, read-only | fail the write |
| any other | a kind a later `serve` added | fail the write |

### How `serve` maps errors

Version 1 answers every write error `database` (`answer` in `write.rs`,
the `Err(e)` arm after the write), so an error that always
recurs would be retried for 10 minutes. Version 2 maps by the SQLite
primary result code of the failed statement or commit:

| Error | `kind` | Why |
| --- | --- | --- |
| `SQLITE_BUSY`, `SQLITE_LOCKED` | `database` | another connection holds the lock; it passes |
| queued over 45 s, `serve` stopping | `database` | nothing was written; a retry can be |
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

A version 2 `serve` still answers a version 1 request, a `judgements` batch
from a 0.9.6 judge, exactly as version 1 does, with the version 1 reply
(`{"ok": true, "written": n}`). This matters only if 0.9.6 is released
before this change: `Cargo.toml` is at 0.9.6 and the CHANGELOG lists the
version 1 socket under Unreleased. If both ship in one release, no version 1
peer is ever deployed, task 1 drops version 1, and the "0.9.6" rows under
"Upgrades" do not arise.

### Limits

- `MAX_ROWS` stays 1,000 rows per request and `MAX_LINE` stays 4 MiB.
- The client splits a write over 1,000 rows, or whose JSON is over 1 MiB,
  into several requests, each in its own transaction and with its own
  `id`. 1 MiB leaves room under `MAX_LINE` for a row whose author list runs
  to tens of kilobytes. A single row over `MAX_LINE` is `invalid`, and the
  write fails.
- Splitting is safe because every row operation is an upsert, and each
  writer writes its completion record after its rows, as today: a page's
  `harvests` row after its `papers` (`harvest.rs`, `rss_fetch.rs`). The
  stream pull's cursor goes only in the last chunk's `end`, so the cursor
  moves after every paper of the page is written. A stream page can hold up
  to 10,000 papers (`stream::MAX_LIMIT`); an RSS day goes in one
  `upsert_papers` call today. A fetch killed between chunks leaves papers
  with no harvest row or cursor, which the next fetch writes again.
- `digested.record` is not split into transactions. Its rows are about
  100 bytes, so one request takes up to 20,000 of them. A larger digest is
  sent in parts of 20,000 rows, each its own request with its own `id`,
  carrying the same random `batch` id and its `part` and `parts`. `serve`
  holds the parts in memory and writes them all in one transaction when the
  last part arrives; the last part's reply is the write's outcome. Parts
  not completed within 15 minutes are dropped. A digest over 200,000 rows
  (20 MiB held in `serve`) is `invalid` before its files are written, and
  the error says to run that one digest with `RESEARCHER_WRITES=direct`.
  `skip_empty` and the rest of the digest are unchanged.
- `MAX_CONNECTIONS` goes from 8 to 32. Connections are short-lived, but
  during a stall each waiting client holds one: the daily judge's writer
  and its claims renewal, a backfill judge's two, a digest, post and
  feedback come to about 8. A connection over the limit is closed, which
  the client retries.
- `claims.take` takes up to 50,000 pairs (see "Judge claims"); its JSON is
  well under `MAX_LINE`.

## The retry rule

This replaces design-write-api.md "When `serve` is down" for every writer
in the table, the judge included. The judge no longer switches to direct
writes for the rest of its run after one refused batch (`Writer::write` in
`src/write.rs`, `fell_back`).

Each write is decided on its own. Nothing is remembered from one write to
the next, so a `serve` that comes back during a run takes the next write.

| Outcome of an attempt | Class | Action |
| --- | --- | --- |
| reply `ok` | done | |
| connect: `NotFound` (no socket file), `ConnectionRefused` (a socket left by a killed `serve`), or a socket path too long for `sockaddr_un` | no `serve` listening | write this request directly |
| reply `database` | transient | wait, retry with the same `id` |
| the attempt not done within `REPLY_TIMEOUT` (60 s), the connection closed or reset before a reply | transient | wait, retry with the same `id` |
| reply `schema` or `protocol`, or `invalid` whose `error` starts `protocol version` (a version 1 `serve`) | `serve` cannot take it | write this request directly; warn once per run, naming `researcher-serve` |
| reply `invalid`, `storage` or an unknown kind, a malformed reply, any other connect error (`EACCES`) | permanent | the write fails |
| reply `conflict` | operation's answer | returned to the caller |

A path too long to bind means no `serve` can listen on it: `Listener::start`
fails to bind the same path. `std`'s `UnixStream::connect` returns
`InvalidInput` for it, which today's `Writer::write` already treats as a
reason to write directly (every error but `NotFound` and
`ConnectionRefused` falls back there, with a warning). The client checks
the path length itself, before connecting, so it does not depend on that
error kind.

`REPLY_TIMEOUT` bounds the whole attempt, connect included:
`UnixStream::connect` takes no timeout, and a blocking connect to a full
listen backlog blocks, so the client connects without blocking (or on a
helper thread) and sets each read and write timeout to what is left of the
60 s.

The wait: 0.5 s before the first retry, doubling to at most 30 s, each wait
scaled by a random factor from 0.75 to 1.25 so clients that failed together
do not retry together. No attempt starts once `RETRY_FOR` has passed since
the first, and the write fails with the last error. An attempt started just
before that can take `REPLY_TIMEOUT` more, so one write takes at most
`RETRY_FOR` plus 60 s.

`RETRY_FOR` per writer:

| Writer | `RETRY_FOR` | Why |
| --- | --- | --- |
| judge verdicts, judge `runs.start`, `runs.finish` | 10 min | a failure ends a run of hours; the 2026-12-18 stalls lasted at most 32 s |
| judge `runs.progress` | no retry | the next update, 100 pairs later, carries the count |
| judge `claims.*` | see "Judge claims" | |
| `fetch`, `digest`, `run start`, `run finish` | 10 min | the daily service allows 23 h |
| `match feedback` | 10 min for the run | the unit allows 30 min |
| `match post`, all writes but `posted.set_task_ref` | 2 min for the run | the unit allows 10 min and the timer starts a run every 2 min |
| `match post`, `posted.set_task_ref` | 180 s for each write (`REF_RETRY_FOR`), whatever the run has left | `create_task` has already run |

In `match post` and `match feedback`, `RETRY_FOR` is a budget for the whole
run, not for each write: the retry time of every write in the run adds up,
and once the budget is spent, the next write that is refused fails at once
and the run stops, as it stops after 3 pairs with autobahn unreachable
(`stopped` in its report). Otherwise a `serve` that never answers would
cost a post run minutes for each of its writes per pair and systemd would
kill it at `TimeoutStartSec`.

`posted.set_task_ref` is the exception. It is written after `create_task`
has made the task, so a refusal there leaves a task with no ref, and the
recovery path in a later run finds it by title and link or, if it was
retitled or relabelled, creates a duplicate. It keeps today's 180 s of its
own (`REF_RETRY_FOR` in `post.rs`, used by `set_task_ref` through
`retry_busy`), counted from its first attempt, even when the run budget is
spent; its time counts against the budget, so the run stops after it if
the budget is gone. On the direct path (no `serve`) `set_task_ref` keeps
`retry_busy` as it is.

The bound for a post run against a `serve` that accepts and never answers:
the budget's writes end by 2 min plus one attempt (60 s); the last pair's
`create_task` is one autobahn request of at most 60 s (`TIMEOUT` in
`autobahn.rs`); its `set_task_ref` takes at most 180 s plus one attempt.
That is 8 min, inside the unit's 10 min `TimeoutStartSec` with 2 min for
the reads, the autobahn connect and opening the database. A pair whose
`posted.prepare` fails never calls `create_task`, so no pair can be cut
between `create_task` and `set_task_ref` by the budget.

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
`RETRY_FOR`, and the write then fails. Before, the judge paid one 60-second
wait and wrote directly for the rest of the run; the AB-565 review chose
that because retrying a hung `serve` halves the judge's throughput. The
owner's rule puts no direct writes beside a listening `serve` ahead of
throughput, so the hung case now fails loudly instead.

What a failed write does is what a failed direct write does today:

| Writer | A write that fails after its retries |
| --- | --- |
| judge verdicts | the run stops its workers and ends with the error; its buffered verdicts are lost and judged again next run |
| judge `runs.progress` | a warning; the run goes on (today it ends the run) |
| judge `runs.start` | the run ends before its first request, as today |
| judge `runs.finish` | the run ends with the error |
| `run start daily` | `daily.sh` goes on without a run row, as today |
| `fetch` | `fetch` fails; `daily.sh` logs it and goes on to the judge, as today. An OAI-PMH page write that retries more than 5 min also trips `MAX_PAGE_LAG` (`harvest.rs`): the day is recorded incomplete and fetched again by the next run |
| `digest` | after a definite refusal, the files the run wrote are removed and nothing is recorded, as today; after retries ran out, the files are kept (see "Operations each writer needs") |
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

A retry can reach `serve` after the first attempt was written, when the
reply was lost or came after `REPLY_TIMEOUT`. `serve` keeps the `id` of each
request it wrote for 15 minutes, up to 100,000 ids, with a hash of the
request:

- An `id` it answered `ok` or `conflict` gets the stored reply and nothing
  is written again. Only those two are stored: a `database` refusal wrote
  nothing, so its `id` is forgotten and a retry is written as new.
  Storing refusals would answer every retry with the same refusal.
- An `id` still being written makes the retry wait for that write's reply.
- An `id` with a different request hash is `invalid`.
- `claims.*` requests are not cached: each is idempotent for its holder
  (see "Judge claims").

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

A digest part sent again after a restart finds no staged parts for its
`batch`; if it is the last part, `serve` answers `invalid`
(`parts missing`), a definite refusal, and the digest removes its files.

Ruled out: a durable request log, a table written in the same transaction as
each request. It closes the two gaps above but raises `SCHEMA_VERSION`,
which turns the `serve` path off for any `serve` not restarted after the
upgrade. Reopen if orphan `runs` rows or double-counted attempts show up in
practice.

## When `serve` is down or restarting

- No `serve` on the host (a laptop, `serve --read-only`, the unit stopped):
  every write finds no socket and is written directly, at the cost of one
  failed `connect` per write. The first is logged at info level with the
  socket path, once per run. A judge then takes the exclusive judge lock
  (see "Judge claims").
- `serve` restarting: `serve` handles no signal, so `systemctl stop` or
  `restart` kills it and its socket file stays. Writes in the gap get
  `ConnectionRefused` and go directly; a write in flight when it stopped
  gets a closed connection and is retried. Once the new `serve` has placed
  its socket, the next write uses it. `Restart=on-failure` with
  `RestartSec=5` makes the gap about 5 s after a crash. The judge claims
  held in the old `serve` are lost; see "Judge claims".
- A request queued in a `serve` that is killed is not written; its client
  sees the connection close, retries, and writes directly if the socket is
  refused by then. If `serve` gains a clean stop, it must answer or drop
  every queued request before it removes the socket: removing the socket
  first lets a client write directly while older requests of its own are
  still queued, and they would then land after it. (`Listener::shut`
  removes the socket without joining the connection threads today.)
- `serve` crashing in a loop: writes alternate between direct (no socket)
  and retries (closed connections); none is lost.
- `serve` up but stalled: writes wait and retry up to `RETRY_FOR`, then fail
  as in the table above.

The timer commands never wait for a `serve` to appear: with no socket, they
write directly at once.

## How `serve` writes

`serve`'s write path changes from a mutex around one connection to one
writer thread that owns the write connection and takes requests from a
queue:

- Connection threads parse and check a request, look up its `id`, and put
  it on the queue. Each connection carries one request and its thread waits
  for the reply, so the queue never holds more than `MAX_CONNECTIONS`
  requests; it has no limit of its own, and there is no "queue full"
  refusal. `claims.*` requests touch no table and are answered by the
  connection thread from memory, never queued, so a stalled commit does
  not hold up claims or their renewal.
- The writer thread takes requests in order and writes each in one
  `BEGIN IMMEDIATE` transaction, after the schema checks of version 1.
- A request that waited in the queue more than 45 s is answered `database`
  without being written. 45 s is under the client's 60 s `REPLY_TIMEOUT`,
  so a client usually hears the refusal instead of timing out, and the
  writer does not spend time on requests whose clients have given up.
- `BEGIN IMMEDIATE` waits up to the busy timeout, 30 s as now, for another
  process's lock. Once all timer writers move, the only other writers are
  `mirror` runs by hand, a migration, and a direct write when no `serve` was
  listening. Past 30 s, `serve` rolls back and answers `database`, and the
  client retries.
- A write that stalls in the storage longer than the busy timeout, as on
  2026-12-18, is not bounded by it: the busy timeout covers waiting for
  another connection's lock, not a slow `fsync` or a slow page write on
  `serve`'s own connection. The writer thread waits for the stalled
  statement or commit; it is not cancelled, because cancelling a commit
  mid-way gains nothing (the data is already on its way to the disk) and
  the rows would be written again. Requests behind it age in the queue and
  are refused at 45 s, and clients retry within their `RETRY_FOR`. If the
  stall ends in an error, that error is mapped as in "How `serve` maps
  errors" (`SQLITE_IOERR` is `storage`, which fails the write); if it ends
  in success, the waiting client gets `ok`. A stall longer than a client's
  `RETRY_FOR` fails that write.
- `serve` logs each write with its operation, row count, queue wait, lock
  wait and commit time, at warn level when the total passes 5 s. That gives
  the figure for waits below the error threshold that AB-565's open
  question 1 asked `match post` and `match feedback` to log.

Batching several queued requests into one transaction (group commit) is
left out: the writer handles a request in milliseconds outside a stall.
Reopen if the queue-wait figures show requests waiting behind each other
outside stalls.

## Running at once

With every timer writer going through `serve`, none of them takes the
SQLite write lock, so `database is locked` can come only from `serve`
itself (answered as `database` and retried), from a direct write when no
`serve` is listening, or from `Db::open`.

The SQLite lock is not the only lock. Today `match judge` takes
`<db>.judge-lock` and fails at once if another judge holds it
(`mirror::lock_runs`, called in `main.rs` before the judge opens its
plan). A November backfill judge on the instance's database therefore
makes the daily judge fail with `another judge run is using this
database`, whatever path the writes take. The lock exists so two judges do
not judge the same pair at once (design-realtime.md, section 1). This
design replaces it with claims per pair, held by `serve`; see "Judge
claims".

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
claim lives only as long as the `serve` that granted it.

### Key

A claim is on a pair: (`paper_id`, `profile`, `model`, `prompt`), the
`judgements` primary key and exactly what `done` in `judge.rs` checks. A
paper alone is not enough: two judges with different models, or different
profiles, or a profile edited between their starts (a new `prompt` hash),
write different rows and do not duplicate each other's model requests, so
they must not wait on each other. Two judges whose key matches would write
the same row, and only one of them should ask the model.

### Operations

All three carry `holder`: 128 random bits in hex, made once per judge run.

| Operation | Arguments | Reply |
| --- | --- | --- |
| `claims.take` | `holder`, `model`, `prompts`: list of {`profile`, `prompt`}, `papers`: list of paper ids, `pairs`: list of [paper index, prompt index], up to 50,000 | `granted`: the indexes into `pairs` now held by `holder` (already held by it counts); `held`: the rest, held by another live holder |
| `claims.renew` | `holder` | `claims`: how many pairs `holder` holds after the renewal |
| `claims.release` | `holder`, `pairs` as in `claims.take`, or none for all | `released` |

Each claim expires `CLAIM_TTL` (10 min) after it was taken or last renewed.
`serve` drops expired claims when it next looks at their keys. A claim held
by an expired holder counts as free in `claims.take`. `serve` refuses a
take that would give one holder over 200,000 claims with `invalid`.

All three are idempotent for their holder, so they skip the request-id
cache and are retried with the retry rule. A `claims.take` that comes
twice grants the same pairs; a `claims.release` of pairs not held releases
nothing.

### The claim batch

The window path reads `CHUNK_PAPERS` (500) papers at a time
(`window_chunk`) and turns them into jobs with `pending`, which drops
pairs already judged; the `--labels` path builds its jobs from the file.
Claims fit between the two:

1. Read the chunk and compute `pending`, then apply `--limit` as today.
2. Send `claims.take` for the chunk's pending pairs: at most 500 papers
   times the number of profiles. With 100 profiles that is 50,000 pairs,
   the request's limit; a chunk with more is sent as several takes.
3. Check `done` again for the granted pairs: another judge may have
   written and released a pair between step 1 and step 2. Release those.
4. Judge the granted pairs (`run_jobs`). Keep the `held` pairs as
   deferred.
5. When `run_jobs` returns and its final flush is written, release the
   chunk's claims: a written verdict makes `done` true for everyone, and a
   pair whose request failed is free for another judge to try.

A `--labels` run takes claims for its pairs in slices of 500, in file
order, and goes through the same steps. Labels runs no longer take the
exclusive lock as the first version of this doc recommended: claims cover
them, and a labels run beside the daily run is a normal case.

### Renewal

A connection carries one request, so a claim cannot end with a
connection. While a judge holds claims, a renewal thread sends
`claims.renew` every 2 minutes, each a new connection, independent of the
main thread, which may be blocked in a write retry. The renewal is retried
with the retry rule for at most 2 minutes, so the next one starts on time.
With `CLAIM_TTL` 10 minutes, a judge's claims survive 4 failed renewals,
about 8 minutes of `serve` not answering; claims are answered from memory,
outside the writer thread, so a stalled commit does not stop them.

`CLAIM_TTL` sets how long a dead judge's pairs stay blocked. 10 minutes is
5 renewal intervals, and short beside a judge run of hours.

### Release and a killed judge

The judge releases a chunk's claims after step 5, and all of its claims
(`claims.release` with no `pairs`) when the run ends, whether it succeeded,
stopped or failed. A judge killed by a signal or a crash releases nothing;
its renewals stop and its claims expire `CLAIM_TTL` after the last one.

### Pairs another judge holds

A judge must not report success while pairs in its range are unjudged
because the judge that held them died. So:

1. It skips `held` pairs and goes on with the rest of its range.
2. After its range, it goes back over the deferred pairs, at most once a
   minute: drop those now `done`, send `claims.take` for the rest, and
   judge what is granted, through the same steps.
3. It waits while some deferred pair is still held. A live holder renews
   its claims, so it will judge or release them; a dead holder's claims
   expire within `CLAIM_TTL`, and the next take grants them.
4. The wait is capped at `CLAIM_WAIT` (2 hours from the end of the range,
   a constant, settable for tests). Pairs still held then are counted as
   `held` in the report. The run finishes with status `failed` and the
   command exits with an error that names the count and says another judge
   holds them, as it does today for failed requests (`r.failed > 0` in
   `main.rs`). It does not report success.

A judge waits on a live holder only when ranges overlap, and then for at
most the rest of the other judge's chunk. The cap exists for a holder that
renews but makes no progress.

The judge logs, once a minute while it waits, how many pairs it is waiting
for. The runs row's `total` still counts held pairs, so the runs page shows
the run unfinished while it waits.

### A `serve` restart

A restart loses every claim. Duplicate model requests are acceptable then:
the verdict upsert is idempotent (`write::upsert`, `ON CONFLICT ... DO
UPDATE`). A judge learns of it when `claims.renew` answers a count of 0
while it holds claims; it then sends `claims.take` for its current chunk's
unjudged pairs to restore them, and goes on judging every pair it had,
whatever the take answers. Deferred pairs are taken again in their next
pass, which the new `serve` grants.

### No `serve` listening

Without `serve` there are no claims, and a judge needs the exclusive file
lock as today. Both kinds of judge use the same file, `<db>.judge-lock`,
with two lock modes:

- At its start, a judge sends `claims.take` with no pairs. `ok` means
  claims work: it takes the lock shared (`File::try_lock_shared`) for the
  whole run. Shared holders do not exclude each other.
- No `serve` listening (as in "The retry rule"), or `schema` or `protocol`:
  it takes the lock exclusive (`File::try_lock`), as today, and judges
  without claims.
- A transient outcome is retried with the retry rule for 10 minutes; then
  the run fails before its first request.
- Either lock already held in a conflicting mode is an error at once, as
  today: `another judge run is using this database`.

A judge never changes its lock mode during a run:

- `serve` starts during an exclusive run: that judge keeps the exclusive
  lock, so no claims judge can start until it ends. Its writes go through
  the new `serve`; it takes no claims, since nothing can contend with it.
- `serve` stops during a claims run: the shared lock still excludes any
  judge that would take it exclusive. Claims judges already running get no
  socket for `claims.take` and `claims.renew`; they go on judging without
  claims, log a warning once, and take claims again when `serve` answers.
  Two claims judges may then ask the model for the same pair, the same
  accepted cost as a restart.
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
| Downgrade to 0.9.6 | the old `serve` and clients speak version 1; old judges take the lock exclusive |

Units are not restarted on upgrade today: `Cargo.toml` sets
`restart-after-upgrade = false` for every unit, `researcher-serve`
included, so postinst does not restart `serve`. This change needs it to:
until `serve` is restarted, a new client meets the old `serve`, gets
`protocol`, and writes directly, which is the state this design removes.
So task 1 sets `restart-after-upgrade = true` for `researcher-serve` only
(cargo-deb then generates a try-restart in postinst), and nothing that
uses version 2 is released without it. With it, the version 2 path is used
from the first timer run after the upgrade instead of from the next
reboot, which answers AB-565's open question 3.

A run in flight during the upgrade keeps its old binary; if it is a 0.9.6
judge, its batches go to the new `serve` as version 1. A claims judge in
flight loses its claims in the restart (see "A `serve` restart"). If a
release raises `SCHEMA_VERSION`, the restarted `serve` exits until a
command migrates the database; the post timer runs every 2 minutes, so
`serve` is back within about 2 minutes and the writes in between go
directly.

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
judge. All three are removed once the new path has run a week on the VM.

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
or its open did. `serve`'s per-write lines give the queue and commit times,
and the clients' end-of-run lines give retries and direct writes.

## Implementation tasks

Each is one worker's task. Task 1 comes first; task 2 depends on it; tasks
3, 4 and 5 depend on task 2 and not on each other; task 6 goes last.
Tasks 1 and 2 ship in one release (task 1's restart without task 2's
client changes nothing, and task 2 without task 1's restart writes
directly until a reboot). Every task runs the gates:
`cargo fmt --all -- --check`,
`cargo clippy --locked --workspace --all-targets -- -D warnings` and
`cargo test -p researcher`, and mutation-checks each new test (break the
code it covers, see it fail, restore).

### 1. `serve`: protocol 2, the writer thread and the request-id cache

- `write.rs`, `serve` side: the version 2 request and reply, the `op`
  dispatch with `judgements.upsert`, `runs.start`, `runs.progress` and
  `runs.finish` (each one function shared with the direct path), the error
  mapping table, the writer thread and its queue with the 45 s refusal,
  the request-id cache, `MAX_CONNECTIONS` 32, the per-write log line.
  Version 1 requests still answered, only if 0.9.6 has been released (see
  "Protocol").
- `Cargo.toml`: `restart-after-upgrade = true` for `researcher-serve`
  only, and the comment above the units and the package's extended
  description, which both say no unit is restarted by the package.

Acceptance: `cargo test -p researcher --test write` passes, with new tests
that send raw lines (`send_raw`) and each fail without the code they cover:

- each operation of this task written and answered with its `result`;
- the same `id` sent twice: one row in `runs`, the second reply equal to
  the first; a different request under that `id` is `invalid`;
- a `database` refusal (a second connection holding `BEGIN IMMEDIATE`
  past a shortened busy timeout) is not cached: the retry is written;
- a request held in the queue past a shortened 45 s is answered `database`
  and not written;
- a constraint failure is `invalid` and a `failing_inserts`-style trigger
  is not `database`; a full-disk error injected through a test hook is
  `storage`;
- an unknown `op` and an unknown `v` are `protocol`.

Existing tests that change, in `tests/write.rs`:

- `a_batch_under_another_schema_is_refused_and_written_directly`: an
  unknown version is `protocol`, not `invalid`.

And the package check, run in rack-ci or anywhere with `cargo deb`:
`cargo deb -p researcher`, then `ar x <the .deb>` and
`tar -xf control.tar.*` in an empty directory, and `postinst` try-restarts
`researcher-serve` and no other unit. `dpkg-deb` is not needed, so the
check also runs on a Mac with `cargo-deb` installed. `tests/package.sh`
needs a disposable Debian VM (`DISPOSABLE_VM=1`), so the lead runs it
before release, not the worker.

### 2. Client: the retry rule, the judge's writes and `run start`/`finish`

- `write.rs`, client side: one function that sends an operation and
  applies the retry rule, with `RETRY_FOR`, `REPLY_TIMEOUT` and the backoff
  parameters settable by tests; the attempt bounded as a whole; the socket
  path length checked before connecting.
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
- if version 1 is kept, a version 1 request to a version 2 `serve` is
  written and answered in the version 1 shape;
- a progress update that fails does not end the run;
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

### 3. Judge claims

- `serve`: `claims.take`, `claims.renew` and `claims.release`, answered by
  the connection thread from an in-memory map, with `CLAIM_TTL` settable
  by tests.
- Judge: the start probe and the shared or exclusive `<db>.judge-lock`;
  the claim batch per chunk and per 500 labels; the renewal thread;
  deferred pairs and `CLAIM_WAIT`; the `held` count in the report and the
  error; the re-take after a renewal reports 0 claims.

Acceptance: `cargo test -p researcher --test write` passes with new tests
that each fail without the code they cover:

- two judges on one database with the same window and model, at once,
  against a fake model that counts requests: every pair judged, and no
  pair requested twice;
- the same with two different models: both judge every pair and neither
  waits;
- a judge killed (its holder's renewals stopped) holding claims: a second
  judge over the same range waits, takes the pairs after a shortened
  `CLAIM_TTL`, judges them and reports success;
- a holder that renews and never judges: the second judge ends after a
  shortened `CLAIM_WAIT` with an error naming the held count, and its runs
  row is `failed`;
- `serve` restarted while two judges run: both finish, every pair judged;
- no `serve`: a judge takes the lock exclusive, and a second judge started
  while it runs fails with `another judge run is using this database`; a
  claims judge running makes a no-`serve` judge fail the same way;
- a `--labels` run beside a window run over the same papers: no pair
  requested twice.

Existing tests that change: none expected; `mirror::lock_runs` keeps its
exclusive behaviour for its other callers.

### 4. `match post`, `match feedback` and `match digest`

- The `posted.*`, `feedback.record` and `digested.record` operations, with
  `same: true`, `conflict` and the digest parts as above. `create_task` is
  still never called when `posted.insert` answers `conflict`.
- `match digest` writes its files, then sends `digested.record`, removes
  the files after a definite refusal and keeps them after retries ran out;
  it waits up to 10 minutes for `<db>.digest-lock`.
- The run budgets: 2 min for post, 10 min for feedback;
  `posted.set_task_ref` with its own 180 s through `serve`, and
  `retry_busy` kept on the direct path.

Acceptance: `cargo test -p researcher --test autobahn` and
`cargo test -p researcher --lib digest` pass, with new tests (in
`tests/autobahn.rs`, where the fake autobahn server is, or in a shared
`tests/common` module it is moved to) that:

- run `match post` against the fake autobahn with a write listener: every
  `posted` row is written by `serve` and no task is created twice;
- run `match post` against a listener that never answers, with a shortened
  run budget: the run stops once the budget is spent, and a pair whose
  `create_task` ran still gets its full `set_task_ref` retry;
- replay a `posted.insert` and a `feedback.record` after the `id` cache is
  cleared (a restarted listener): `same: true`, and a differing row is
  `conflict`;
- refuse `digested.record` with `invalid` and find the digest files
  removed; time it out and find the files kept and the command failed;
- a digest of 45,000 rows in three parts: all recorded in one transaction;
  a restart before the last part: `invalid`, files removed;
- run two `match digest` at once: both finish, the second after the first;
  a lock held past a shortened wait fails with the lock error.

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

Acceptance: `cargo test -p researcher --test oai --test rss
--test atom_fetch --test stream` passes with a write listener on the test
database, and `cargo test -p researcher --test write` passes with new tests
that:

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

### 6. Documentation

- README: what goes through `serve`, `RESEARCHER_WRITES`, judge claims and
  the shared judge lock, the upgrade paragraph; the unit comments;
  `match judge --help` (the lock and `--writes` text in `main.rs`);
  CHANGELOG entries for each task that has none.

Acceptance: `bash crates/researcher/tests/scripts.sh` and
`.autobahn/pre-handoff` pass, and
`cargo run -p researcher -- match judge --help` shows the shared and
exclusive judge lock and the new `--writes` text.

## Open questions

None for the owner. The judge lock, the disk stalls and the `schema` or
`protocol` rule, open in the first version of this doc, are settled above
("Judge claims", "Why", "The retry rule").
