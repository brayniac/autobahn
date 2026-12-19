---
status: shipped
opened: 2026-12-18
updated: 2026-12-18
task: AB-1530
branch: task/ab-1530
prs: [242, 243, 244, 246, 247, 248, 249]
---

# researcher: every timer writer writes through `serve` (design)

## Goal

Make `serve` the only writer for every command a timer runs (the daily run,
a backfill judge, `match post`, `match feedback`), so several of them can
run at once without `database is locked`. This entry covers the design;
the code is split into six tasks in the design doc. It follows the AB-565
entry, [writes through serve](2026-12-17-researcher-writes-through-serve.md),
which moved only the judge's verdicts.

Outcome open: the design is written
(`crates/researcher/docs/design-serve-writes.md`); tasks 1 (AB-1624),
2 (AB-1625), 3 (AB-1626), 4 (AB-1627) and 5 (AB-1628) are implemented,
below, and task 6 is not.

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

These failures do not meet the AB-565 reopen condition, "the busy-error
counts ... show errors from one of them" (design-write-api.md): it is about
errors after AB-565 ships, and neither failing process had it. The first
draft of this entry and the task body said it was met; the reason for the
design is the owner's decision below.

## Decisions

- The owner decided on 2026-12-18 that every timer writer moves, and that
  only the hand-run `mirror index/fetch/extract` and the migration in
  `Db::open` stay direct. The design marks `match judge` run rows, `fetch`
  (OAI-PMH, RSS, Atom, stream), `match digest`, `match post`,
  `match feedback` and `run start/finish` as moving, with each one's
  operations and replies (design, "Operations each writer needs").
- A retry rule replaces the judge's switch to direct writes for the rest of
  its run after one refused batch (`Writer::write`, `fell_back`, in
  `src/write.rs`). Each write is decided on its own: a `database` or
  `pending` reply, a reply timeout or a closed connection is retried with
  the same request id, waiting 0.5 s doubling to 30 s, for up to `RETRY_FOR`
  (10 min; no retry for the judge's progress updates). `match feedback` has
  10 min for the whole run. A direct write follows only no `serve`
  listening (`NotFound`, `ConnectionRefused`, a socket path too long to
  bind) or a `serve` that answers `schema` or `protocol`. Same rule for
  every writer that moves.
- A `serve` answering `schema` or `protocol` gets a direct write: it is
  listening but cannot take the write until restarted. The lead decided
  this on 2026-12-18. The package will try-restart `researcher-serve` on
  upgrade (cargo-deb `restart-after-upgrade` for that unit only; false for
  every unit today, `Cargo.toml`), in the same task and release as
  protocol 2, which answers AB-565's open question 3.
- The judge lock becomes claims per pair held in `serve`'s memory. The
  owner asked on 2026-12-18 why not a lock per paper; the lead decided on
  claims handed out by `serve`. The key is the `judgements` primary key
  (paper, profile, model, prompt hash), so judges of different models or
  prompts never wait on each other. `<db>.judge-lock` is taken shared by a
  claims judge and exclusive by a judge with no `serve`, so the two kinds
  exclude each other; a judge never changes mode during a run. `--labels`
  runs use claims too.
- Claims live on one connection per judge that stays open for the run, and
  `serve` drops them when it closes (lead, after the review of 74b885a6).
  This replaced claims with a 10 min expiry renewed every 2 min: the kernel
  closes a dead process's socket at once, so the expiry, the renewal
  thread and the wait after a killed judge go. A claims connection is
  exempt from `IDLE_TIMEOUT` and counts against `MAX_CONNECTIONS` (32). A
  paused judge keeps its claims.
- A judge that cannot take claims goes on without them and tries again at
  the next slice (lead, after the fifth review). The previous revision had
  a thread that watched the connection, stopped model requests when it
  closed, and ended the run after 10 min without `serve`. That ended a run
  of hours to avoid duplicate model requests, which cost at most one slice
  per overlapping judge after a restart, and more during an outage.
- Claims are taken in slices of at most 512 pairs and released after the
  slice's verdicts are committed, replacing a claim per 500-paper chunk: a
  chunk over 17 profiles is 8,500 pairs, 75 min to 3.8 h of judging, and a
  reply for a whole chunk passes the client's 64 KiB reply limit at about
  26 profiles.
- A judge waiting for pairs another judge holds fails after 1 h in which
  the number it waits for did not fall (replacing a 2 h cap from the end
  of its range), so a slow holder never fails it. A run stopped after 10
  failed requests skips the wait.
- A second verdict for a pair keeps the first (`ON CONFLICT DO NOTHING`).
  The upsert was last write wins, which the earlier revision called
  idempotent; the first verdict may already be in a digest or behind a
  posted task.
- A judge's start probe retries `ConnectionRefused` for 60 s, so a judge
  started during a `serve` restart does not take the exclusive lock for its
  whole run.
- `serve` maps errors by SQLite result code: busy, locked,
  `SQLITE_PROTOCOL` and stopping are `database` (retried); constraint and
  validation errors are `invalid`; `SQLITE_FULL`, `SQLITE_IOERR`,
  `SQLITE_CORRUPT` and the like are a new `storage` kind, which fails the
  write at once with no direct write. Version 1 maps every write error to
  `database` (`answer` in `write.rs`).
- `match post` has a deadline 3 min after the process starts. It stops new
  pairs and every write attempt but `posted.set_task_ref`, which keeps its
  own 180 s (`REF_RETRY_FOR`) because `create_task` has already run. So a
  run ends within 9 min, and the unit's 10 min cannot cut it between
  `create_task` and `set_task_ref`. Reaching the deadline is not a failure.
- The disk stalls are handled separately; this design survives them but
  does not remove them.
- `serve` keeps each request id for 15 minutes so a retry after a lost reply
  is not written twice. The residual cases, after a `serve` restart, are
  listed per operation; the worst are an orphan `running` row and one extra
  harvest attempt.
- Protocol version 2 with an operation name per request; `SCHEMA_VERSION`
  unchanged. Every version 2 request carries an empty `judgements` field so
  a 0.9.6 `serve` parses it and answers `protocol version 2, not 1`, which
  the client treats as a version skew. A version 2 `serve` takes the 0.9.6
  judge's version 1 batches unconditionally: 0.9.6 was released in
  autobahn 0.1.31 (PR #241), so version 1 peers are deployed, and this
  work ships in a later researcher version.
- A `digested.record` is one request of at most 20,000 rows; a larger
  digest fails before it writes a file and names
  `RESEARCHER_WRITES=direct`. Committing a digest in parts, in the second
  revision, was dropped. The digest removes its files after a definite
  refusal only if no attempt had an unknown outcome.
- `MAX_ROWS` (1,000) and `MAX_LINE` (4 MiB) stay; the client splits writes
  at 1,000 rows or 1 MiB of JSON, with the stream cursor only in the last
  chunk. `MAX_CONNECTIONS` goes from 8 to 32.
- `serve` keeps version 1's mutex around its one write connection, which
  already makes it a single writer. A request id is marked in progress
  while it is written, and a retry that finds the mark is answered
  `pending`, so a stalled write holds one connection. Claims are answered
  from memory and never take the mutex.

## Ruled out

- A durable request-id table written with each request: exactly-once across
  `serve` restarts, but it raises `SCHEMA_VERSION`. Reopen if orphan `runs`
  rows or double-counted harvest attempts appear.
- Group commit of waiting requests in `serve`. Reopen if the logged waits
  show requests waiting behind each other outside stalls.
- A writer thread in `serve` with a queue, a 45 s withdrawal and a retry
  taking over as the waiter, in the fourth revision: the mutex already
  serialises writes, and `pending` answers a retry. Reopen if waiting
  writes use up the 32 connections.
- A non-blocking connect, for a full listen backlog: it adds a dependency
  for a case that needs an accept loop that is stuck. Reopen if a client
  is seen blocked in `connect`.
- Claims with an expiry and renewals: more states than a held connection,
  for the same result. Reopen if a judge cannot keep one connection open
  for its run.
- Committing a digest in parts held in `serve`: a lost reply or one part
  written directly leaves rows recorded for files that were removed.
  Reopen if digests over 20,000 rows become routine.
- Keeping AB-565's fallback to direct writes for the rest of a run: it puts
  direct writers beside a listening `serve`, against the owner's decision.
  The AB-565 review's concern, that retrying a hung `serve` costs
  throughput, is accepted: a hung `serve` now fails the write after
  `RETRY_FOR`.

## Found while designing

- `match judge` takes `<db>.judge-lock`, so a backfill judge on the same
  database makes the daily judge fail whatever path writes take; claims
  replace it (above).
- With `START` set, the daily judge's range does not reach back to
  November: `daily.sh` judges from the later of today minus `WINDOW_DAYS`
  and `START`. The first draft said the two ranges overlap.
- The AB-565 writer table listed `runs` under `fetch` and `posted` under
  `feedback`; neither writes them (`runs::start` callers: `judge.rs`,
  `mirror.rs`, `main.rs`; `run_feedback` only inserts into `feedback`).

## Review findings

A fresh agent reviewed the first draft (a16cf99c) against the code and
reported 16 findings; all were answered in the doc (b7fc2ff6):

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

A second review (of b7fc2ff6) found, and the revision answers:

- The 10:01 feedback failure does not meet AB-565's reopen condition
  (above).
- A run-wide budget for post would cut `set_task_ref`'s 180 s retry after
  `create_task`, leaving a task with no ref and risking a duplicate.
- Every write error mapped to `database` would retry permanent errors for
  10 min; the error mapping above.
- A socket path too long to bind means no `serve`: write directly.
- One attempt could take 120 s (connect plus reply); the attempt is now
  bounded as a whole by 60 s.
- A queue of 256 cannot fill with 32 connections; the 45 s refusal and the
  connection cap are the bounds.
- A digest over 20,000 rows failed on every run; it was then sent in
  parts that `serve` commits in one transaction (dropped in the third
  revision, below).
- The wait for `<db>.digest-lock` is bounded at 10 min.
- `runs.finish` with no retry only after a write ran out of retries.
- `dpkg-deb` is not on the workers' Macs; the package check uses `ar x`
  and `tar`.
- The tasks are split: `serve` side, client side, claims, post/feedback/
  digest, fetch, documentation; each names the existing tests that change.

A third review (of 74b885a6) found four blocking problems and twelve
smaller ones; the lead's decisions on them are above, and the revision
answers:

- A claim per 500-paper chunk held other judges for hours and its reply
  could pass the client's 64 KiB limit; slices of 512.
- Expiring, renewed claims added a thread and states a held connection
  does not need; claims on one connection.
- A digest committed in parts could leave rows for removed files; parts
  dropped.
- Version 1 support was conditional on a release that is now certain.
- A judge starting during a `serve` restart took the exclusive lock for
  its whole run; the start probe retries `ConnectionRefused` for 60 s.
- The outcomes of a mid-run `claims.take` were not stated; the doc has a
  table, and a failed release is one attempt.
- The verdict upsert was called idempotent between judges; it is last
  write wins, and the first verdict is now kept. Task 6 updates
  `design-realtime.md`, the `backfill.sh` header and the README, which
  describe the judge lock.
- The writer thread cannot answer during a stalled commit; the connection
  thread enforces the 45 s refusal.
- A non-blocking connect to a full backlog returns `EAGAIN` on Linux;
  transient.
- Post's budget did not bound a run inside the unit's 10 min; it counts
  all write time, and a 3 min deadline stops new pairs.
- `SQLITE_PROTOCOL` is `database`.
- This entry was stale on post's budget and on when writes go direct.

A fourth review (of b5f09fea, a fresh agent in the same session) found
four blocking problems, all answered in the doc:

- `digested.record` of up to 20,000 rows clashed with `MAX_ROWS` and the
  1,000-row split; it is exempt from both.
- Nothing told a judge its claims connection had closed, since it sends
  only once a slice; a watcher thread reads the connection and sets a flag
  every worker checks before a model request.
- The start probe failed every judge against a 0.9.6 `serve`, which
  answers `invalid` `protocol version 2, not 1`; that now takes the
  exclusive lock.
- Tasks 1 to 5 deferred their CHANGELOG entries to task 6 and named no
  journal entry, which `.autobahn/pre-handoff` refuses; each task carries
  its own.

And smaller ones: `RESEARCHER_WRITES` stays after the week (it is the way
out for a large digest); a judge waiting for held pairs sends a progress
update each minute so the runs page does not mark it abandoned; a digest
whose every attempt was refused unwritten removes its files; a
superseded connection thread exits so retries do not pin connection
slots; post's deadline runs on `Instant` from process start; a stopped
`serve` costs each judge start 60 s, so a backfill there sets
`RESEARCHER_WRITES=direct`; the existing `one_row_request` test helper,
the non-blocking connect's dependency, and testable hooks for the claims
tests are named in the tasks.

A fifth review (of bc9cd7a8, by the agent of the second and third) found
nothing blocking and proposed cuts. The lead took them in the last
revision:

- Removed: the thread that watched the claims connection, the 10 min stop
  without `serve`, the writer thread and its queue, post's separate 2 min
  budget, the non-blocking connect, the cap of 16 claims connections, the
  request hash and the jitter.
- Added: how `match post` exits at its deadline; closing the claims
  connection before taking again, so a judge's own pairs do not come back
  as held; a fix to `runs::load_slot`, which can hide a running judge behind
  a newer finished row; the second passage of `design-realtime.md` that
  describes the judge lock.

## Task 1: `serve` speaks protocol 2 (AB-1624)

Branch `task/ab-1624`. `src/write.rs` answers version 2 requests
(`judgements.upsert`, `runs.start`, `runs.progress`, `runs.finish`) and
still answers version 1 batches as before. Each operation runs the function
the direct path calls: `write::upsert`, and `runs::start_on`,
`update_progress_on` and `finish_on`, which `runs::start`, `update_progress`
and `finish` now wrap. Errors map by SQLite primary result code
(`write::error_kind`); an error an operation raises that is not a SQLite
error is a refused argument, so `invalid`. The request-id cache marks an id
in progress and looks it up under one lock (`Replays::begin`); a mark
dropped without an answer, as in a panic, clears the id. `MAX_CONNECTIONS`
is 32. `restart-after-upgrade = true` for `researcher-serve` only.

Decisions:

- `match judge`'s `Writer` keeps sending version 1 (`PROTOCOL_V1`) until
  task 2, so the judge works through `serve` at every commit between the two
  tasks. The design doc's task 1 now says so.
- Tests reach `serve`'s internals through `write::Settings`: `busy_timeout`
  for the `database` test, and a `before_commit` hook that holds a write (the
  `pending` test) or returns `SQLITE_FULL` (the `storage` test). Task 3's
  `IDLE_TIMEOUT` setting belongs there too.
- A line with no readable `v` is answered as version 1 answered it, since
  version 1 parsed every line first; an unknown `v` is `protocol`.
- Two README sentences said the package never restarts a unit; they are
  corrected here rather than in task 6, because this change made them false.

The review of 3e404b0d found no fault in what is written to the database.
Fixed after it: a thread that panicked kept its connection's place, so 32
panics would have closed every new connection (`Slot`; version 1 had this
too); a write that did not get the lock was logged without its waits; and
version 2's `schema` refusals, the connection limit and the 15 min eviction
had no test.

Verification: `cargo test -p researcher --test write` (ten new tests) and
`cargo test -p researcher --lib write` (four new tests) pass. The review
broke the code each of the first ten tests covers and saw each one fail. The
four added after it were checked the same way.

## Task 2: the client's retry rule (AB-1625)

Branch `task/ab-1625`. `write::send` sends one version 2 operation and
applies the retry rule: `database`, `pending`, no reply within the reply
timeout and a closed connection are retried with the same request id, 0.5 s
doubling to 30 s, until 10 min have passed since the first attempt;
`NotFound`, `ConnectionRefused` and `InvalidInput` on connect, `schema`,
`protocol` and a version 1 `serve`'s `protocol version 2, not 1` give a
direct write; anything else fails the write. `write::Client` adds the
direct write, the counts and the once-per-run log lines (info for no
`serve`, one warning naming `researcher-serve` for one that cannot take the
write). The judge's `Writer` sends its verdicts and its `runs` row through
it; `run start` and `run finish` do too. `RESEARCHER_WRITES` is
`write::Writes::from_env`; `match judge --writes` is now an `Option`, so
the variable reaches the judge when neither the flag nor
`RESEARCHER_JUDGE_WRITES` is set.

Decisions:

- The timings live in `write::Retry`, carried by `Target::Serve`, so tests
  shorten them per target and no `JudgePlan` literal changes. Tasks 4 and 5
  can pass their own `Retry` per write (`Client::write` takes an override).
- A failed progress update is one attempt (`Retry::once`) and a warning.
  A write retried until its `retry_for` passed sets `retries_used_up`; then
  `run_jobs` does not send the failed buffer again and the error path's
  `runs.finish` is one attempt. A progress update that fails does not set
  it, so one busy reply does not cost `runs.finish` its retries.
- Retries are logged by `kind`, not by `serve`'s error text, so a retried
  `database` does not put `database is locked` in a client log; the error
  that ends a write keeps the text ("Showing it works" counts those).
- Request ids come from `/dev/urandom`, with a hash of time, process and
  counter if it cannot be read; there is no random crate in the
  dependencies.
- The design said `Writer::write` already treated `InvalidInput` as a
  reason to write directly; it did, as it fell back on any error. The design
  now describes the client instead.

Verification: `cargo test -p researcher --test write` passes with ten new
tests and three changed ones. Each new test, and the changed stale-socket
and failed-write tests, failed with the code it covers broken (20
mutations, listed in the AB-1625 handoff). Two tests were changed after
a mutation survived or hung: the never-answering `serve` test uses 80
pairs so the failing write happens inside the run, and the
`RESEARCHER_WRITES` test's fake `serve` refuses at once.

The review of 9dd8604a found two faults in `write::attempt`, fixed after it:

- On macOS, setting the read timeout fails with `EINVAL` once the peer has
  closed, and a reply already received was dropped: 33 of 3,000 sends to a
  peer that replies and closes. The error is now ignored and the reply read.
- The reply timeout did not bound the send: a peer reading slowly held a
  120 KB request for 2.9 s against a timeout of 300 ms. The kernel starts
  the socket's timeout again whenever the peer reads some of a write (on
  macOS, one write of 1 MB took 5.9 s with the timeout at 300 ms), so the
  request is now sent in pieces of 4 KiB with the time left set for each.

Five tests were added: these two, a closed connection, a connect error that
is not "no `serve`", and a busy `runs.finish`. Each was seen to fail with the
code it covers broken. The log tests could miss a line when another test
reached the log call first; `logged` in `tests/write.rs` now prevents that.

Not fixed: a progress update that timed out can land after `runs.finish`
and leave an older `done` on the finished row. It needs a stall at the end
of a run and changes only what the runs page shows. Reopen if a finished run
shows a wrong count.

## Task 3: judge claims (AB-1626)

Branch `task/ab-1626`. `serve` answers `claims.take` and `claims.release`
from a table in memory (`claims::Table` in `src/claims.rs`), each claim
owned by the connection that took it and dropped when that connection's
thread ends. A connection whose first request is a `claims.*` request has
no read timeout; `IDLE_TIMEOUT` is `Settings::idle_timeout`. The judge
(`judge::run_judge`) sends the start probe (`claims::probe`), takes
`<db>.judge-lock` shared with claims and exclusive without, takes claims a
slice of 512 pending pairs at a time (`judge_claimed`), and goes back over
the pairs another judge held (`judge_deferred`). `write::upsert` is
`ON CONFLICT DO NOTHING`. `runs::load_slot` keeps an older running row
when a newer one has finished.

Decisions:

- The judge lock moved from `main.rs` into `run_judge`, because its mode
  depends on the probe and the tests run judges in one process.
  `JudgePlan::lock` names the database; `None` takes no lock, for the unit
  tests' databases in memory.
- `ClaimWaits` has a third field, `recheck_every` (1 min), the time
  between passes over deferred pairs: the tests of a held pair need it
  shorter than a minute, and the design named only `probe_for` and
  `CLAIM_WAIT` as fields.
- A connection's role is fixed by its first request: `claims.*` on a
  connection that has carried a write is `invalid`. Claims taken on a
  write connection would be dropped when the writer closes it.
- Pairs found judged after a take are released with the rest of the slice
  and taken off the run's `total`, and at the end of a window so are the
  pairs another judge finished before their chunk was read. A window two
  judges share then finishes each row with `done` equal to `total`.
- The claims connection reuses `write::exchange` (split out of
  `write::attempt`), so its sends go in 4 KiB pieces with the time left
  set for each, as task 2 found a large send needs.

Verification: `cargo test -p researcher --test write` passes with twelve
new tests, `--lib` with five (`load_slot`, the shared lock, two for the
claims table, the first verdict kept). 20 mutations of the code they cover, each
run against its test, all failed; the list is in the AB-1626 handoff.
`a_reply_is_read_when_the_peer_has_already_closed` sends 10,000 times only
on macOS, where the race it covers exists, and 100 times elsewhere.

The review of 7ecd483d ran a real 0.9.7 `serve` and found that a new judge
exited at its start against it: `claims.*` requests left `id` out, 0.9.7
cannot parse a request without it, and its `invalid` was an error where
`protocol` means "no claims". The worker's fake `serve` answered `protocol`
without parsing. `id` is now always sent, and a fake that requires it tests
this. Also fixed: `total` did not count down for pairs judged before their
chunk was read; ten newer finished rows hid a running judge; a stop during a
pass over held pairs reported none held; a `serve` that hung before its
restart used up the probe's 60 s window. Six tests were added and two
extended. The second review, of 1f549494, measured that window at about 32 s:
the probe stopped when its next doubled wait would pass 60 s. The last wait
now ends with the window, and a unit test checks its length.

Not done: the README, `backfill.sh`, `design-realtime.md` and
`match judge --help` still describe the exclusive judge lock; task 6
updates them.

## Task 4: `match post`, `match feedback` and `match digest` (AB-1627)

Branch `task/ab-1627`. `serve` answers `posted.insert`, `posted.stamp`,
`posted.prepare`, `posted.set_task_ref`, `posted.raise`, `feedback.record`
and `digested.record`, each running the function the direct path calls
(`post.rs`, `digest::insert_rows`). `run_post` writes through
`PostWrites`, which bounds every write but the task ref's by
`PostPlan::deadline`; `main` sets it to process start plus 3 min.
`run_feedback` writes through `FeedbackWrites`, which counts every write's
time against a budget of 10 min. `digest::run` through `serve` checks the
20,000-row cap, writes its files, then sends one `digested.record`.
`match digest` takes its lock with `mirror::lock_runs_waiting`.

What tasks 1 and 2 left, done here:

- `Sent::Direct` carries `unknown_outcome`, and `write::Client` sets
  `may_have_written` when a failed write may have landed: an attempt with
  no reply, then a direct write that failed. The digest keeps its files
  then.
- `serve` refuses a version 2 line that ends at the connection's close
  with no newline (`handle` in `write.rs`). Its client may have run out of
  time before the newline and counted the attempt as not sent.
- `Client::write_or_conflict` returns a `conflict` to its caller; an
  operation's own refusal is the error type `write::Conflict`.
- A test sends a conflicting `posted.insert` twice with one id, with the
  conflicting row deleted between, and gets the stored `conflict` and no
  row.

Decisions:

- `write::send` cut its last wait to the time left instead of stopping when
  the next wait would pass `retry_for`. Before, a 10 min write gave up up to
  30 s early, and a short `retry_for` with uncapped doubling ended near half
  of it, which would have cut `set_task_ref`'s 180 s and the tests' shortened
  times. This changes the judge's writes too; the design's retry rule says
  so now.
- `posted.insert` answers `inserted: false, same: true` for an identical
  row, not `inserted: true` as the design's table had; the table is
  corrected. An identical row is only a replay of the same request, since
  both post runs hold `<db>.post-lock`.
- `match feedback` stops before reading the next task once its budget is
  spent, rather than reading it and failing its write; the design said the
  latter, and is corrected. The stop is an error (exit 1).
- A pair is checked against the deadline before it starts and before each
  write. Every pair's first action is a write (`posted.insert` or
  `posted.stamp`), so either check alone stops it; the test of the pair
  start is red only with both removed.
- `PostReport::summary` and `PostReport::error`, and
  `FeedbackReport::error`, hold what `main` printed and exited with, so a
  test checks the exit decision of a run its deadline ended without
  running the binary for 3 minutes.
- The digest's lock is tried every second, or every tenth of the wait if
  that is shorter, and once more as the wait ends.

Verification: `cargo test -p researcher` passes, with 10 new tests in
`tests/autobahn.rs` (one `#[ignore]`d), 8 in `src/digest.rs`, 1 in
`src/mirror.rs`, 1 in `src/post.rs` and 4 in `tests/write.rs`. 19 mutations of
the code they cover each turned its test red; the list is in the AB-1627
handoff.

Against a real 0.9.7 `serve` (built from `v0.1.32`), the ignored test
`against_an_older_serve` runs the new `match digest`, `match post` and
`match feedback`: 0.9.7 answers each new operation `protocol`
(`unknown operation "posted.insert" in protocol version 2`), each command
writes directly, warns once naming `researcher-serve`, and exits 0. Against
the new `serve` the same commands write through it.

The review of 106063a1 ran `match post` and `match digest` over several
hundred seeds of random `serve` restarts, slow replies and database errors,
and found no second task and no recorded flag missing from a file. It found
that the digest removed its files after a reply it could not read, or an `ok`
with no result, although the rows may have been written; such a reply now
counts as an unknown outcome. Eight of its 20 mutations survived, so tests were
added for a `posted.insert` conflict, `serve` retries cut to the deadline, the
one allowance of `set_task_ref`, and a direct write that fails after a
timed-out attempt. Leaving only `posted.stamp` or `posted.raise` unbounded by
the deadline is still caught by no test.

## Task 5: `fetch` (AB-1628)

Branch `task/ab-1628`. `serve` answers `papers.upsert_records`,
`papers.upsert`, `harvests.put`, `harvests.not_attempted`,
`oai_sets.replace`, `stream.apply` and `stream.forget`, each running the
function the direct path calls (`db.rs`, `stream::apply_rows_on`,
`stream::forget_on`). The rows travel as `RecordRow`, `PaperRow` and
`StreamRow` (`write.rs`), not the parser types. `fetch_write::FetchWriter`
sends them; it splits rows with `write::split` at 1,000 rows or 1 MiB of
JSON, also when no `serve` listens and each request is written directly,
and a stream page's cursor goes only in its last request. Only with
`Target::Direct` (`RESEARCHER_WRITES=direct`) is nothing split. The four
fetch plans gain `writes`, and their reports `writes` counts, which
`fetch` logs, also when the run fails.

Decisions:

- `write::send` does not send a request over `MAX_LINE`. With a `serve`
  listening it fails at once; with none it is written directly. On macOS a
  request a few bytes over the limit got `serve`'s `invalid` reply, but at
  twice the limit the client was still sending when `serve` closed, saw a
  closed connection and retried: with the check removed, the new test ran
  its whole 10 s `retry_for`.
- An OAI-PMH or Atom page whose write fails still records the day
  incomplete with the error, as a failed direct write did; that row says
  the day needs fetching again, not that its papers are stored. An RSS
  fetch whose papers fail writes no harvest row.
- The public `Harvester::harvest_day`, `harvest_slot`, `first_page_if_empty`
  and `AtomHarvester::harvest_day` keep their signatures and write
  directly, so their 22 calls in `tests/oai.rs` and `tests/atom_fetch.rs`
  stay as they are; the runs
  (`run_fetch`, `run_atom_fetch`, `run_rss_fetch`, `stream::pull`) take the
  plan's target.
- An OAI-PMH run that falls back to Atom, and `fetch --restart`'s
  `stream.forget` and pull, use one writer, so a `serve` that cannot take
  the writes is warned about once. The first version used two, and the
  run against 0.9.7 below warned twice.
- `oai_sets.replace` is never split (one delete and insert);
  `harvests.not_attempted` is split so no request names more than 1,000
  set days.
- `harvests.put` reads the new `attempts` with `RETURNING`, which the
  bundled SQLite supports. `Db::put_harvest` runs it in an explicit
  transaction (9f844286): in autocommit, `query_row` on
  `INSERT ... RETURNING` commits when the statement is reset, and rusqlite
  drops that reset's error, so a direct fetch whose row failed to commit
  exited 0 with no row where 0.9.7 exits 1. It is the only `RETURNING` in
  the crate, and no other `query_row` writes.
- Once a write has used up its retries, the OAI-PMH and Atom walks stop,
  each later write of the run (an incomplete row, the days not attempted)
  gets one attempt, and the run fails (b065efa1), as the judge does. Before,
  a `serve` that accepted and never answered cost two full `RETRY_FOR` for
  each set-day or category-day, and the walk went on.

Verification: `cargo test -p researcher --test oai --test rss --test
atom_fetch --test stream` passes with only `writes: Target::Direct` added
to each plan literal. `cargo test -p researcher` passes, with 19 new tests
in `tests/write.rs`, 1 in `src/fetch_write.rs` and 1 in `src/harvest.rs`.
The first nine mutations, each
turning its test red, are listed in the AB-1628 handoff: no split, the
cursor in every request, a page write's error ignored in each of the
OAI-PMH, Atom and RSS paths, the cursor left out of a direct write, no
direct write after an unknown outcome, no size check, and an older
datestamp written over a newer one.

Against a 0.9.7 `serve` (built from `v0.1.32`) on a scratch database, with
a local OAI-PMH server: the new `fetch --source oai` got `protocol`
(`unknown operation "oai_sets.replace" in protocol version 2`), wrote its
3 writes directly with one warning naming `researcher-serve`, and recorded
the day complete. A pull from that `serve`'s `/stream` into a second
database, with a 0.9.7 `serve` on it, did the same for `stream.apply`, and
`--restart` for `stream.forget`. With the new `serve` on the second
database, the same pull went through it.

The review of 8a14eb5d compared databases fetched by 0.9.7, by the new
binary directly, through `serve` and with no `serve`, for OAI-PMH, the Atom
fallback, Atom, RSS and pulls; every table matched, killing and restarting
`serve` during fetches lost nothing, and it found no way for a cursor or a
complete `harvests` row to claim papers that are not stored. Its verdict
was "fix first" for the autocommit commit and the stalled walk above, a
flaky test, text that said a pulled page is one transaction and that
splitting happens only through `serve`, and 17 of its 24 mutations
surviving. The added tests (be58d856) fetch from one fake source directly
and through `serve` and compare every table, for OAI-PMH (subsets, a
skipped record, a stop with 1,199 set days not attempted, so more than one
`harvests.not_attempted`), Atom, RSS and two pulls and a `stream.forget`,
and check every `_at` time through `serve` falls in the run. Others cover
`serve`'s refusals (`as_of` with `error`, `MAX_ROWS`, set days, the
datestamp), a refused `harvests.put` for each source, a `written` that does
not match, a refused probe write, the `fetch` command reaching `serve`, and
a run against a `serve` that never answers taking between one and two
`retry_for`. 18 mutations, each applied by a script that edits the code,
rebuilds and runs the test meant to catch it, each turned that test red:
the final harvest row's error ignored for OAI-PMH, Atom and RSS;
the probe's paper write ignored (seen only in its log line, since the
subsets are requested either way); `stream.forget`, `harvests.not_attempted`
and `oai_sets.replace` made no-ops in `serve`; a subset row stored as a set
row; `records` and `skipped` swapped; `not_attempted` dropping its later
chunks; each of `serve`'s four checks removed; the client's `written` check
removed; `pulled_at` an hour early; `fetch` hard-wired to
`Target::Direct`; and `Db::put_harvest` back in autocommit. The `write`
binary passed 24 runs, 8 at once, at `ulimit -n 1024`, after two tests were
made to hold under that load (2a76c4ed).

Ruled out: a guard in `stream.apply` against a request that lands after a
newer pull's (the review's finding 7). It needs a stall of over 10 minutes,
a second fetch during it, and writes granted out of order; the design's
"Limits" records when it can happen and the reopen condition.

The second review, of ab86b8e3, found that a stalled write of a set-day's row
or of the set list still left the OAI-PMH walk without recording the days not
attempted, so a later default fetch would not reach them; every write of the
walk now stops it the same way, with one test of three cases. It also
corrected the design's account of the late `stream.apply`. Two comparison
tests gained a deleted paper, a paper with an older `harvested_at` and one
whose stored submission date an RSS fallback must keep. No test covers the
write counts logged by a run that fails.

Correction (AB-1629): the paper with an older `harvested_at` made the pull
test take its time window from an hour back, so after the second review the
mutation "`pulled_at` an hour early" no longer failed it, and three
mutations of `write_or_stop!` in `run_days` (`src/harvest.rs`) survived.
See task 6.

## Task 6: documentation (AB-1629)

The README section "Verdicts written through serve" became "Writes through
serve": the commands that write through `serve` (`fetch`, `match judge`, `match
digest`, `match post`, `match feedback`, `run start` and `run finish`), the
retry rule, `RESEARCHER_WRITES` for all of them, and a subsection "Judge claims
and the judge lock". The daily and backfill sections no longer say a second
judge always fails on `<db>.judge-lock`: a judge with claims holds it shared,
one without holds it exclusive, and a judge fails on the lock only when it or
the judge holding it has no claims. The "Upgrading" section gained the upgrade
paragraph: `researcher-serve` restarted by the package, an older judge still
holding the lock exclusive, the 60 s probe wait while `serve` is stopped.
`match judge --help` (`src/main.rs`), the comments of
`researcher-serve.service` and `researcher-daily.service`, the header of
`scripts/backfill.sh` and sections 1 and 5 of `design-realtime.md` say the
same. The last two had said the judge lock keeps two judges from judging one
pair; claims make that rare, and the first verdict is kept (`write::upsert`).

Leftovers from the review of PR #248: the design's guard against a late
`stream.apply` compares the cursor the page started from (the pull's
starting cursor would refuse every page after the first), and the doc
comment of `FetchWriter::record_not_attempted` (`src/fetch_write.rs`) says
it splits by set days, not through `FetchWriter::runs`.

Tests (`tests/write.rs`), each seen red under its mutation, applied by a
script and reverted:

- `a_pull_and_a_forget_through_serve_leave_the_tables_a_direct_pull_leaves`
  checks `stream_cursors.pulled_at` in both databases against the run's own
  start, and keeps the producer's older `harvested_at`. Mutation:
  `stream_apply` sends `at(now - 1 h)`.
- `an_oai_walk_stopped_by_any_write_records_the_days_not_attempted` gained
  two cases: the whole-set first page answers 404 (`Unreachable`), and both
  subsets of each day are stored complete, so the run writes only each
  set-day's own row. Mutations: the `Unreachable` probe's row, or the row
  of a complete set-day, written with `?` instead of `write_or_stop!`; each
  fails its case on "stopped early".
- `an_oai_walk_whose_row_is_refused_fails_without_recording_days` (new):
  `serve` answers `invalid` to `harvests.put`; the run fails with that
  error after one request and sends no `harvests.not_attempted`. Mutation:
  the macro's `if !w.retries_used_up() { return Err(e); }` removed, so the
  refusal counts as a stall.

All six tasks are merged. Tasks 1 and 2 were released in researcher 0.9.7
(autobahn 0.1.32); tasks 3 to 6 are not released.

## Left to do

- Release tasks 3 to 6, and install the release.
- Once it is installed, count `database is locked` over 7 days before and
  after, as the design's "Showing it works" says.
