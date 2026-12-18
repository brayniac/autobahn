# Design: the judge writes its verdicts through `serve`

Status: reviewed, 2026-12-17 (AB-565); the review's findings are answered
below, and three questions for the owner are under "Open questions".

Extended 2026-12-18 by [design-serve-writes.md](design-serve-writes.md)
(AB-1530): after `database is locked` failures in the daily judge and the
hourly feedback, the owner decided that every writer a timer runs goes
through `serve`. That doc replaces "When `serve` is down" (the fallback to
direct writes for the rest of a run) with a retry rule, replaces the
"Upgrades" table for protocol version 2, replaces `<db>.judge-lock` with
claims per pair, and answers open questions 1 to 3 below. The table here is
updated to match; the rest of this doc describes the AB-565 change as
shipped.

## Goal

Several processes on the VM write to the instance's SQLite database, and
SQLite allows one writer at a time. The judge writes about one row per
(paper, profile) pair, about 13,000 rows in a daily run, each in its own
transaction (`record` in src/judge.rs). The owner decided on 2026-12-15 to
route those writes through `researcher serve`, which runs all the time,
without first measuring the contention.

After this change the judge sends its verdicts to `serve` in batches over a
Unix socket, and `serve` writes each batch in one transaction. When `serve`
cannot take a batch, the judge writes it directly, as it does today.

## Every writer, and which move

| Writer | When | Tables written | Moves? |
| --- | --- | --- | --- |
| `match judge` verdicts | daily run, retry run, backfill, by hand | `judgements` | yes |
| `match judge` run row | same; start, every 100 pairs, finish | `runs` | yes, by AB-1530 (design-serve-writes.md) |
| `fetch` (OAI-PMH, RSS, Atom, stream pull) | daily run, retry run, by hand | `papers` (and `papers_seq` through its triggers), `paper_categories`, `harvests`, `harvest_subsets`, `oai_sets`, `stream_cursors` | yes, by AB-1530 |
| `match digest` | daily run, backfill | `digested` | yes, by AB-1530 |
| `match post` | every 2 minutes (`researcher-post.timer`), daily run | `posted` | yes, by AB-1530 |
| `match feedback` | hourly (`researcher-feedback.timer`), daily run | `feedback` | yes, by AB-1530 |
| `run start`, `run finish` | daily run (`daily.sh`) | `runs` | yes, by AB-1530 |
| `mirror index`, `mirror fetch`, `mirror extract` | by hand | `gcs_objects`, `gcs_prefixes`, `pdfs`, `texts`, `papers`, `runs` | no |
| `Db::open` | every command that opens the database, except `serve` | schema migration, `judgements_flags` index | no |
| `serve` | always | nothing today | becomes the writer of the judge's verdicts |

Why only the verdicts moved in AB-565. The reopen conditions below are not
what moved the rest: the 2026-12-18 failures came from processes without
this change. The owner's decision did (design-serve-writes.md, "Why"):

- They are most of the write transactions: one per pair, against about 130
  progress updates and two other `runs` writes per run. The judge runs for
  2 to 2.6 hours a day (design-realtime.md, "Where the time goes today"),
  so its writes overlap every `match post` run in that period.
- The other writers already write in a few transactions per run: a page of
  records, a digest, a post run's rows. They stay direct. Reopen condition:
  the busy-error counts below show errors from one of them after this
  change.
- The `runs` rows of the judge need a reply carrying the new row's id
  (`runs::start`), and there are about 130 of them a run. They stay direct.
  Reopen condition: busy errors from `runs` writes in the judge's log.
- The schema migration must stay in the first command that opens the
  database (see "Upgrades").

## Interface

### A Unix socket, not an HTTP route

`serve` listens on a Unix socket at `<db>.write.sock`, beside the database,
as the judge's lock file is at `<db>.judge-lock`. Both sides derive the path
from the database path with symlinks resolved (`mirror::lock_path`), so it
needs no configuration. The judge logs the socket path it tried when it
falls back, since `daily.sh` passes `--db` when `DB` is set and the `serve`
unit does not: a different database gets a different socket.

The socket is not reachable from the LAN: it is a file, not a port. `serve`
binds it at a temporary name, sets its mode to 0600 and renames it to
`<db>.write.sock`, so the socket is never at that path with another mode.
Only the user `serve` runs as can connect; on the VM that is `researcher`,
the user every unit runs as. debian/postinst creates the instance directory
0750; it does not change an existing one.

The LAN listener (tiny_http) gets no write route. It answers 405 to any
method but GET, as it does today.

Ruled out:

- A POST route on the existing LAN listener, restricted to a loopback peer
  address. `serve --listen` binds one address, the LAN one on the VM, so a
  local client would connect to the LAN address and its peer address would
  not be loopback. It would need a second listener on 127.0.0.1, and any
  local user could reach that. Reopen condition: writes must come from
  another host.
- A token on a LAN route. It needs a secret to provision and rotate, and a
  mistake in the check exposes writes to the LAN. Same reopen condition.
- Batching in the judge with direct writes and no `serve`: commit every 64
  rows or 5 seconds in the judge's own `BEGIN IMMEDIATE`. It gives the same
  number of transactions with no socket, no fallback and no unit change.
  Ruled out by the task: the owner decided on 2026-12-15 that the writes go
  through `serve`. The batching below is the same either way. Reopen
  condition: see "Open questions".

### Protocol

One JSON object per line, in each direction. The judge opens a connection
for each batch, sends one request and reads one reply.

Request:

```json
{"v": 1, "schema": 12, "judgements": [
  {"paper_id": "2612.00001", "profile": "netstack", "model": "m",
   "prompt": "<hash>", "verdict": "strong", "matches": "[\"A\"]",
   "reason": "...", "mechanism": "...", "secs": 3.2,
   "judged_at": "2026-12-17T15:00:00Z"}
]}
```

Reply: `{"ok": true, "written": 1}`, or
`{"ok": false, "kind": "schema" | "invalid" | "database", "error": "..."}`.

- `v` is the protocol version. `serve` refuses a version it does not know
  with `invalid`.
- `schema` is the writer's `SCHEMA_VERSION` (see "Upgrades").
- `serve` upserts each row as `record` does today: `ON CONFLICT (paper_id,
  profile, model, prompt) DO UPDATE`. The judge sets `judged_at` when it
  receives the verdict, so writing the same batch twice stores the same
  values. That makes a retry or a fallback after an unanswered batch safe.
- `serve` checks each row (a known verdict, non-empty keys) and refuses the
  whole batch with `invalid` if one fails. It accepts at most 1,000 rows
  and 4 MiB per line. Beyond 1,000 rows it answers `invalid`; beyond
  4 MiB it answers `invalid` and closes the connection.
- `serve` writes nothing but `judgements` rows through this socket. It runs
  no SQL from the request.

`serve` handles each connection on its own thread, up to 8 at once; a
further connection is closed at once, which the judge treats as `serve`
being down. A connection that sends nothing for 60 seconds is closed. One
write connection, behind a mutex, serves every thread. The accept loop
polls every 50 ms, so a stop does not depend on the socket file.

### Batching

The judge's main thread already receives every verdict from its worker
threads (`run_jobs`). It buffers verdicts and sends the buffer when it holds
64 rows or its oldest row is 5 seconds old. The receive loop waits with
`recv_timeout` until the oldest row's 5 seconds are up, so a slow model
server does not hold a row past them. The buffer is also written whenever
`run_jobs` returns: on success, on a stop after 10 consecutive failures and
on an error. At the
judge's rate of 1.4 to 1.9 pairs a second (design-realtime.md) the 5-second
limit decides, so a daily run sends about 1,500 to 1,900 batches instead of
13,000 transactions.

A judge ended by a signal (SIGTERM from `TimeoutStartSec`, or SIGKILL)
loses its unsent buffer: at most 64 verdicts or 5 seconds of them. Those
pairs have no verdict, so the next run judges them again. Today it loses
only the requests in flight.

## When `serve` is down

Replaced by design-serve-writes.md, "The retry rule": a refusal or a
timeout is retried against `serve`, and only a missing `serve` gets direct
writes. This section describes the AB-565 behaviour.

A batch `serve` does not take is written directly. For each batch:

1. If an earlier batch of this run fell back, write the batch directly.
2. Otherwise connect, send the batch and wait up to 60 seconds for the
   reply (`serve` waits up to 30 seconds for the lock).
3. On `ok`, the batch is written.
4. On anything else (no socket file, connection refused or closed, a
   timeout, a malformed reply, `ok: false`), write the batch directly with
   the code path used today, and for the rest of the run write each
   verdict directly as it arrives.

The judge logs once when it falls back, with the reason and the socket
path: at info level when there is no socket file or nothing listens on it
(no `serve` on the host, as for a backfill on a laptop, or one that was
killed), and as a warning otherwise. At the end of
the run it prints how many verdicts went each way. A direct write that
fails is an error that ends the run, as before: the judge stops its
workers and returns the error.

A `serve` that accepts a connection and never answers costs the run one
60-second wait. While the main thread waits, each worker finishes at most
one more request and then blocks on the bounded channel.

A `serve` restarted during a run is not used again until the next run.

### The flag

`match judge --writes serve|direct`, also read from
`RESEARCHER_JUDGE_WRITES`. The default is `serve`. `direct` writes every
verdict directly, one transaction per verdict, as before this change, and
never connects. On the VM, `RESEARCHER_JUDGE_WRITES=direct` in
`/etc/researcher/daily.env` turns the new path off without a release, since
`researcher-daily.service` reads that file. The flag is removed once the new
path has run one daily cycle on the VM.

## Upgrades

Units are not restarted on upgrade (`researcher-serve` is, since AB-1624), and
the database migrates one way, in `Db::open`, on the first command after the
upgrade. So after an upgrade that raises `SCHEMA_VERSION`, an old `serve` can
be running against a migrated database, and an old judge can be running
against a new `serve`.

The rule: `serve` writes a batch only when the request's `schema`, its own
`SCHEMA_VERSION` and the database's `user_version` (read inside the batch's
`BEGIN IMMEDIATE`) are all equal. Otherwise it rolls back and answers
`kind: schema`, and the judge writes directly for the rest of its run.

| Case | Result |
| --- | --- |
| New judge, old `serve` (not restarted) | `schema` differs: direct writes, one warning naming `researcher-serve` |
| Old judge, new `serve` | same |
| `serve` started on a database at an older schema version | `serve` exits before it reaches the write socket ("serve does not migrate"); systemd restarts it every 5 s and the socket and pages come up once the database is migrated. The judge finds no socket, or a stale one, and writes directly |
| `serve` killed, socket file left behind | the judge gets `ECONNREFUSED`, treats it as no serve (info level) and writes directly |
| Database migrated under a running `serve` | `user_version` differs: direct writes |
| `serve` from before this change | no socket file: direct writes |
| A protocol change without a schema change | raise `v`; `serve` answers `invalid` to a version it does not know: direct writes |

A migration that changes `judgements` therefore cannot be written to by a
`serve` built for the old shape. `serve` still does not migrate: it opens
its write connection without `Db::open`'s migration and refuses to start if
the version differs, as its read connections do today.

After an upgrade, migrate the database before starting `researcher-serve`:
any command that opens it read-write does (the README's "Upgrading" names
`missing`). A `serve` started on an unmigrated database exits, because its
read connections refuse the version, and `Restart=on-failure` starts it
again every 5 s, so it comes up with its socket once the database is
migrated. A `serve` that was already running with the old version still has
to be restarted. Until the socket exists the judge writes directly, which is
today's behaviour.

## systemd units

`serve` opens a read-write connection. `researcher-serve.service` already
has `ReadWritePaths=/var/lib/researcher`, because SQLite writes the `-wal`
and `-shm` files beside the database also for a reader, and its
`RestrictAddressFamilies` already allows `AF_UNIX`. The socket file is
created in the same directory. So the unit needs no new permission; its
comment changes to say `serve` writes.

`researcher-daily.service` (which runs the judge) also allows `AF_UNIX` and
runs as the same user, so it can connect.

`serve --read-only` keeps the old behaviour: no write connection and no
socket, for an instance whose database `serve` must not write.

At start, `serve` takes a lock on `<db>.serve-lock`
(`mirror::try_lock_runs`) and holds it until it exits. With the lock, it
binds a new socket, and the rename into place replaces any
`<db>.write.sock` left by a stopped `serve`. Without it, another `serve`
owns the socket: this one starts without a write socket and logs a
warning, so a second `serve` started by hand on another port runs as it
does today. A write socket that cannot be set up
(the database not writable, a socket path over the 104 or 108 bytes macOS
and Linux allow) is a warning too: `serve` serves its pages and the judge
writes directly.

## Showing the contention is gone

With a 30-second busy timeout, contention shows as waits, and as an error
only when a wait passes 30 seconds. rusqlite renders that error as
`database is locked`.

Before and after, count over the same number of days:

```sh
grep -c 'database is locked' /var/lib/researcher/logs/daily/*.log
journalctl -u researcher-post -u researcher-feedback -u researcher-serve \
    --since <day> | grep -c 'database is locked'
```

Prediction: the judge holds the lock for milliseconds per row today, so it
cannot by itself make another writer wait 30 seconds. The "before" count
is expected to be 0, or to come from writers that hold the lock longer
(a fetch page, a migration). A count of 0 before and after then says
nothing about this change. A nonzero "before" count in `match post` or
`match feedback` during the judge's hours, gone "after", would show an
effect.

`serve` logs each batch with its row count, the time it waited for the lock
and the time to commit, so the waits are visible below the error threshold.
That log exists only after the change; there is no "before" figure for
waits. The judge's end-of-run line says how many verdicts went through
`serve`.

## Tests

- A judge run against the fake model server, with a write listener on the
  same database, stores every verdict, and the listener reports writing all
  of them.
- A write request sent to the LAN listener of a `serve` that has its write
  socket open is refused and writes nothing, and the socket file's mode is
  0600 when it appears at its path.
- A judge run with no listener, one whose listener stops partway, and one
  that stops after 10 consecutive failures, store every verdict they
  received.
- A batch with another `schema` is refused and written directly.

Tests bind their sockets under a short directory: macOS limits a socket
path to 104 bytes, and its temporary directory paths are long.

Each is mutation-checked: break the code it covers and see it fail.

## Open questions

For the owner; the build goes ahead as designed meanwhile.

1. Busy errors may be 0 before and after (see "Showing the contention is
   gone"). Should `match post` and `match feedback` log how long they wait
   for the write lock, so there is a "before" figure for waits? It needs a
   release before this change reaches the VM to give a "before".
2. Batching alone, without `serve`, gives the same transaction count with
   less to operate (see "Ruled out"). Is there a reason beyond contention
   for `serve` to be the writer, such as later moving `match post`'s writes?
   If not, the reopen condition is the owner preferring the simpler option.
3. Each `SCHEMA_VERSION` raise turns the `serve` path off for a `serve`
   that was already running, until `researcher-serve` is restarted, because
   units are not restarted on upgrade. A `serve` started on a database that
   is not yet migrated exits and is restarted by systemd every 5 s until the
   database is migrated (AB-1283), so only the already-running case remains.
   The judge's message when it finds no socket stays at info level. Should
   postinst try-restart `researcher-serve` instead?
