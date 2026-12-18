# Design: the judge writes its verdicts through `serve`

Status: proposed, 2026-12-17 (AB-565).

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
| `match judge` run row | same; start, every 100 pairs, finish | `runs` | no |
| `fetch` (OAI-PMH, RSS, Atom, stream pull) | daily run, backfill | `papers`, `paper_categories`, `harvests`, `harvest_subsets`, `oai_sets`, `stream_cursors`, `runs` | no |
| `match digest` | daily run | `digested` | no |
| `match post` | every 2 minutes (`researcher-post.timer`), daily run | `posted` | no |
| `match feedback` | hourly (`researcher-feedback.timer`), daily run | `feedback`, `posted` | no |
| `run start`, `run finish` | daily run (`daily.sh`) | `runs` | no |
| `mirror index`, `mirror fetch`, `mirror extract` | by hand | `gcs_objects`, `gcs_prefixes`, `pdfs`, `texts`, `papers`, `runs` | no |
| `Db::open` | every command but `serve` | schema migration, `judgements_flags` index | no |
| `serve` | always | nothing today | becomes the writer of the judge's verdicts |

Why only the verdicts move:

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
from the database path, so it needs no configuration.

The socket is not reachable from the LAN: it is a file, not a port. `serve`
sets its mode to 0600 after binding, so only the user `serve` runs as can
connect; on the VM that is `researcher`, the user every unit runs as. The
instance directory is 0750 as well (debian/postinst).

The LAN listener (tiny_http) gets no write route. It already answers 405 to
any method but GET, and that stays.

Ruled out:

- A POST route on the existing LAN listener, restricted to a loopback peer
  address. `serve --listen` binds one address, the LAN one on the VM, so a
  local client would connect to the LAN address and its peer address would
  not be loopback. It would need a second listener on 127.0.0.1, and any
  local user could reach that. Reopen condition: writes must come from
  another host.
- A token on a LAN route. It needs a secret to provision and rotate, and a
  mistake in the check exposes writes to the LAN. Same reopen condition.

### Protocol

One JSON object per line, in each direction, over a connection the judge
keeps open for its run.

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
  whole batch with `invalid` if one fails. It accepts at most 1,000 rows and
  4 MiB per line, and answers `invalid` and closes the connection beyond
  that.
- `serve` writes nothing but `judgements` rows through this socket. It runs
  no SQL from the request.

`serve` handles each connection on its own thread, up to 8 at once; a
further connection is closed at once, which the judge treats as `serve`
being down. One write connection, behind a mutex, serves every thread.

### Batching

The judge's main thread already receives every verdict from its worker
threads (`run_jobs`). It buffers verdicts and sends the buffer when it holds
64 rows, when its oldest row is 5 seconds old, and at the end of each chunk
of up to 500 papers, before the next chunk's pending pairs are read. At the
judge's measured rate of 1.4 to 1.9 pairs a second the 5-second limit
decides, so a daily run sends about 2,000 batches instead of 13,000
transactions. The end-of-chunk flush keeps a pair from being judged twice
in one run: the next chunk's `pending` reads `judgements`.

A judge killed with SIGKILL loses its unsent buffer: at most 64 verdicts or
5 seconds of them. Those pairs have no verdict, so the next run judges them
again. Today it loses only the requests in flight.

## When `serve` is down

The judge never drops a verdict. For each batch:

1. If `serve` is marked unavailable and its retry time has not come, write
   the batch directly.
2. Otherwise connect, if not connected, send the batch and wait up to 60
   seconds for the reply (`serve` waits up to 30 seconds for the lock).
3. On `ok`, the batch is written.
4. On anything else (no socket file, connection refused or closed, a
   timeout, a malformed reply, `ok: false`), write the batch directly with
   the code path used today, drop the connection, and mark `serve`
   unavailable for 60 seconds. On `kind: schema` mark it unavailable for the
   rest of the run.

The judge logs one warning the first time it falls back in a run, with the
reason, and at the end of the run prints how many verdicts went each way.
A direct write that fails is an error that ends the run, as today.

With `serve` hanging (accepting connections but not answering), the judge
loses 60 seconds once a minute at most; its HTTP workers keep judging while
the main thread waits, up to the bounded channel's size.

### The flag

`match judge --writes serve|direct`, also read from
`RESEARCHER_JUDGE_WRITES`. The default is `serve`. `direct` writes every
verdict directly, one transaction per verdict, as before this change, and
never connects. On the VM, `RESEARCHER_JUDGE_WRITES=direct` in
`/etc/researcher/daily.env` turns the new path off without a release, since
`researcher-daily.service` reads that file. The flag is removed once the new
path has run one daily cycle on the VM.

## Upgrades

Units are not restarted on upgrade, and the database migrates one way, in
`Db::open`, on the first command after the upgrade. So after an upgrade
that raises `SCHEMA_VERSION`, an old `serve` can be running against a
migrated database, and an old judge can be running against a new `serve`.

The rule: `serve` writes a batch only when the request's `schema`, its own
`SCHEMA_VERSION` and the database's `user_version` (read inside the batch's
`BEGIN IMMEDIATE`) are all equal. Otherwise it rolls back and answers
`kind: schema`, and the judge writes directly for the rest of its run.

| Case | Result |
| --- | --- |
| New judge, old `serve` (not restarted) | `schema` differs: direct writes, one warning naming `researcher-serve` |
| Old judge, new `serve` | same |
| Database migrated under a running `serve` | `user_version` differs: direct writes |
| `serve` from before this change | no socket file: direct writes |
| A protocol change without a schema change | raise `v`; `serve` answers `invalid` to a version it does not know: direct writes |

A migration that changes `judgements` therefore cannot be written to by a
`serve` built for the old shape. `serve` still does not migrate: it opens
its write connection without `Db::open`'s migration and refuses to start if
the version differs, as its read connections do today.

After an upgrade, restart `researcher-serve` once the daily run has
migrated the database. Until then the judge writes directly, which is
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

At start, if `<db>.write.sock` exists, `serve` connects to it. If that
succeeds another `serve` owns it and this one fails to start; otherwise the
file is left from a stopped `serve` and is removed before binding.

## Showing the contention is gone

With a 30-second busy timeout, contention shows as waits, and as an error
only when a wait passes 30 seconds. SQLite's message for that error is
`database is locked`; rusqlite prints it with the code name `DatabaseBusy`.

Before and after, count over the same number of days:

```sh
grep -c -e 'database is locked' -e DatabaseBusy -e SQLITE_BUSY \
    /var/lib/researcher/logs/daily/*.log
journalctl -u researcher-post -u researcher-feedback -u researcher-serve \
    --since <day> | grep -c -e 'database is locked' -e DatabaseBusy
```

`serve` logs each batch with its row count, the time it waited for the lock
and the time to commit, so the waits are visible below the error threshold.
The judge's end-of-run line says how many verdicts went through `serve`.

## Tests

- A judge run against the fake model server, with a write listener on the
  same database, stores every verdict, and the listener reports writing all
  of them.
- The LAN listener refuses a write request (any method but GET), and the
  socket file's mode is 0600.
- A judge run with no listener, and one whose listener stops partway,
  stores every verdict.
- A batch with another `schema` is refused and written directly.

Each is mutation-checked: break the code it covers and see it fail.
