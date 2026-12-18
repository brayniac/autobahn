# Design: every timer writer writes through `serve`

Status: proposed, 2026-12-18 (AB-1530). Design only; the code is split into
the tasks under "Implementation tasks". It extends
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

The AB-565 doc kept every writer but the verdicts direct, with the reopen
condition "the busy-error counts ... show errors from one of them". The
feedback failure meets it. The owner decided on 2026-12-18:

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
client. See "Open questions" 2.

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

Each operation is one request and one transaction in `serve`. "Reply" is
the `result` object of an `ok` reply (see "Protocol"). Times are sent by the
client, so writing the same request twice stores the same values.

Judge (`judge.rs`, `write.rs`):

| Operation | Arguments | Reply | Today |
| --- | --- | --- | --- |
| `judgements.upsert` | `rows`: up to 1,000 `VerdictRow` | `written` | `write::upsert` |
| `runs.start` | `kind`, `done`, `total`, `url`, `at` | `id`: the new `runs` row id | `runs::start` |
| `runs.progress` | `id`, `done`, `total`, `at` | `changed`: 0 or 1 | `runs::update_progress` |
| `runs.finish` | `id`, `done`, `total`, `status`, `at` | `changed`: 1; no such row is `invalid` | `runs::finish` |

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
| `digested.record` | `digest`: its name, `rows`: `paper_id`, `profile`, `verdict` | `written` | `digest::insert` |

`digested.record` is never split (see "Limits"): it is the one write whose
rows must land all or none, because a digest's files and its rows must
agree. Today the digest inserts in a `BEGIN IMMEDIATE` transaction, writes
its files, then commits, and removes the files if anything fails
(`digest::run`). Through `serve` it writes its files, then sends the rows:

- `ok`: done.
- A definite refusal (`invalid`, or a direct write after `schema`,
  `protocol` or no `serve`, that fails): nothing was recorded, so the files
  are removed, as today.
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

Each operation is one function taking a `&mut Db` (or a transaction on it)
and its arguments. `serve` calls it on its write connection and the direct
path calls it on the command's own connection, so the SQL exists once. The
fetch operations' wire rows are new structs in `write.rs` that carry the
columns, not the parser types (`oai::Record`, `stream::Paper`), so a parser
change does not change the protocol.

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
| `database` | `serve` did not write: busy past its busy timeout, a full queue, a request queued too long, or `serve` stopping | retry |
| `schema` | the request's, `serve`'s or the database's schema version differ | write directly |
| `protocol` | `serve` does not know `v` or `op` | write directly |
| `invalid` | the request is malformed or a row fails a check; also `runs.finish` of a missing id | fail the write |
| `conflict` | the operation's own refusal (`posted.insert`, `posted.set_task_ref`, `feedback.record`) | the caller decides, as for the SQLite constraint error today |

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
- `digested.record` is not split. Its rows are about 100 bytes, so `serve`
  accepts up to 20,000 of them in one request; a digest with more fails
  with `invalid` before writing its files.
- Splitting is safe because every row operation is an upsert, and each
  writer writes its completion record after its rows, as today: a page's
  `harvests` row after its `papers` (`harvest.rs`, `rss_fetch.rs`). The
  stream pull's cursor goes only in the last chunk's `end`, so the cursor
  moves after every paper of the page is written. A stream page can hold up
  to 10,000 papers (`stream::MAX_LIMIT`); an RSS day goes in one
  `upsert_papers` call today. A fetch killed between chunks leaves papers
  with no harvest row or cursor, which the next fetch writes again.
- `MAX_CONNECTIONS` goes from 8 to 32. Connections are short-lived, but
  during a stall each waiting client holds one, and with the daily run, a
  backfill, post and feedback running together, 8 can fill. A connection
  over the limit is closed, which the client retries.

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
| connect: `NotFound` (no socket file) or `ConnectionRefused` (a socket left by a killed `serve`) | no `serve` listening | write this request directly |
| reply `database` | transient | wait, retry with the same `id` |
| no reply within `REPLY_TIMEOUT` (60 s), a connect that does not complete within it, the connection closed or reset before a reply | transient | wait, retry with the same `id` |
| reply `schema` or `protocol`, or `invalid` whose `error` starts `protocol version` (a version 1 `serve`) | `serve` cannot take it | write this request directly; warn once per run, naming `researcher-serve` |
| reply `invalid`, a malformed reply, any other connect error (`EACCES`, a path too long) | permanent | the write fails |
| reply `conflict` | operation's answer | returned to the caller |

`UnixStream::connect` takes no timeout, and a blocking connect to a full
listen backlog blocks, so the client bounds the connect itself (a
non-blocking connect, or one on a helper thread) by `REPLY_TIMEOUT`.

The wait: 0.5 s before the first retry, doubling to at most 30 s, each wait
scaled by a random factor from 0.75 to 1.25 so clients that failed together
do not retry together. No attempt starts once `RETRY_FOR` has passed since
the first, and the write fails with the last error. An attempt started just
before that can take `REPLY_TIMEOUT` more, so one write takes at most
`RETRY_FOR` plus 90 s.

`RETRY_FOR` is a budget for the whole run, not for each write, in the
commands whose unit has a short timeout: the retry time of every write in a
`match post` or `match feedback` run adds up, and once the run's budget is
spent, the next write that is refused fails at once and the run stops, as
it stops after 3 pairs with autobahn unreachable (`stopped` in its
report). Otherwise a `serve` that never answers would cost a post run
3 min for each of its 3 writes per pair (`insert_row`, the update in
`create`, `set_task_ref`), and systemd would kill the run at its 10 min
`TimeoutStartSec`, possibly between `create_task` and `set_task_ref`.

`RETRY_FOR` per writer:

| Writer | `RETRY_FOR` | Why |
| --- | --- | --- |
| judge verdicts, judge `runs.start`, `runs.finish` | 10 min | a failure ends a run of hours; the 2026-12-18 stalls lasted at most 32 s |
| judge `runs.progress` | no retry | the next update, 100 pairs later, carries the count |
| `fetch`, `digest`, `run start`, `run finish` | 10 min | the daily service allows 23 h |
| `match feedback` | 10 min for the run | the unit allows 30 min |
| `match post` | 3 min for the run | the unit allows 10 min and the timer starts a run every 2 min; `set_task_ref` already retries a busy database for 180 s (`REF_RETRY_FOR`) |

Direct writes remain only when no `serve` is listening, as the owner
decided, with one exception: a `serve` that answers `schema` or `protocol`
is listening but can never take that write, because it was built for
another schema or protocol, and waiting does not change that until it is
restarted. Failing instead would stop every timer command between an
upgrade and the restart of `researcher-serve`; postinst restarts it (see
"Upgrades"), so the window is short. If the owner prefers failing, it is one
match arm; see "Open questions" 3.

A `serve` that accepts connections and never answers costs each write
`RETRY_FOR`, and the write then fails. Before, the judge paid one 60-second
wait and wrote directly for the rest of the run; the AB-565 review chose
that because retrying a hung `serve` halves the judge's throughput. The
owner's rule puts no direct writes beside a listening `serve` ahead of
throughput, so the hung case now fails loudly instead.

What a failed write does is what a failed direct write does today:

| Writer | A write that fails after its retries |
| --- | --- |
| judge verdicts | the run stops its workers and ends with the error; its buffered verdicts are lost and judged again next run. After a write has used up its retries, the run retries nothing more: the flush when `run_jobs` returns (`judge.rs`) is not sent again for a buffer that just failed, and `runs.finish` with `failed` is one attempt with no retry, so a hung `serve` costs the run one `RETRY_FOR`, not three |
| judge `runs.progress` | a warning; the run goes on (today it ends the run) |
| judge `runs.start` | the run ends before its first request, as today |
| `run start daily` | `daily.sh` goes on without a run row, as today |
| `fetch` | `fetch` fails; `daily.sh` logs it and goes on to the judge, as today. An OAI-PMH page write that retries more than 5 min also trips `MAX_PAGE_LAG` (`harvest.rs`): the day is recorded incomplete and fetched again by the next run |
| `digest` | the files the run wrote are removed and nothing is recorded, as today |
| `match post` | the pair counts as failed and is tried again by a later run |
| `match feedback` | the task counts as failed and is read again next run |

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
  socket path, once per run.
- `serve` restarting: `serve` handles no signal, so `systemctl stop` or
  `restart` kills it and its socket file stays. Writes in the gap get
  `ConnectionRefused` and go directly; a write in flight when it stopped
  gets a closed connection and is retried. Once the new `serve` has placed
  its socket, the next write uses it. `Restart=on-failure` with
  `RestartSec=5` makes the gap about 5 s after a crash.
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
  it on a queue of at most 256 requests. A full queue is `database`.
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
- A commit that stalls in the storage, as on 2026-12-18, is not bounded by
  the busy timeout: the writer thread waits for it. Requests behind it age
  in the queue and are refused at 45 s, and clients retry within their
  `RETRY_FOR`. A stall longer than a client's `RETRY_FOR` fails that write.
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

The SQLite lock is not the only lock. `match judge` takes `<db>.judge-lock`
and fails at once if another judge holds it (`mirror::lock_runs`; README,
"Daily run"). A November backfill judge on the instance's database
therefore makes the daily judge fail with `another judge run is using this
database`, whatever path the writes take. The lock exists so two judges do
not judge the same pair at once (design-realtime.md, section 1). Allowing
both runs is a decision about duplicate model requests, not about writes;
see "Open questions" 1.

`match digest` takes `<db>.digest-lock` the same way, and a backfill runs a
digest after each day (`backfill.sh`), so a backfill digest and the daily
digest can collide. A digest holds the lock for seconds, so task 2 makes
`match digest` wait for the lock (`File::lock`) instead of failing.

`fetch` takes `<db>.fetch-lock` the same way (`main.rs`), so a second
`fetch` during the daily fetch fails at once. Nothing on a timer runs two
fetches at once (the retry timer runs about 6 hours after the daily one),
so this design leaves it.

`match post` and `match feedback` keep their locks and `--if-free` as they
are: a skip there is intended (exit 3).

## Upgrades

This change raises `PROTOCOL` to 2 and does not raise `SCHEMA_VERSION`.

| Case | Result |
| --- | --- |
| New client, new `serve` | version 2 |
| 0.9.6 judge, new `serve` | the version 1 batch is taken as before |
| Client older than 0.9.6, new `serve` | never connects; writes directly as before |
| New client, 0.9.6 `serve` (not restarted) | `invalid`, `protocol version 2, not 1`: written directly, one warning naming `researcher-serve` |
| New client, `serve` older than 0.9.6 | no socket: written directly |
| Later, a `SCHEMA_VERSION` raise with `serve` not restarted | `schema`: written directly, one warning |
| `serve` started on a database at an older schema | exits; systemd starts it every 5 s until a command migrates the database (design-write-api.md, "Upgrades"); writes go directly until then |
| Downgrade to 0.9.6 | the old `serve` and clients speak version 1 |

Units are not restarted on upgrade today (`Cargo.toml` sets
`restart-after-upgrade = false` for each). The package will try-restart
`researcher-serve.service` on upgrade (task 4), which answers AB-565's
open question 3: the version 2 path is used from the first timer run after
the upgrade instead of from the next reboot. A run in flight during the
upgrade keeps its old binary; if it is a 0.9.6 judge, its batches go to the
new `serve` as version 1. If a release raises `SCHEMA_VERSION`, the
restarted `serve` exits until a command migrates the database; the post
timer runs every 2 minutes, so `serve` is back within about 2 minutes and
the writes in between go directly.

Order: install the package; its postinst restarts `serve`. Nothing else is
needed, and the order of the timers does not matter.

### The switch

`RESEARCHER_WRITES=serve|direct`, read by every command that moves; the
default is `serve`. `direct` writes as before this design and never
connects. The daily, post and feedback units read
`/etc/researcher/daily.env`, so one line there turns the new path off for
them without a release. `backfill.sh` runs by hand, not from a unit, so a
backfill needs the variable in its own environment.
`RESEARCHER_JUDGE_WRITES` and `match judge --writes` stay as the judge's
names for the same switch, and win over `RESEARCHER_WRITES` for the judge.
Today `--writes` has `default_value = "serve"` (`main.rs`), so it always
has a value; task 1 makes it optional so `RESEARCHER_WRITES` can reach the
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
day on which a backfill judge ran beside the daily run (which needs "Open
questions" 1 decided). A `database is locked` in a timer command's log after
the change refutes the design: it means that command wrote directly while
`serve` was listening, or its open did. `serve`'s per-write lines give the
queue and commit times, and the clients' end-of-run lines give retries and
direct writes.

## Implementation tasks

Each is one worker's task. Task 1 comes first; tasks 2 and 3 depend on it
and not on each other; task 4 can go with task 1 or after it. Every task
runs the gates: `cargo fmt --all -- --check`,
`cargo clippy --locked --workspace --all-targets -- -D warnings` and
`cargo test -p researcher`, and mutation-checks each new test (break the
code it covers, see it fail, restore).

### 1. Protocol 2, the retry rule, the judge and run rows

- `write.rs`: the version 2 request and reply, the `id`, the operation
  dispatch, the writer thread and queue, the `id` cache, `MAX_CONNECTIONS`
  32, and the client: one function that sends an operation and applies the
  retry rule, with `RETRY_FOR` a parameter so tests can shorten it.
  Version 1 requests still answered.
- Judge: verdicts and `runs.start`/`progress`/`finish` through it; the
  `fell_back` state removed; a failed progress update is a warning; no
  retry after a write has used up its retries (see "The retry rule").
- `run start` and `run finish` through it.
- `RESEARCHER_WRITES`, with `--writes` made optional.
- Version 1 kept only if 0.9.6 has been released (see "Protocol").

Acceptance: `cargo test -p researcher --test write` passes with new tests
that each fail without the code they cover:

- a `serve` that answers `database` twice and then writes: the judge stores
  every verdict through `serve` and writes nothing directly;
- a `serve` that stops partway and starts again: the batches in the gap are
  written directly and the batches after it go through `serve`;
- a reply delayed past a shortened `REPLY_TIMEOUT`: the retry with the same
  `id` gets the stored reply, and `runs` has one row for the run;
- a `serve` that accepts and never answers: the write fails after the
  shortened `RETRY_FOR`, and nothing was written directly;
- `schema` and `protocol` replies, and a version 1 `serve`'s
  `protocol version 2, not 1`: written directly, one warning;
- if version 1 is kept, a version 1 request to a version 2 `serve` is
  written and answered in the version 1 shape;
- a progress update that fails does not end the run;
- `run start` through `serve` prints the id of the row `serve` wrote.

And `bash crates/researcher/tests/scripts.sh` passes (`daily.sh` still
parses the id `run start` prints).

### 2. `match post`, `match feedback` and `match digest`

- The `posted.*`, `feedback.record` and `digested.record` operations, with
  `same: true` and `conflict` as above. `create_task` is still never called
  when `posted.insert` answers `conflict`.
- `match digest` writes its files, then sends `digested.record`, and removes
  the files if that write fails; it waits for `<db>.digest-lock`.
- `set_task_ref`'s own busy retry (`retry_busy`) is replaced by the retry
  rule, with a run budget of 3 min for post and 10 min for feedback.

Acceptance: `cargo test -p researcher --test autobahn` and
`cargo test -p researcher --lib digest` pass, with new tests (in
`tests/autobahn.rs`, where the fake autobahn server is, or in a shared
`tests/common` module it is moved to) that:

- run `match post` against the fake autobahn with a write listener: every
  `posted` row is written by `serve` and no task is created twice;
- run `match post` against a listener that never answers, with a shortened
  run budget: the run stops once the budget is spent;
- replay a `posted.insert` and a `feedback.record` after the `id` cache is
  cleared (a restarted listener): `same: true`, and a differing row is
  `conflict`;
- refuse `digested.record` with `invalid` and find the digest files
  removed; time it out and find the files kept and the command failed;
- run two `match digest` at once: both finish, the second after the first.

### 3. `fetch`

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

### 4. Packaging and documentation

- `researcher-serve` restarted on upgrade: in `Cargo.toml`'s
  `[package.metadata.deb]` systemd-units, `restart-after-upgrade = true`
  for `researcher-serve` only (cargo-deb then generates the try-restart),
  and the comment above them and the package's extended description, which
  both say no unit is restarted by the package, updated.
- README: what goes through `serve`, `RESEARCHER_WRITES`, the upgrade
  paragraph; the unit comments; CHANGELOG entries.

Acceptance: `cargo deb -p researcher` builds, and
`dpkg-deb -e <the .deb> <dir>` shows a postinst that try-restarts
`researcher-serve` and no other unit. `tests/package.sh` needs a disposable
Debian VM (`DISPOSABLE_VM=1`), so the lead runs it before release, not the
worker.

## Open questions

For the owner.

1. A backfill judge beside the daily judge on one database fails on
   `<db>.judge-lock` (see "Running at once"). The daily judge's window is
   60 days, so it covers November too, and two judges would send duplicate
   model requests for the pairs neither has judged yet; the upsert keeps the
   later verdict. Options: (a) keep the lock and run backfills on another
   database; (b) a shared lock, accepting duplicate requests on overlapping
   days; (c) the judge skips pairs another running judge has claimed, which
   needs a claims table and a schema raise. Recommendation: (b) for the
   window judge, with `--labels` runs keeping the exclusive lock. This needs
   its own task once decided.
2. The 2026-12-18 stalls hit three databases at once, which this design
   survives but does not remove. Should a separate task measure write and
   fsync latency on the VM's disk? `serve`'s per-write log (task 1) gives
   the stall durations for the researcher database once it ships.
3. A `serve` answering `schema` or `protocol` gets direct writes (see "The
   retry rule"). The alternative is to fail the write. Direct writes are
   recommended because postinst restarts `serve`, so the window is the
   upgrade itself.
