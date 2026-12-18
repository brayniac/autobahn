---
status: open
opened: 2026-12-18
updated: 2026-12-18
task: AB-1530
branch: task/ab-1530
prs: []
---

# researcher: every timer writer writes through `serve` (design)

## Goal

Make `serve` the only writer for every command a timer runs (the daily run,
a backfill judge, `match post`, `match feedback`), so several of them can
run at once without `database is locked`. This entry covers the design;
the code is split into four tasks in the design doc. It follows
[2026-12-17-researcher-writes-through-serve.md](2026-12-17-researcher-writes-through-serve.md)
(AB-565), which moved only the judge's verdicts.

Outcome open: the design is written
(`crates/researcher/docs/design-serve-writes.md`); none of its tasks is
implemented.

## Evidence

Given in the task (AB-1530), from the research VM's logs on 2026-12-18; the
logs are not in the tree:

- The daily run's `match judge` exited with
  `Error: database is locked (Error code 5)` at 10,800 of 16,762 pairs.
- The hourly `match feedback` failed with the same error at 10:01 UTC.
- During the judge's failure, writes in three separate SQLite databases on
  the VM stalled at the same time for 8 to 32 s, 15:02:40 to 15:04:33 UTC.
  Every researcher writer waits at most 30 s for the lock (`Db::open` sets
  `busy_timeout`).

Inferred, not measured: a stall shared by three databases points at a cause
below SQLite, such as the disk, not at contention between researcher's
writers. 10,800 is a multiple of 100, the judge's `runs` progress interval
(`judge.rs`), so the failing write may have been the progress update or the
verdict before it.

The AB-565 reopen condition, "the busy-error counts ... show errors from one
of them" (design-write-api.md, "Why only the verdicts move"), is met by the
feedback failure.

## Decisions

- The owner decided on 2026-12-18 that every timer writer moves, and that
  only the hand-run `mirror index/fetch/extract` and the migration in
  `Db::open` stay direct. The design marks `match judge` run rows, `fetch`
  (OAI-PMH, RSS, Atom, stream), `match digest`, `match post`,
  `match feedback` and `run start/finish` as moving, with each one's
  operations and replies (design, "Operations each writer needs").
- A retry rule replaces the judge's switch to direct writes for the rest of
  its run after one refused batch (`Writer::write`, `fell_back`, in
  `src/write.rs`). Each write is decided on its own: a `database` refusal,
  a reply timeout or a closed connection is retried with the same request
  id, waiting 0.5 s doubling to 30 s with jitter, for up to `RETRY_FOR`
  (10 min; 3 min for `match post`; no retry for the judge's progress
  updates). Only `NotFound` or `ConnectionRefused` on the socket gives a
  direct write. Same rule for every writer that moves.
- A `serve` answering `schema` or `protocol` gets a direct write: it is
  listening but cannot take the write until restarted. The package will
  try-restart `researcher-serve` on upgrade (cargo-deb
  `restart-after-upgrade` for that unit only), which answers AB-565's open
  question 3. Left to the owner as an open question.
- `serve` keeps each request id for 15 minutes so a retry after a lost reply
  is not written twice. The residual cases, after a `serve` restart, are
  listed per operation; the worst are an orphan `running` row and one extra
  harvest attempt.
- Protocol version 2 with an operation name per request; `SCHEMA_VERSION`
  unchanged. Every version 2 request carries an empty `judgements` field so
  a 0.9.6 `serve` parses it and answers `protocol version 2, not 1`, which
  the client treats as a version skew. A version 2 `serve` still takes the
  0.9.6 judge's version 1 batches.
- `MAX_ROWS` (1,000) and `MAX_LINE` (4 MiB) stay; the client splits writes
  at 1,000 rows or 1 MiB of JSON, with the stream cursor only in the last
  chunk. `MAX_CONNECTIONS` goes from 8 to 32.
- `serve` writes from one thread with a queue of 256; a request queued over
  45 s is refused unwritten, so stalls show as retried refusals and are
  logged with their queue, lock and commit times.

## Ruled out

- A durable request-id table written with each request: exactly-once across
  `serve` restarts, but it raises `SCHEMA_VERSION`. Reopen if orphan `runs`
  rows or double-counted harvest attempts appear.
- Group commit of queued requests in `serve`. Reopen if queue waits show
  requests waiting behind each other outside stalls.
- Keeping AB-565's fallback to direct writes for the rest of a run: it puts
  direct writers beside a listening `serve`, against the owner's decision.
  The AB-565 review's concern, that retrying a hung `serve` costs
  throughput, is accepted: a hung `serve` now fails the write after
  `RETRY_FOR`.

## Found while designing

- `match judge` takes `<db>.judge-lock`, so a backfill judge on the same
  database makes the daily judge fail whatever path writes take. The
  owner's example of the two running together needs a decision on that
  lock (design, "Open questions" 1).
- The AB-565 writer table listed `runs` under `fetch` and `posted` under
  `feedback`; neither writes them (`runs::start` callers: `judge.rs`,
  `mirror.rs`, `main.rs`; `run_feedback` only inserts into `feedback`).

## Review findings

A fresh agent reviewed the first draft (a16cf99c) against the code and
reported 16 findings; all were answered in the doc:

- The digest could record flags as reported that were in no file: a split
  `digested.record` with a failed later chunk, or a request committed after
  the client gave up and removed the files. Now `digested.record` is never
  split (up to 20,000 rows), and when the outcome is unknown the files are
  kept, so the worst case is a flag reported twice.
- Caching refusals by request id would answer every retry with the same
  refusal; only `ok` and `conflict` are cached.
- A per-write `RETRY_FOR` let a hung `serve` push a post run past its
  10 min `TimeoutStartSec`; post and feedback now have a budget per run.
  The judge's failure path would have retried three times (failed write,
  flush on return, `runs.finish`); it now retries nothing after a failure.
- Smaller corrections: replayed paper upserts bump `seq` through the
  `papers_seq_update` trigger; `stream.apply` takes its time from the
  client; `MAX_PAGE_LAG` turns a fetch write retried over 5 min into an
  incomplete day; `serve` handles no signal, so a stop leaves its socket;
  `--writes` has a default, so it must become optional for
  `RESEARCHER_WRITES`; `backfill.sh` has no unit; the serve restart goes
  through cargo-deb's `restart-after-upgrade`, and `tests/package.sh` needs
  a disposable VM; the busy count leaves out `serve`'s own log; `fetch-lock`
  noted; version 1 support only if 0.9.6 is released first; `db.rs` already
  documents that an existing flags index costs no write lock, so that task
  item was dropped.

## Left to do

- The owner's three open questions in the design.
- Implementation tasks 1 to 4 in the design, task 1 first.
- After task 1 ships, count `database is locked` over 7 days before and
  after, as the design's "Showing it works" says.
