# Design: post flags as they are judged

Status: approved, 2026-12-13. Tasks 1 (1a to 1c), 3 and 4 are built.
"Today" below means before task 1. This design changes how and when `match post` runs, described in
[design-feedback.md](design-feedback.md), "Posting flags as tasks"; the task
shape, the `posted` and `feedback` tables and how a lead answers are
unchanged.

## Goal

Owner direction, 2026-12-13: "I want everything about this to feel more
realtime rather than batch. It's better to have tasks trickle in as papers
are judged."

A flagged pair becomes a task in its project a few minutes after the judge
stores its verdict, whichever run judged it: the daily run, the retry run,
a backfill or a re-judge after a profile edit.

## Where the time goes today

Measured figures are from the task description and
design-feedback.md; the rest is read from the code.

| Step | When | Delay it adds |
| --- | --- | --- |
| arXiv announces new papers | about 20:00 US Eastern, Sunday to Thursday: 00:00Z in summer, 01:00Z in winter | |
| `fetch` | 14:00Z (`researcher-daily.timer`) | up to about 13 to 14 hours |
| `match judge` | right after the fetch | about 13,000 pairs at 1.4 to 1.9 pairs/s: about 2 to 2.6 hours |
| `match digest`, `match feedback`, `match post` | after the judge exits | every flag waits for the end of the judge run |

The judge reads its window newest submissions first, 500 papers at a time
(`CHUNK_PAPERS` in src/judge.rs), so the newest papers are judged first.
Their flags still wait for the run to end, because `match post` reads
`digested`, which only `match digest` writes, which runs after the judge.
A backfill's flags wait for the next daily run, up to a day.

So a flag is posted about 15 to 17 hours after arXiv announced its paper.
Of that, about 13 hours is the fetch waiting for 14:00Z and up to about 2.5
hours is the flag waiting for the rest of the judge run.

Two delays are not in that figure, and this design keeps both:

- A fetch served a cached page from before the announcement (the OAI-PMH
  endpoint sits behind a CDN) does not see the new day. Its papers wait
  for the fetch in `researcher-daily-retry.timer`, about 6 hours later.
- `match judge` takes `<db>.judge-lock`. Without claims from `serve` (no
  `serve` listening, one that cannot take claims, `--writes direct` or
  `RESEARCHER_WRITES=direct`) it takes the lock exclusive, and a daily run
  whose judge finds it held judges nothing. A backfill, or a re-judge of the
  60-day window after a profile edit (about 18 hours), holds the lock for its
  whole run, so a day's papers can wait up to a day for the next daily run that
  gets the lock. Since AB-1626 a judge with claims holds the lock shared, so
  two judges with claims run at once and this delay arises only when one of
  them has none ([design-serve-writes.md](design-serve-writes.md), "Judge
  claims").

## Design in one paragraph

The judge does not change and has no code path to autobahn. `match post` reads
its candidates from `judgements` instead of `digested`: each mapped pair
whose verdict from the instance's model, under the profile's current
prompt, is strong or weak, and that was not already reported before
`post_from`. A new systemd timer runs `match post` every 2 minutes, and
another runs `match feedback` hourly; `daily.sh` keeps running both after
its digest, as a catch-up for instances with no timer. The
daily run moves from 14:00Z to shortly after arXiv's announcement reaches
the OAI-PMH endpoint. The digest is kept as it is. No schema version is
needed.

The timers ship first, before `match post` changes where it reads
candidates. With the timers alone, `match post` still reads `digested`, so
a flag posts within about 2 minutes of the digest that reports it, and a
backfill, which digests each day as it finishes judging it, posts day by
day.

## What changes for the owner

- Flags become tasks within minutes of the step that makes them candidates:
  the digest after the timers ship, the judge after the candidate change.
- Every flag is still posted, strong and weak, with no cap.
- Some flags a digest shows are never posted (section 1):
  - a flag given under a profile's old prompt, on a paper the judge no
    longer reaches: older than `WINDOW_DAYS`, or before `START` in
    `daily.env`;
  - a flag judged by a model other than the instance's, such as a backfill
    run with another `MODEL`. `match post` logs a warning with their count.
- A task can exist for a flag no digest has shown yet (section 4).
- A post that fails the same way every time (an HTTP 400 on one paper's
  abstract) is retried every 30 minutes, with a warning in the journal each
  time. Once its judgement is more than 7 days old it is tried only by the
  daily runs, and it no longer makes the post unit fail (section 2). An
  outage still fails the unit, whatever the age of the rows (section 2).
- Mapping an existing profile to a project (adding its `autobahn` key)
  makes every flag it has a candidate at once: every digested flag since
  `post_from` until task 3, then every flag judged under its current
  prompt, which a backfill can take past 60 days. Most of their judgements are more than 7 days old, so a
  failure on one of them, a transient one included, is a warning from its
  first failure, and the pair waits for the next daily run. An
  `Unreachable` failure (autobahn down or hanging) is the exception: it
  fails the unit as for any other row (section 2).
- A change to the judge's built-in instructions in a release changes every
  profile's prompt hash, as a profile edit does: until the window is
  re-judged under the new hash (about 18 hours), no flag under the old
  hash is posted (section 1).

## 1. Posting at judge time

### Which verdicts post

Strong and weak, as today: every flag is posted with no cap (owner's
decision, 2026-12-10, in design-feedback.md). Weak flags are 92% of flags
(890 of 964 flags as of 2026-12-13), so posting only strong flags would post
about one task in thirteen (74 of 964). That would reverse the owner's
decision, and it is independent of when posting happens, so this design does
not make it.

There is no cap on volume either (owner's decision, 2026-12-13). A
backfill or a profile edit, which re-judges the 60-day window, can flag
hundreds of pairs, and each becomes a task within minutes of being judged
instead of a day later. A per-project limit on tasks created per UTC day,
with the rest created on later days, was considered and ruled out by the
owner: it delays a backfill's flags by as many days as the backfill is
over the limit, and the open `research-flag` count per project already
shows whether leads keep up.

One rule is added: a flag is posted only if its verdict was given under the
profile's current prompt hash (the `prompt` column of `judgements` equals
the hash computed for the profile as loaded for the run). The hash covers
the binary's built-in instructions and request template as well as the
profile (`Prompt::new` in src/judge.rs), so a release that changes those
changes every profile's hash. Installed while a judge runs, the new binary's
`match post` does not post the flags the old judge goes on storing, and
every profile's flags wait for a re-judge as after a profile edit. The
release notes say when a release changes the hash. Today `match post` posts
whatever `match digest` reported, and the digest takes each pair's latest
verdict under any prompt. After a profile edit, a pair not yet re-judged
still has its old-prompt verdict. Under a 2-minute post timer, those old
flags would be posted during the hours the re-judge takes, and some of them
the new prompt rates none. With the rule, they wait until the re-judge
reaches them, and are posted only if the new prompt also flags them. The
daily run judges papers from the later of `WINDOW_DAYS` ago and `START`
(scripts/daily.sh, `since`). A flag under an old prompt on a paper outside
that range is never re-judged and so never posted; it is still in the digest
it appeared in. So under this rule some digested flags are never posted,
where today's sweep posts them. Re-judging such a paper takes a backfill
over its dates.

### The candidate set

`match post` creates no task while the current UTC date is before
`post_from`; recovery of NULL refs and raises go on as today, since their
pairs were posted under an earlier `post_from`. From that date on, it
creates a task for a pair when all of these hold:

- its profile has an `autobahn` project key in the run's profiles;
- its paper is not deleted;
- its judgement from the judge model under the profile's current prompt
  hash is `strong` or `weak`. There is one such row: the primary key is
  (paper_id, profile, model, prompt), and a second verdict for the pair
  keeps the first (`write::upsert`, `ON CONFLICT ... DO NOTHING`, since
  AB-1626; before, it replaced it). A second verdict arises only if two
  judges judge the same pair under the same hash at once, since `pending`
  skips pairs already judged under the hash. Claims from `serve` make that
  rare, not impossible: a `serve` restart frees every claim while the
  judges that held them are still judging, and a judge whose claims request
  fails twice judges that slice without claims. The query must not take the
  newest row across prompts, as
  `digest::pending`'s `max(judged_at)` does. The model is chosen as `match
  judge` chooses it: `--model`, else `RESEARCHER_LLM_MODEL`, else `[judge]
  model` in config.toml; `match post` has no `--model` today and gains
  one. `match feedback` takes no model and needs none. The post and
  feedback units run a script (`scripts/post.sh`, using lib.sh as
  `daily.sh` does) that passes `--instance "$INSTANCE"` to both commands,
  and `--model "$MODEL"` to `match post` only when `MODEL` from
  `/etc/researcher/daily.env` is non-empty. `daily.sh` passes
  `${MODEL:+--model "$MODEL"}` to `match post` as it does to `match
  digest`. So the post sees the model the judge used. Flags from any other
  model are not posted. Each run counts the mapped pairs flagged under the
  current prompt by another model that have no `posted` row and pass the
  other rules, and prints the count in its summary line. When some of
  those judgements are under 24 hours old, it also logs a warning naming
  the models and the count. So a backfill run with the wrong `MODEL` gives
  a warning for a day after its last verdict, and a model comparison left
  in the database does not give one every 2 minutes forever. It does not
  exit 1, because a fresh instance, the first hours after a model change
  and a model comparison are all in that state;
- it was not reported before `post_from`: there is no `digested` row for the
  pair with `digest < post_from` at the same verdict or a stronger one
  (`strong` covers both; `weak` covers `weak`).

The date gate and the last rule reproduce what `post_from` means today,
"flags first reported on or after this date", without needing a digest
date. Without the date gate, a `post_from` set in the future (README's
example sets one) would not hold back flags judged before it, which today
are digested with a date before `post_from` and never posted:

| Pair | Today | This design |
| --- | --- | --- |
| weak, digested before `post_from`, still weak | not posted | not posted |
| weak, digested before `post_from`, now strong | digested again as strong after `post_from`, posted | not covered (weak does not cover strong), posted strong |
| flagged after `post_from`, not yet digested | posted after the next digest | posted within 2 minutes |
| flagged, digested after `post_from` | posted | posted |
| flagged and digested before a future `post_from` | never posted | not posted before `post_from` (date gate), then covered by its `digested` row, never posted |

`match post` collects the candidate rows into a `Vec` before its first
write, as `candidates` in src/post.rs does today. A read statement left open
across a write in the same connection would start the read transaction
before the judge's later commits, and the write would then fail with
`SQLITE_BUSY_SNAPSHOT` instead of waiting on the busy timeout.

Rows already in `posted` are handled apart from the candidate set:

- Every row of kind `flag` with a NULL `task_ref` whose profile is
  mapped goes through recovery (`find`), whatever the pair's current
  verdict or prompt and whatever the date against `post_from`, once its
  last attempt is at least 30 minutes old (section 2). Today these rows are
  reached through `digested`, whose rows persist, so they are always
  retried. Reading candidates from `judgements` alone would drop a pair
  whose create response was lost and whose verdict under the current
  prompt is none or not yet given; its task, if it exists, would never be
  recorded or have its answer read. If `find` finds the task, its ref is
  recorded. If not, and the pair is a candidate, the task is created with
  its current verdict. If not, and the pair is not a candidate, the row is
  kept and searched again 30 minutes later. Deleting it was ruled out:
  `find` misses a task that exists when a lead retitled it, when the token
  belongs to another autobahn instance with a project of the same key, or
  when a timed-out `create_task` commits after the search, and a deleted
  row would lose that task's answer. Such rows need a lost response and a
  verdict change together, so they are expected to be rare; each costs one
  `search_tasks` every 30 minutes. A row whose profile is unmapped is
  skipped, as today. Rows of kind `sample` (recall samples,
  design-feedback.md, not built) are outside this design; the task that
  builds them decides their recovery.
- The 30-minute wait is there because `search_tasks` can miss a task that
  exists: a `create_task` whose client timed out can still commit on the
  server after the next run's search, and I do not know whether autobahn's
  search lags its writes. Today the next run is a day later, so neither
  matters. With a 2-minute timer the next run could search before the task
  is visible and create a second one. The wait is counted from the last
  attempt on the row, so it also covers a recovery that created the task
  again and timed out. A fresh candidate has no `posted` row and is not
  delayed by this.
- A row with a ref and verdict `weak` whose pair is now strong under the
  current prompt gets the raise, as today, on the first run that sees the
  strong verdict once its row's `posted_at` is at least 30 minutes old. Each
  raise attempt sets `posted_at` to the attempt's time, so a failed raise is
  tried again 30 minutes later (section 2). A raise on a task created less
  than 30 minutes before the strong verdict waits until the task is 30
  minutes old.
- Any other row is skipped.

### Who posts

Only `match post`, single-threaded, under `<db>.post-lock`, run by
`researcher-post.timer` every 2 minutes (section 3), by `daily.sh` after
the digest, and by hand. The
judge's workers do not post; they never did write to the database either
(results go over a channel to the main thread, which calls `record`).

The posting protocol is the existing one: insert the `posted` row with
`task_ref` NULL and commit, set `posted.verdict` to the verdict being sent,
call `create_task`, then record the ref. `posted_at` changes meaning: it is
taken from the clock at each write instead of once at the start of the run
(today every row a run inserts carries the run's start time, `Utc::now()` in
src/main.rs), and `create` sets it together with `posted.verdict` before
each `create_task` call, recovery sets it before each `find`, whatever
the `find` returns, and a raise sets it before its `get_task`. So on a row
with a NULL `task_ref` it is the time of the last attempt, and a row whose
`find` fails (a project the actor cannot see answers `search_tasks` with a
tool error) waits 30 minutes like one whose create fails; on a row with a
ref it is the time of the `create_task` call that made the task, of the
`find` that found it, or of the last raise attempt. `match feedback` orders
its reads by it, which needs no particular meaning. `posted.prompt` changes
meaning: it becomes the prompt hash of the judgement the task was created
from, which is by the instance's model under the profile's prompt at the
time. Today it is the hash of the pair's latest judgement by any model
(src/db.rs, the comment on the v11 tables); the comment changes with the
candidate task. Old rows keep the old meaning, and nothing reads the column
to decide what to post.

So at-most-once rests on the same two facts as today:

- Only one poster runs at a time. `match post` takes `<db>.post-lock`
  (src/main.rs), and there is one database per instance. Two timers firing
  together, or a hand-run `match post` during a timer run, cannot both
  post. The guarantee is per instance, as today: two instances posting to
  one autobahn project, or a profile renamed after its pairs were posted,
  each create a second task for a pair. Under this design that second task
  appears minutes after the judge instead of a day later.
- A killed run leaves at worst a `posted` row with `task_ref` NULL. That
  covers a kill between the insert and `create_task`, a `create_task` whose
  response was lost, and a kill between `create_task` returning and the ref
  being recorded. The first run 30 minutes after the last attempt
  searches the project for the paper's arXiv link before creating the task
  again.

The known gap in recovery is unchanged: a lost task is not found, and a
second one is created, if before the recovering run a lead retitles it,
edits the link out of its body, or gives it another profile's
`research-<profile>` label. The window is until the first run that reaches
autobahn 30 minutes after the last attempt. A create response is usually
lost to a timeout or an outage, so that run can be hours later; when
autobahn is up it is about 30 minutes later, instead of the next day.

The judge and the poster run at the same time against one SQLite database
in WAL mode with a 30-second busy timeout (src/db.rs). The poster's read
does not block the judge's writes. The judge and the poster write
single-row statements. `match digest` holds a write transaction while it
writes its files to the NFS share (src/digest.rs, `run`), and a hard mount
blocks during an NFS outage, so a poster write can wait past the busy
timeout. A failed `posted` insert in `run_post` skips that pair, which does
not count toward ending the run (section 2). A failed `feedback` insert in
`run_feedback` skips that task the same way and counts it in `failed`. A failed write of the
ref after `create_task` leaves a NULL ref, which recovery handles, but
`set_task_ref` retries on `SQLITE_BUSY` for 3 minutes first
(`REF_RETRY_FOR` in src/post.rs; the last try can add its own 30-second
wait), so recovery is not the normal path. A verdict the judge stores after the
poster has read its candidates is posted by the next tick.

A database that stays locked does not end a post run early. Each pair's
first write waits the 30 seconds and fails, so about 20 pairs fill the post
unit's `TimeoutStartSec=10min` and systemd stops the run; a ref write that
was being retried when the lock was taken uses up to 3.5 of those minutes.
No request is sent for a pair whose first write failed, and a pair never
attempted is left with no row, so the next tick takes it again. There is no
stop rule for a locked database.

### Alternatives ruled out

- A poster thread inside `match judge`, fed by a channel from the result
  loop. It would post seconds after the verdict instead of up to 2 minutes
  after. Ruled out because the judge would need the autobahn settings and a
  client, its exit status would mix judge and post failures, and it would
  hold `<db>.post-lock` for the hours the judge runs, so a hand-run `match
  post` could not run; or it would contend for the lock with the timer. The
  latency gained is under 2 minutes on a pipeline whose fetch delay is
  hours.
- An outbox table the judge writes in the same transaction as the verdict.
  The outbox is already derivable: flagged judgements with no `posted` row.
  A second table would have to be kept consistent with re-judges (a pair
  that turns none before it is posted) and would take a schema version.
- Posting from `digested` with a digest after every judge chunk. It would
  write a digest file per chunk of 500 papers (a few a day, hundreds during
  a re-judge) and keep posting tied to a step that has nothing to do with
  it.
- A systemd path unit on the database file. The WAL file changes on every
  verdict, so it would fire on every write, flags or not.

## 2. autobahn down or slow

The judge has no code path to autobahn, so autobahn being down or slow
cannot make it fail, stall or lose a verdict. That is the main reason for
keeping posting out of the judge.

`match post` today continues to the next pair after a failed call. With a
60-second client timeout (`TIMEOUT` in src/autobahn.rs) and hundreds of
candidates, a run against an autobahn that accepts connections and never
answers would take hours, and the timer's next starts would do nothing
while it holds the lock. Change:

- Three consecutive pairs that each fail with autobahn unreachable end the
  run: a connection error, a connection closed with no response, a timeout,
  an HTTP 5xx, or a status that
  applies to every call (401 for a revoked token, 429, and 404 for an
  expired session, which the client does not re-initialize). Pairs not
  reached are tried on the next tick. Any other failure (a tool error,
  another HTTP 4xx, a JSON-RPC error, a local error such as a failed
  `posted` write) skips the pair and neither counts nor resets the count.
  The count resets when a pair completes, not on each successful call, so
  a server that answers `search_tasks` and times out on `create_task`
  still ends the run. Today all of these reach the caller of `call` as
  `CallError::Transport(anyhow::Error)`, with the HTTP status only in the
  message text, and `Client::connect`, which sends `initialize`, returns
  `anyhow::Result` (src/autobahn.rs). `CallError` gains `Unreachable` (a
  reqwest error with `is_connect()` or `is_timeout()`, a send that fails
  with `is_request()`, a 5xx, or one of the statuses above) and
  `Http { status }` for any other status, and the client returns the status as a value. `connect` returns `CallError` too,
  so a refused connection or an `initialize` timeout is `Unreachable`; a
  failed `connect` ends the run at once, since no pair can be posted
  without a session. A connection closed with no response
  (`is_request()`) counts because it applies to every call while autobahn
  is down behind something that still accepts connections, such as a port
  forward, and to a request in flight when the server stops. A stopped
  server reached directly refuses the next connection, which counts anyway.
  A response cut off partway through its body is a per-pair failure.
  Ending at the first
  transport error, or counting failures of any kind, was ruled out:
  failures that belong to one pair or one project come in groups (a paper
  flagged under three profiles whose abstract gets an HTTP 400, a profile
  whose `autobahn` key names a project the actor cannot see), and would
  end every run at the same place, so the pairs after them would never
  post.
- Cost of an unreachable autobahn: connection refused ends the run at
  `connect` with no wait, and a server that accepts and never answers costs
  one 60-second timeout on `initialize`. A server that answers `initialize`
  and hangs on tools costs three pairs, each one timeout (3 minutes), plus
  any time those pairs spent in a slow `search_tasks` that answered. A
  slow server that always answers is bounded by `TimeoutStartSec`, not by
  the count.
- `match post` connects only when it has something to do: candidates with
  no `posted` row, rows with a NULL `task_ref` that are due under the
  retry schedule below, or raises that are due. A tick with nothing due
  makes no request.
- `researcher-post.service` has `TimeoutStartSec=10min`, so a run that
  hangs anyway is killed. A kill during `find` leaves only
  the row's `posted_at` moved, so its next attempt is 30 minutes later.
  The kill leaves at worst a NULL `task_ref` row, which
  recovery handles.

What retries unposted flags:

- A flag with no `posted` row: the next tick of `researcher-post.timer`, 2
  minutes later. A run that ends on `Unreachable` stops before it inserts
  a row for the pairs it did not reach, so a flag judged while autobahn was
  down is posted by the first tick after autobahn returns.
- A row with a NULL `task_ref` (its create failed, timed out or was
  killed): any run, timer or `daily.sh` or by hand, 30 minutes after the
  last attempt on it (section 1), and every 30 minutes after that while it
  stays NULL.
- A raise that failed: any run 30 minutes after the attempt, and every 30
  minutes after that while it fails. The raise uses the same rule as a
  NULL-ref row: each attempt sets `posted_at` (section 1).

The retry state is the `posted` row and its `posted_at`; there is no other.
A pair that fails the same way on every attempt (an HTTP 400 on its
abstract, a raise refused on a task a lead has finished and `match
feedback` has not read yet) or an orphan NULL-ref row whose task is not
found costs one attempt every 30 minutes, 48 a day, until the row is old
(below), each with a warning in the journal. The run that makes the attempt exits 1, and the ticks between
succeed, so `systemctl --failed` shows the post unit failed for 2 minutes in
every 30 and the journal shows the warning. A NULL-ref row left by an outage
is posted within 30 minutes of autobahn returning. The rows an outage leaves are the
pairs a run reached before it ended: up to three a tick against an autobahn
that answers `initialize` and hangs or answers 5xx on tools, after the
stop rule (task 4); before it, about ten a tick (one per 60-second timeout
until the 10-minute kill). A 2-hour outage of that kind leaves up to about
180 rows (after task 4), each recovered by one `search_tasks` and one
`create_task` once autobahn returns.

A pair that fails forever needs an end, because the operator cannot retire
its row today (deleting a NULL-ref row makes the pair a candidate again),
and a unit that fails every 30 minutes forever stops being a sign of an
outage. So a row is old once the judgement it was posted for is more than
7 days old. Which judgement that is depends on where candidates come from:

- Task 1, candidates still read from `digested`: the `judged_at` of the
  latest judgement by any model for the pair at the digested verdict
  (`strong` for a raise). That is the row the prompt subquery in
  `candidates` (src/post.rs:86-89) selects, so task 1 reads its
  `judged_at` in the same subquery. A re-judge under a new prompt that
  gives the same verdict makes the row young again, and so does a
  judgement at the same verdict by another model (a model-comparison
  backfill); task 3 removes both, because its age is per prompt and per
  model.
- Task 3, candidates read from `judgements`: for a NULL-ref row, the
  earliest `judged_at` among the pair's judgements under `posted.prompt`;
  for a raise, the `judged_at` of the pair's strong judgement by the
  instance's model under the current prompt.
- In both, a row with no matching judgement counts as old. A comparison
  against SQL NULL is never true, so without this rule a row whose
  judgement was deleted or never matched would stay young forever.

`posted` has no column for the time of the first attempt (`posted_at` is
the last), and adding one takes a schema version, so the judgement's time
stands in for it. The judge writes a pair's judgement under a hash once and
skips pairs already judged under it (src/judge.rs, `done()` at lines
356-363, called by `pending` at line 373), so under task 3's definition
that time does not move. The first attempt follows it by about 2 minutes
after task 3, and by up to a day (the digest) before it. A pair first
attempted more than 7 days after its judgement is old from its first
failure, and is retried by the daily runs. That happens after `post_from`
is moved back, and when an existing profile is newly mapped to a project:
every flag it has becomes a candidate at once: under task 1 every
digested flag since `post_from`, and under task 3 every flag judged under
its current prompt, which a backfill can take back past the 60-day judge
window. Most of their judgements are more than 7 days old. Their
per-pair failures, transient ones included, are warnings from the first
failure, and the pairs wait for the next daily run.

An old row:

- does not count toward `match post`'s exit status when it fails with a
  per-pair failure: a tool error, a JSON-RPC error, a local error such as
  a failed `posted` write, or an HTTP 4xx other than the statuses that
  apply to every call (401, 404 for an expired session, 429). Each run
  that has old rows prints one warning line with their count (and
  attempts, if it makes any), so researcher-post.service stops failing for
  them;
- counts as any other row when it fails with `Unreachable` (defined above): the
  failure counts toward the three-consecutive stop rule whatever the row's
  age, and a run ended by the stop rule exits 1, with or without
  `--skip-old`. Otherwise an outage would leave the post unit green
  whenever every candidate is old, as after a profile is newly mapped.
  Before task 4 adds the stop rule, an `Unreachable` failure on any row
  makes the run exit 1, so the `CallError` split moves from task 4 into
  task 1a;
- is attempted only by a run without `--skip-old`, except as a fresh
  candidate with no `posted` row, which the timer attempts once like any
  other. The post timer's `scripts/post.sh` passes `--skip-old`;
  `daily.sh` and a hand run do not. So an old row is tried at most twice a
  day by the daily run's and the retry run's catch-up, plus any hand run,
  and its failure is a warning in their journal. A daily run's post can
  find the lock held by a timer tick and skip (`--if-free`). The tick most
  likely to collide is the one posting the digest `daily.sh` has just
  written, and it can run for minutes, so `daily.sh` retries a skipped
  post every 30 seconds until it runs, for up to 10 minutes (the post
  unit's `TimeoutStartSec`, so a tick holding the lock has ended by then).
  A post still skipped after that is logged and is not a failure, and the
  old rows wait for the next daily run.

This needs no new command and no schema change. An operator command to
retire a row (`match post --forget <paper> <profile>`) was ruled out for
now: it is more surface for a rare case, and the old-row rule already stops
such a row from failing the unit.

Ruled out:

- Retrying every tick: the 720 attempts a day per failing pair above, and
  a second task when the search runs before a late-committing create.
- Handing every failing row to `daily.sh` after a few hours: `daily.sh`
  runs its post with `--if-free`, so a timer tick holding the lock makes it
  skip, and the rows an ordinary outage leaves would wait a day or longer.
  The 7-day limit above is long enough that the timer recovers an outage's
  rows; a row past it has failed for a week, and a day's wait costs
  nothing.
- A per-row attempt count with exponential backoff: it needs a new column,
  so a schema version, for a gain over a fixed 30 minutes of a few dozen
  requests a day per failing pair.
- A failed raise retried on every tick, 2 minutes apart: a raise that
  fails every time is not only an unreadable project. A raise refused on a
  task a lead finished before `match feedback` read the answer, or while
  the actor is held, would fail every tick and fail the unit 720 times a
  day. Stamping `posted_at` on a posted row is safe because its only reader
  is `match feedback`'s ORDER BY (src/post.rs, `run_feedback`), which needs
  no particular meaning (section 1).
- Old rows counting toward the exit status forever, or retried by the timer
  forever: the unit would fail every 30 minutes for a pair no one can fix
  without editing the database.

A failed run exits 1 and the unit shows failed in `systemctl --failed` and
the journal until a run succeeds.

`match post` refusing on a held lock exits 1 today. A timer tick that finds
the lock held (a hand-run `match post`, or a previous tick still running) is
not a failure. `match post --if-free` exits 3 with one log line when the
lock is held; the timer passes it, and the units set `SuccessExitStatus=3`
so the tick is not a failure. The distinct status lets `daily.sh` tell a
skipped post from a finished one and try again (above). Only the lock
being held exits 3. `mirror::lock_runs` (src/mirror.rs:60-83) returns
every lock error as an untyped `anyhow::Error`, so a held lock cannot be
told apart from an unopenable lock file without matching the message
text; `--if-free` needs a typed result and maps only
`TryLockError::WouldBlock` to 3. Any other lock error exits 1; mapped to
3, an unopenable lock file would leave the unit green while nothing
posts.
Exiting 0 on a skip was ruled out because `daily.sh` could then only tell
the two apart by parsing the log line. Because the post unit is killed after 10
minutes, a lock held by a timer run cannot hide a stuck poster for longer
than that; a lock held longer is `daily.sh`'s post or a hand run.

`match feedback` gets the same treatment: the consecutive-failure stop,
`TimeoutStartSec=30min` on its unit, `--if-free`, and its own lock,
`<db>.feedback-lock`, instead of the post lock. Today it continues after
every failed call and every failed `feedback` insert (src/post.rs,
`run_feedback`), so against an autobahn that
never answers an hourly run over 300 open tasks would take about 5 hours,
and while it held the post lock every post tick would exit 3 with nothing
posted. The two need no common lock: `feedback` has a unique index on
`task_ref`, and `match post` reads `feedback` only to skip the raise of an
answered task, where a race at worst raises a task just answered.

## 3. Fetch and judge cadence

### Fetch

The papers arrive once a weekday, when arXiv announces. Fetching several
times a day would not bring them sooner; fetching soon after the
announcement does. Move `researcher-daily.timer` from 14:00Z to a time
shortly after the new day's records appear on the OAI-PMH endpoint.

I do not know how long after the announcement that is. Task 2a measures
it by harvesting by hand, into a scratch database, every 15 minutes from
the announcement until the new day's records appear, on two announcement
evenings. The VM's `harvests` rows cannot give it: `attempted_at`
holds only the last attempt for a day, and the daily run attempts 14 hours
after the announcement.

The timer is set in US Eastern time, `OnCalendar=*-*-* HH:MM:00
America/New_York`, every day as today, with HH:MM the announcement (20:00
New York) plus the measured lag plus 30 minutes. arXiv announces at 20:00
New York all year, so a New York time stays the same distance after the
announcement across daylight saving. The cost is that on the day daylight
saving begins two starts are 23 hours apart, so researcher-daily.service's
23 h `TimeoutStartSec` drops to 22 h (task 2b). A UTC time would have to clear the
winter announcement (01:00Z), so in summer it would run an hour later than
needed. systemd accepts a time zone in `OnCalendar`, and `systemd-analyze
calendar` checks the expression (section 8). If HH:MM falls after midnight
New York time, it is the next calendar day's time, which the every-day
expression already covers.

`scripts/install-daily.sh`, which installs the launchd job on a Mac, takes
`HOUR:MINUTE` in local time, default 06:00, because launchd's
`StartCalendarInterval` has no time zone. Its default changes to the same
New York time converted to the Mac's local zone at install time (with
`TZ=America/New_York` and `date`), and the script prints the time it chose.
For a Mac in a zone that observes US daylight saving (America/Chicago,
America/Los_Angeles) that conversion stays right all year. In a zone with
other rules, including the US zones without daylight saving
(America/Phoenix, Pacific/Honolulu), it is off by an hour for part of the year, which
costs at most an hour of latency, and `HOUR` and `MINUTE` still override it.

`researcher-daily-retry.timer` stays, moved to 6 hours after the daily
timer, in the same time zone. It catches pairs the first run could not
judge (a 503 from the gateway), and its fetch picks up records whose
datestamp arrived late and a day the first fetch missed because the CDN
served a page from before the announcement. Each
extra fetch costs one request series per day that is not final, which is
the last `--refresh-days` (3) days; a third run a day is not needed for
fetch alone.

### Judge

`daily.sh` already runs the judge right after the fetch, newest papers
first, so moving the timer moves the judge with it. Expected latency after
the change, from the figures above and not measured, taking a lag of under
an hour so the timer runs at about 21:30 New York (02:30Z in winter): the
day's flags are posted between about 02:30Z and 05:00Z in winter, against
about 16:00Z to 16:30Z today. That is about 11 of the 13 hours the fetch
waits today. The two delays listed under "Where the time goes today" (a
cached page, a judge lock met when either judge has no claims) still apply.

A long-running service that fetches and judges in a loop is ruled out:

- It would hold `<db>.judge-lock` permanently, so `backfill.sh`, a hand-run
  `match judge` and a re-judge after a profile edit would fail on the lock:
  all of them while it has no claims, and those without claims while it
  holds the lock shared with claims.
  Releasing the lock between rounds makes it a timer written by hand.
- systemd timers already give the schedule, `Persistent=` catch-up after a
  reboot, the stop after `TimeoutStartSec` and the journal; a service would reimplement
  them.
- Papers arrive once a day, so a loop would spend almost every round
  finding nothing.

### The shared gateway

The judge's daily volume does not change: the same pairs are judged once
whenever it runs. What changes is the hours of the day it runs in, from
about 14:00Z to 16:30Z to about 02:30Z to 05:00Z (18:30 to 21:00 US Pacific
in winter). I do not know when the gateway's other users load the Qwen4
engines. In task 2a the lead locates the inference gateway's request
log, whose location is not verified, and reads the load by hour from it
(the gateway's journal does not log each request);
if the hours after the new time are busy, the judge's `JOBS`
(default 2) can be lowered for the daily run, which lowers its share of the
engines and lengthens the run.

### What happens to the daily run

`daily.sh` keeps fetch, judge and digest, and keeps running `match feedback
--if-free` and `match post --if-free` after the digest when `post_from` is
set. When the post exits 3 because a timer tick holds the lock, `daily.sh`
runs it again every 30 seconds until it runs, for up to 10 minutes; a post
still skipped after that is logged and is not a failure (section 2). When
`match feedback` exits 3 (the hourly feedback unit holds
`<db>.feedback-lock`), `daily.sh` logs the skip and goes on without
retrying, since the hourly unit is reading feedback at that moment; exit 3
from either command never sets the run's failure status. On the VM this is a catch-up after the judge that
usually finds nothing. It is also the only run that retries old rows, those whose
judgement is more than 7 days old (section 2). It keeps posting working where there is no post timer: an
instance under launchd on a Mac (scripts/install-daily.sh), a checkout run
by hand or from cron, or a VM where the timers were left disabled. Two
posters cannot post one pair twice (the post lock and `posted`), so the
overlap is safe. Checking from `daily.sh` that the post timer is enabled
was ruled out: it cannot work on a Mac, and on a Linux checkout without the
units it would fail every day. The post and feedback timers are installed
disabled, like the daily timers.

## 4. Digests

The digest stays as it is: a file of the flags no earlier digest reported,
written by the daily run, the retry run and each backfill day, with a part
per profile under `<digest dir>/<profile>/`. It remains the record a person
reads, and the only record for profiles with no autobahn project.

Posting no longer reads `digested`, so the two sets can differ:

- A task can exist for a flag no digest has shown yet: it is posted within 2
  minutes of being judged, and the digest runs when the judge exits. The
  next digest shows it.
- A task can exist for a flag no digest will show: the pair was posted and
  then re-judged none before the next digest ran. This needs a re-judge to
  overlap a posting window, which happens only after a profile edit. The
  task stays and its answer counts as a label, as for any flagged pair later
  judged none.
- A digest can show a flag that is never posted: an unmapped profile, a flag
  under an old prompt, or a flag reported before `post_from`.

All three are acceptable: a task does not depend on a digest having shown
the paper. The `posted` and `digested`
tables both stay, so either difference can be listed with one query.

A digest that is a summary of what was posted was ruled out: unmapped
profiles have no tasks, and the digest would lose the flags it exists to
show. Adding each flag's task ref to its digest entry, when there is one, is
a small later task (task 5 below).

## 5. A verdict changing on re-judge

The judge writes a new `judgements` row for a new prompt hash. A second verdict
for the same hash arises only in a race between two judges, which claims make
rare, not impossible (section 1); since AB-1626 it keeps the first verdict, so a
pair's verdict under one hash does not change. The poster reads the verdict
under the current hash. Cases:

| Change | Effect |
| --- | --- |
| new hash, still flagged at the same verdict | no change; `posted` has the pair |
| weak to strong, no answer recorded | the raise, as today: `get_task`, set priority 2 only if it is 3, then `posted.verdict = 'strong'` |
| weak to strong, answer recorded | no raise, as today |
| strong to weak | nothing; priority is never lowered, `posted.verdict` stays `strong` |
| flagged to none, task posted | the task stays, as today (design-feedback.md); its answer counts as a label for the pair |
| flagged to none, not yet posted | never posted; under the current-prompt rule it is no longer a candidate |
| none to flagged under a new prompt | posted, unless the pair was reported at that verdict or stronger before `post_from` |

The raise now happens within 2 minutes of the strong verdict instead of
after the next digest, unless the task was created less than 30 minutes
earlier; then it waits until the task is 30 minutes old (section 1).

Closing or annotating the task of a flag later judged none was considered
and ruled out: the lead's answer on such a pair measures the new prompt's
miss rate, which is the reason the task is kept today.

## 6. `match feedback`

It stays a periodic sweep, on its own timer, hourly
(`researcher-feedback.timer`). It calls `get_task` once per posted task with
no recorded answer, so its cost grows with the number of open tasks: about
45 new tasks a weekday under the 7 profiles of 2026-12-10, more since. An
hourly run at a few hundred open tasks is a few hundred calls an hour.
Answers feed `match eval` and the feedback page, neither of which needs
them sooner than an hour.

It takes its own `<db>.feedback-lock` (section 2), so a feedback run does
not delay posting. A task whose `get_task` fails every time (its project
renamed or no longer visible to the actor) makes every hourly run exit 1,
as it makes every daily run exit 1 today. The 30-minute retry of section
2 is not applied here: every open task is read on every run, and a project
the actor cannot see is a configuration error the failed unit should show
until it is fixed. If feedback runs grow long, it can read only tasks
changed since its last run through autobahn's `catch_up` activity feed
instead of every open task. That is not needed at current volume and is
not in the task list.

Running feedback in the post tick (every 2 minutes) was ruled out for the
call volume above. Reading answers only from `daily.sh` was ruled out
because they would be read once a day, which is the batch behaviour the
owner asked to move away from.

## 7. Migration from the current sweep

- `posted` rows are unchanged and keep their meaning. A pair with a row is
  never posted again; a NULL ref is recovered; a weak row is raised.
- `post_from` keeps its meaning, "post flags first reported on or after this
  date", computed as in section 1 without a digest date. A pair reported
  before `post_from` is still not posted.
- `match post` remains the only posting command. It is both the realtime
  path (run by the timer) and the catch-up pass (run by `daily.sh` and by
  hand); there is no separate catch-up mode.
- The current-prompt rule can hold back pairs today's sweep would post:
  flags under an old prompt digested on or after `post_from` and not yet
  re-judged. Those in the daily run's range (section 1) are re-judged by
  the daily run; those outside it are never posted.
- The model rule holds back flags from a model other than the instance's,
  which today's sweep posts from `digested`. The warning in section 1
  counts them.
- `match post --dry-run` prints the counts it would create, recover and
  raise, with no calls to autobahn. The candidate task's rollout runs it on
  the VM with the post timer stopped and compares it with what the
  installed timers release would post (a query over `digested` on or after
  `post_from`, minus `posted`), so a large difference is seen before any
  task is created.

Order on the VM, for the timers task: install the release, run `match post`
once by hand, then enable `researcher-post.timer` and
`researcher-feedback.timer`.

For the candidate task:

1. Stop and disable `researcher-post.timer`, so no tick runs the new binary
   before the comparison.
2. Install the release. The index was created by hand at the 0.6.0
   rollout, with the post timer stopped and no judge running. Since
   0.7.0 the first writable open creates it, so a later install
   needs no manual statement and no stopped judge.
3. Run `match post --dry-run` and the comparison query above.
4. Run `match post` once by hand and enable the post timer again.

A release installed with the post timer left disabled still posts once or
twice a day, from `daily.sh` in the daily and retry runs (section 3). On a
database without the index (section "Schema"), the timer still posts every
2 minutes, with the candidate query scanning `judgements`.

## Schema

No schema version. The candidate query needs no new table or column.

The query scans `judgements` for flagged rows, which has no index on
`verdict` (its primary key starts with `paper_id`). Its time on the VM's
database is not measured, and the table grows by about 13,000 rows a day
plus backfills and re-judges, while the timer runs the query 720 times a
day. So a partial index is added whatever the measurement: `CREATE INDEX
judgements_flags ON judgements (model, profile, prompt, paper_id, verdict)
WHERE verdict IN ('strong', 'weak')`. The query looks up each mapped profile
with equality on model, profile and the current hash. The index does not
cover the query: `judged_at`, the paper and `posted` are read for each
flagged row. The candidate query spells the filter `verdict IN ('strong',
'weak')` exactly, or SQLite does not use a partial index.

Every open of the database that can write runs that statement, with `IF NOT
EXISTS`, after the schema is current (`Db::open`); `serve`
opens read-only and does not. The build holds the write lock while it scans
`judgements`: 37 to 77 ms on a copy of the VM's database with 243,154
judgements, and 0.06 s on the VM during the 0.6.0 rollout (2026-12-14),
against the 30-second busy timeout. This section first had the rollout
create the index by hand with the judge stopped, on the unmeasured concern
that a judge whose `record` waited past that timeout would end its run.

A failed build logs a warning and does not fail the open. `match post`
reads `sqlite_master`, and when the index is missing it logs a warning
giving the statement, then runs the same query without the index, which
scans `judgements`. The index is a performance step only: a read-only
instance or a failed build posts as before, more slowly. Exiting 1 on a
missing index was ruled out because it would stop every `match post`, the
daily catch-up included. The scan's time is measured on the copy of the
VM's database too. On a copy of a database with 165,000 judgements (the
lead's review of this design, 2026-12-13), the scan took 36 to 44 ms, the
index build 44 ms, and `EXPLAIN QUERY PLAN` showed the candidate query
searching `judgements_flags` as a covering index (the query as built is not
covered, see above). The scan is a read under WAL and does not block the
judge. An index added outside the versioned schema needs no version bump,
and a 0.3.0 binary opening a database that has it works, so it does not
make the upgrade one-way. The `runs` table can take v12 without
coordinating with this work.

## 8. Tests

Against the fake `/mcp` server in tests/autobahn.rs unless stated. Each is
mutation-checked: the change it guards is reverted and the test fails.

Candidates:

- A flag judged after `post_from` and never digested is posted.
- A flag under an old prompt hash is not posted; after the pair is judged
  under the current hash, it is posted with the new verdict.
- A weak flag digested before `post_from` is not posted; once judged strong,
  it is posted strong.
- A pair whose verdict under the current hash is none is not posted; a
  flag under an earlier hash does not count.
- With `post_from` after today, a flag judged today and not digested is not
  posted; with the date moved to today, it is.
- `match post --model M` posts only flags judged by M, and logs the
  warning with the count of flags from other models; with no flags from
  other models it logs no warning; with only other-model flags judged more
  than 24 hours ago it prints their count in the summary line and logs no
  warning.
- A writable open creates a missing `judgements_flags` index; a read-only
  one does not try; a failed build does not fail the open.
- With the `judgements_flags` index dropped, `run_post` posts the same
  pairs as with the index, and when the build fails the CLI logs the
  warning naming the statement. With the index present, `EXPLAIN QUERY
  PLAN` of the candidate query names `judgements_flags`, so a change to the
  query's spelling of the filter fails the test.
- A posted weak pair judged strong is raised; judged none, its task is left
  alone and no call is made.

At-most-once and kills:

- A run killed between the `posted` insert and `create_task`: the binary is
  run as a child process against a fake server that blocks on
  `create_task`; the test sends SIGKILL while it blocks, then runs `match
  post` again. The fake holds exactly one task per pair. A second variant
  has the fake create the task before blocking, so the kill lands between
  `create_task` and recording the ref. In both, the rerun leaves the row
  alone and makes no request; the test then sets the row's `posted_at` 31
  minutes back with SQL and runs again. In the first variant that run finds
  nothing and creates the task; in the second it finds the task and
  creates none. In both the fake ends with one task for the pair. The
  binary needs no clock override.
- Retry schedule, in the library tests, which pass a clock to `run_post`:
  a NULL-ref row is not retried 29 minutes after its last attempt and is
  retried at 30; a retry whose create fails sets `posted_at` to the
  attempt's time, so the next retry is 30 minutes after it; a recovery
  `find` sets it whether it finds nothing or fails, so a fake whose
  `search_tasks` fails every time gets one call per row per 30 minutes and
  the runs in between make no request. Two rows inserted a minute apart in
  one run carry different `posted_at` values.
- A failed raise is not attempted again 29 minutes after the attempt and
  is attempted at 30; the attempt sets `posted_at` whether it succeeds or
  fails.
- Old rows, with the clock 7 days and 1 minute after the judgement: a
  NULL-ref row whose `find` gets a tool error; a NULL-ref row made by a
  `create_task` that got HTTP 400 (the test runs `match post` once to
  create it through the fake, not by inserting it with SQL); and a raise
  that gets a tool error. With `--skip-old` the run makes no request for
  them, prints the warning line with their count, and exits 0. Without it
  the run attempts each, warns, and exits 0; the same failures 6 days after
  the judgement exit 1. A row whose judgement is old but whose last attempt
  is under 30 minutes old is not attempted by either. A row with no
  matching judgement is old.
- A fresh candidate (no `posted` row) whose judgement is 7 days and 1
  minute old, run with `--skip-old`, as after a profile is newly mapped:
  the run attempts it, `create_task` gets HTTP 400, the run leaves a
  NULL-ref row, warns and exits 0. The next run with `--skip-old` makes no
  request for it; a run without it attempts it again.
- Old rows and `Unreachable`, after task 4: only old rows (fresh
  candidates whose judgements are more than 7 days old), against a fake
  that answers `initialize` and hangs on tool calls, with the client
  timeout shortened. With and without `--skip-old`, the run stops after
  three timeouts and exits 1. Before task 4, the same fake with one old
  row makes the run exit 1 after its timeout.
- Two `match post` runs started together: one posts, the other exits 3
  with `--if-free` and exits 1 without it. One task per pair.
- `match post` and `match feedback` run at the same time, both with
  `--if-free`: the post creates its tasks and the feedback records its
  answers, and neither logs that its lock was held.
- The judge and the poster at the same time: `run_judge` against the fake
  model server in one thread while `match post` loops in another until the
  judge ends, then once more. Every flag the judge stored is posted exactly
  once, no poster run reports a failed pair, and the judge's report matches
  a run with no poster. The failed-pair assertion is what catches
  candidates read lazily across a write, since after task 4 a
  `SQLITE_BUSY_SNAPSHOT` skips the pair and a later loop would still post
  it.

autobahn unavailable:

- Connection refused: the run exits 1 after one failed connection, with no
  `posted` rows written; the next run, with the fake up, posts every pair.
- A fake that accepts and never answers, with the client timeout shortened
  for the test: the run ends after one timeout on `initialize`. A fake that
  answers `initialize` and hangs on tools: the run ends after three
  timeouts, not one per candidate, and the pairs that timed out have NULL
  refs that the first run 30 minutes later recovers. The same for `match
  feedback`.
- A fake that answers HTTP 400 to `create_task` for every pair of one paper
  flagged under three profiles (three adjacent failing pairs), and a tool
  error for every pair of one project: those are skipped and every other
  pair is posted, on every run. The same for `match feedback` with one
  project the actor cannot see.
- A pair whose create response was lost (NULL ref) and which is then
  judged none: the first run 30 minutes after the last attempt finds and
  records its task; with no task in the fake, the row is kept, no task is
  created, and the run 30 minutes later searches again.
- A `posted` write blocked by a held write transaction for longer than the
  busy timeout, then released: `set_task_ref` retries and records the ref.
- Nothing to post: no connection is made (the fake records no requests).

Cadence:

- The units pass `systemd-analyze verify`, and `systemd-analyze calendar`
  prints the intended times (`*:0/2` every 2 minutes from :00, `hourly`
  on the hour, the daily timers at their New York times), in tests/package.sh (which runs in a
  disposable Debian VM with systemd).
- tests/scripts.sh: `daily.sh` with `post_from` set runs `match feedback
  --if-free` and `match post --if-free`, with `--model` when `MODEL` is
  set, after the digest; `scripts/post.sh` passes `--instance` to both
  commands and `--model` only to `match post` and only when `MODEL` is
  set. These tests set `POST_RETRY_WAIT` to 0. With
  a stub `match post` that exits 3 on its first call, `daily.sh` calls it
  a second time and does not fail; with a stub that always exits 3, it
  stops after the bound, logs the skip and does not fail. With a
  stub `match feedback` that exits 3, `daily.sh` logs the skip, does not
  retry feedback, still runs the post, and does not fail. With a stub that
  exits 1, `daily.sh` fails as today. `scripts/post.sh` with a stub that
  exits 3 exits 3, and with one that exits 1 exits 1.
- tests/scripts.sh: `install-daily.sh`'s default time, with `TZ` set to a
  zone that observes US daylight saving and to UTC, is the New York time
  converted to that zone.
- On the VM after rollout, not automated: after the candidate task, over
  the first week, `posted.posted_at` minus the pair's
  `judgements.judged_at` has a 95th percentile under 5 minutes; after the
  fetch-timer move, the day's first task is created within about 3 hours
  of the announcement.

## 9. Backfills

With the timers alone, a backfill's flags post within about 2 minutes of
the digest backfill.sh writes after each day it judges, so they arrive day
by day instead of waiting for the next daily run.

After the candidate change, its verdicts go to `judgements` like any other
run's, and the post timer reads `judgements`, so a backfill's flags are
posted within 2 minutes of being judged, if the backfill used the
instance's model (section 1). Its per-day digests are written as today.

backfill.sh's code does not change; its usage comment and the README gain
one line: on an instance that posts, run it with the `MODEL` in
`/etc/researcher/daily.env`, or its flags are not posted. backfill.sh takes
`MODEL` from its own environment (empty means config.toml's model), and the
post timer takes it from `daily.env`, so a hand-run backfill and the timer
can disagree when `daily.env` sets `MODEL`. Today the sweep posts such a
backfill's flags from `digested`; after the change they are not posted,
and `match post` prints their count in every summary line and logs a
warning for a day after the backfill's last verdict.

backfill.sh refusing a `MODEL` other than the instance's when `post_from`
is set was ruled out. backfill.sh does not read `daily.env`, so it would
have to resolve the post timer's model a second way, and the two could
drift. It would also block a backfill run on purpose with another model to
compare models with `match eval`, whose flags should not become tasks.

The same holds for a re-judge after a profile edit: its new flags are
posted as they are judged.

## Implementation tasks

In order; each ships on its own. 1a, 1b and 1c go in that order; task 1
and 2a are independent and can run in parallel; 2b needs 2a's numbers.

Task 1 is three tasks, 1a to 1c, each shipped and reviewed on its own.
Elsewhere in this doc "task 1" means the three together.

1a. Typed client errors, with no change in behaviour.
   - `CallError` gains `Unreachable` and `Http { status }`, and `connect`
     returns `CallError` (section 2). This moved here from task 4 because
     1b's old-row rule must tell `Unreachable` apart from a per-pair
     failure. The stop rule stays in task 4.
   - Tests: the fake autobahn server sorts a refused connection, a timeout,
     a 5xx, a 400 and a JSON-RPC error into the right variant, `connect`
     included. Existing tests pass unchanged.
1b. The retry rule and the old-row rule in `match post`; needs 1a. Safe to
   ship while only `daily.sh` posts: its runs are about 6 hours apart, so
   the 30-minute rule never delays a retry it would have made.
   - The retry rule of section 2: `posted_at` is taken at each write and set
     before each `create_task` and before each recovery `find`; a NULL-ref
     row is retried 30 minutes after its last attempt. A raise is due 30
     minutes after its row's `posted_at` and sets it on each attempt.
     `run_post` takes a clock instead of one `now`.
   - Old rows (section 2): a NULL-ref row or a raise whose judgement is more
     than 7 days old does not count toward the exit status when it fails
     with a per-pair failure (a tool error, a JSON-RPC error, a local
     error, or a 4xx other than 401, 404 and 429). It is reported in one
     warning line with its count. `match post` gains `--skip-old`. The age
     is task 1's definition in section 2: the `judged_at` of the latest
     judgement by any model at the digested verdict, read in the prompt
     subquery of `candidates` (src/post.rs:86-89); a row with no matching
     judgement is old.
   - An `Unreachable` failure makes the run exit 1 whatever the row's age,
     until task 4 adds the stop rule.
   - `match post` connects only when something is due.
   - Update the wording of when a failed pair is tried again: in
     src/main.rs the "run match post again" message and the `match post`
     help ("the next run tries again"), README.md ("is tried again next
     run", around line 383) and docs/design-feedback.md (around line 173).
     The `--if-free`, lock and timer wording is 1c's.
   - Tests: the kill tests, the retry-schedule tests, the failed-raise
     test, the old-row tests, the fresh old-candidate test, the old-row
     `Unreachable` test in its before-task-4 form, and nothing to post
     (section 8).
     Every existing test in tests/autobahn.rs that reruns `post_once` or
     the binary after leaving a NULL-ref row and expects recovery must
     move the clock or `posted_at` on by 30 minutes. As of 952f646 that is
     at least: `a_pair_is_posted_once_after_a_crash_between_create_and_record`,
     `a_lost_create_response_does_not_post_twice`,
     `a_lost_task_is_found_after_the_lead_relabels_and_completes_it`,
     `a_failed_create_is_tried_again_next_run`,
     `a_recovered_pair_records_the_verdict_its_task_was_created_for`,
     `recovery_does_not_take_another_pairs_task`,
     `recovery_does_not_take_a_removed_profiles_task`,
     `a_label_that_only_starts_with_a_profiles_is_not_another_profiles`,
     `a_lead_added_research_label_does_not_stop_recovery`,
     `a_lost_strong_task_is_recovered_strong`, and the CLI test that reruns
     the binary after a failed `create_task`.
1c. The post and feedback timers; needs 1b. `scripts/post.sh` passes
   `--skip-old`, and without the 30-minute rule a 2-minute timer would
   retry a failing row 720 times a day.
   - `researcher-post.service` and `.timer`: `OnCalendar=*:0/2` (every 2
     minutes), `AccuracySec=1s` so that systemd's default 1-minute accuracy
     does not stretch the 2 minutes, `TimeoutStartSec=10min`. It runs
     through `scripts/post.sh` (lib.sh as `daily.sh` uses it; `--instance
     "$INSTANCE"`, `--if-free` and `--skip-old`).
   - `researcher-feedback.service` and `.timer`: `OnCalendar=hourly`,
     `--if-free`, `TimeoutStartSec=30min`, through `scripts/post.sh`.
   - Both timers use `OnCalendar=`. A timer with only `OnUnitActiveSec=`
     counts from the last activation of its service, so after `systemctl
     enable --now`, with the service never started, it never fires.
     `Persistent=` is not set, because the next tick covers one missed
     while the machine was off.
   - Both services copy these lines from researcher-daily.service: `User=`
     and `Group=researcher`, `Environment=INSTANCE=/var/lib/researcher`
     (in the packaged copy lib.sh exits 1 without it,
     `require_instance_if_packaged`), `Environment=HOME`,
     `EnvironmentFile=-/etc/researcher/daily.env`, and the sandboxing
     lines. Apart from `Description`, `ExecStart` and `TimeoutStartSec`,
     they differ from it in three ways:
     - no `ExecStartPre`, because only the daily run pulls the profiles;
     - `RequiresMountsFor=/var/lib/researcher`;
     - `ReadWritePaths=/var/lib/researcher` without the digest share,
       since posting writes no digest.

     So the post unit starts and posts during an NFS outage. The exception
     is while a digest holds the database's write lock across a blocked
     share write (section 1). Then the unit's writes wait past the busy
     timeout and fail, and the pairs are tried again once the digest
     finishes.
   - `scripts/post.sh` exits 0 without running anything when the
     instance's `post_from` is empty (`instance get post-from`), as
     `daily.sh` skips its post and feedback, so an instance that does not
     post does not fail every 2 minutes. Otherwise it ends by `exec`-ing
     `researcher`, so the unit sees the binary's own exit status: 3 for a
     held lock, which `SuccessExitStatus=3` accepts, and 1 for a failure.
     Wrapping the call in `daily.sh`'s `if ! ...; then status=1` pattern
     would turn every skipped tick into a failed unit.
   - `match post` and `match feedback` gain `--if-free`, which exits 3 when
     the lock is held; both units set `SuccessExitStatus=3`. Only
     `TryLockError::WouldBlock` exits 3. Add a function beside
     `mirror::lock_runs` (src/mirror.rs:60-83), for example
     `try_lock_runs`, returning `Ok(Some(File))`, `Ok(None)` for
     `WouldBlock`, or `Err` for any other error, and use it only for
     `--if-free`; make `lock_runs` a wrapper over it, so its 8 callers in
     src/main.rs and its tests keep their signature. Any other lock error
     exits 1 (section 2). `match feedback` takes
     `<db>.feedback-lock` instead of the post lock.
   - The units are added to Cargo.toml's systemd-units list with
     `enable = false`, so the package installs them disabled.
   - `daily.sh` passes `--if-free` to both commands. When `match post`
     exits 3, it runs it again every 30 seconds, the last try at 10
     minutes, then logs the skip. The wait is read from
     `POST_RETRY_WAIT` (default 30 seconds) so tests can shorten it. When `match feedback` exits 3, it logs the skip and
     goes on. Exit 3 never fails the run (section 3, "What happens to the
     daily run").
   - Update the README and design-feedback.md for the timers, `--if-free`
     and the feedback lock, `daily.sh`'s comment, and the `match feedback`
     help ("Takes a lock on <db>.post-lock").
   - Tests: two concurrent runs, post and feedback concurrent, and the
     units under `systemd-analyze verify`. In
     tests/scripts.sh: `scripts/post.sh` and `daily.sh` passing
     `--if-free`, `daily.sh`'s handling of exit 3 from each command, and
     `post.sh` passing its exit status through (section 8).
   - Release, then the rollout in section 7. On a new instance, enable the
     timers after its first judge run.
   - After this, each digest's flags (daily, retry, each backfill day,
     re-judge) are posted about 2 minutes after the digest is written.
2a. Measure the OAI-PMH lag and the gateway's load by hour. A measurement
   task with no code change; its deliverable is a doc with the numbers and
   the time it proposes for task 2b.
   - Question: how long after arXiv's 20:00 New York announcement do the
     new day's records appear on the OAI-PMH endpoint, and how busy are the
     gateway's engines in the hours after that?
   - Prediction: on both evenings the records appear within an hour of
     the announcement. A lag over an hour on either evening refutes it.
     Separately, if the two lags differ by more than an hour, the timer
     cannot be set from two evenings and the task says how many more to
     measure.
   - Method: harvest by hand into a scratch database (`researcher fetch
     --from <target day>` with a scratch `--instance`, where the target day
     is the datestamp day being announced; without `--from` the fetch
     covers the default 7 days, src/main.rs:113) every 15 minutes from 20:00 New York until
     the day's records appear, on two announcement evenings (Sunday to
     Thursday, New York time), and record the time of each attempt and the
     record count it got. Not from the VM's `harvests.attempted_at`, which
     keeps only the last attempt for a day (section 3). The endpoint sits
     behind a CDN, so an attempt served a cached page from before the
     announcement reports no records although they are there; such a page
     inflates the measured lag. The doc reports the lag as an upper bound
     for that reason.
   - Gateway load: requests per hour by user over at least a week, from the
     inference gateway's request log. Where that log is kept is not
     verified; the lead locates and reads it, and gives the worker the
     counts or an export. The gateway's journal does not log each request,
     so it cannot give this.
   - The harvests need no VM access and can run from any checkout.
2b. Move the fetch timer, using 2a's numbers.
   - Set `researcher-daily.timer` to `OnCalendar=*-*-* HH:MM:00
     America/New_York` with HH:MM from 2a (section 3), and the retry timer
     6 hours later in the same zone. If 2a shows the new hours busy on the
     gateway, lower `JOBS` for the daily run in `daily.env` (section 3).
   - Lower researcher-daily.service's `TimeoutStartSec` from 23h to 22h,
     and rewrite its comment, which ties the 23 h to the 14:00 start. With
     a New York timer, the starts on the day daylight saving begins are 23
     hours apart, so a 23 h stop would land on the next start; 22 h leaves
     an hour. The day it ends, they are 25 hours apart.
   - Update the timers' `Description=` lines and comments ("every day at
     14:00 UTC", "again at 20:00 UTC", "the 14:00 run"), the README's
     systemd section (the 14:00 and 20:00 times and the 23 h stop), and the
     "Where the time goes today" figures here once measured.
   - Change `install-daily.sh`'s 06:00 local default to the New York time
     converted to local time.
   - Tests: `systemd-analyze calendar` on both timers in tests/package.sh,
     and the `install-daily.sh` default under two `TZ` values in
     tests/scripts.sh (section 8).
   - This moves the day's flags about 11 hours earlier.
3. Candidate source.
   - `match post` reads candidates from `judgements` (section 1): the
     current-prompt rule, the `post_from` date gate and rule, `--model`
     (passed by `scripts/post.sh` and `daily.sh` when `MODEL` is set), the
     warning counting other models' flags, NULL refs retried apart from
     the candidate set, candidates collected into a `Vec` before writing,
     and `--dry-run`.
   - The `judgements_flags` index with the fallback: a missing index logs a
     warning naming the statement and the query scans.
   - The db.rs comment on the v11 tables (src/db.rs, above
     `FEEDBACK_SCHEMA`) gives the new meanings: `kind` `flag` is a posted
     flag, not "a digested flag"; `verdict` is the verdict the task was
     created for, not "the digested verdict"; `posted.prompt` as in
     section 1.
   - backfill.sh's usage comment and the README on `MODEL` (section 9).
   - The age of a row for the old-row rule becomes task 3's definition in
     section 2: for a NULL-ref row, the earliest `judged_at` among the
     pair's judgements under `posted.prompt`; for a raise, the `judged_at`
     of the pair's strong judgement by the instance's model under the
     current prompt. A row with no matching judgement is old.
   - Tests: the candidate tests, the old-row tests rerun under the new
     age definition, and the judge-and-poster concurrency test
     (the fake model server and the fake `/mcp` server in one test).
   - Before building, on a copy of the VM's database: run the new
     candidate query and 0.3.0's (`digested` on or after `post_from`, minus
     `posted`) and count the differences by cause (old prompt, other model,
     not yet digested); time the query with and without the index; time
     the index build. These need the VM's `post_from` (`researcher
     instance get post-from` on the VM) and the `MODEL` in
     `/etc/researcher/daily.env`. All three inputs (the database copy,
     taken with `sqlite3 .backup`, `post_from` and `MODEL`) need VM access,
     so the lead collects them and gives them to the worker; the worker
     runs the queries on the copy.
   - After this, flags are posted as they are judged.
4. Failure handling. Built.
   - Three consecutive pairs failing with autobahn unreachable end a run of
     `match post` or `match feedback`; a failed `connect` ends it at once;
     other failures, the `posted` and `feedback` inserts included, skip the pair.
   - `set_task_ref` retries on `SQLITE_BUSY`.
   - A run ended by the stop rule exits 1, with or without `--skip-old`,
     whatever the age of the rows that failed (section 2).
   - Tests: the "autobahn unavailable" group, the old-row `Unreachable`
     test (a fake that hangs on tool calls, old rows only, stops after
     three timeouts and exits 1) and the blocked write (section 8).
   - Before this shipped, a hanging autobahn cost each post run its 10-minute
     `TimeoutStartSec` and each feedback run 30 minutes; the units were
     killed, and each killed run left up to about ten NULL-ref rows,
     which the 30-minute retry of task 1 posted once autobahn returned.
5. Each digest entry shows its task ref when the pair has one.

## Open questions

None for the owner. The flag volume was decided (section 1). Two
measurements are task 2a: the OAI-PMH lag after the announcement, and the
gateway's load in the hours after the new fetch time.

## Non-goals

- Which flags are posted (strong and weak, no cap) and the task shape:
  design-feedback.md decides both.
- Reading feedback through autobahn's `catch_up` feed (section 6).
- The recall sample, the web UI and the `runs` table (design-feedback.md
  build steps 3 to 6).
- Grouped evaluation or any other change to the judge's throughput.
