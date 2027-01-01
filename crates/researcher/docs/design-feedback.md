# Design: lead feedback on flagged papers, and a web UI

Status: proposed, 2026-12-11. The stream, `serve` and instance directories
exist. Step 1 of the build order exists: the profile `autobahn` key, schema
v11 (`posted`, `feedback`), `match post`, `match feedback`, and `daily.sh`
running them when `[autobahn] post_from` is set. So does step 3,
`match labels --from-feedback`, which writes the answers as a labels file for
`match eval`. Of the web pages, the progress-by-day page and the papers page exist
("Web UI" below). The run status, paper, digest and feedback pages shipped in
autobahn-server 0.1.30, under `/research`. The recall sample does not exist.
The 2026-12-16 owner decision moves the later portal views into
`autobahn-server`'s Svelte web UI over a read-only JSON API in `researcher
serve` and drops the unauthenticated web feedback form; see
[docs/research-portal.md](../../../docs/research-portal.md).

## Goal

1. Each project's autobahn lead says whether a flagged paper is relevant to
   that project, and why.
2. researcher stores those answers and uses them to measure and improve the
   judge.
3. A web UI shows pipeline progress and the flagged papers, with confirmed
   ones first.

The feedback loop comes first. The UI has nothing confirmed to show until
answers exist, and the judge cannot be measured against the leads until
they have answered.

## Current state

Measured on the live database on 2026-12-11 with the judge prompt that has
per-profile criteria (commit 6b6e85c). Across the 7 profiles of 2026-12-10,
about 30 to 55 pairs are flagged per weekday, 1 to 7 of them strong
(2026-12-07: 53 flagged, 7 strong; 12-08: 41 and 4; 12-09: 43 and 1).

All pairs judged on 2026-12-10, about 10,600 per profile, gave between 0 and
22 strong and between 0 and 186 weak flags per profile. The per-profile
counts are kept with the profiles, in the private profiles repository.

The only labels so far are 55 pairs from 2026-11-27, every one a pair some
model flagged, judged by Claude from title and abstract
(`data/labels-2026-11-27.txt`). `match eval` compares stored
verdicts against a labels file of `<paper id> <profile> <yes|no>` lines.

## Profiles and autobahn projects

Each profile is named after one autobahn project and maps to at most one
(owner's decision, 2026-12-10); a project without a profile gets no tasks.
Projects in one area have different concerns: a paper on load-generator
timing bears on a load generator and not on the storage engine it drives.
With one profile per project, a lead's answers label exactly one profile,
and a rejection reason becomes an edit to that project's criteria alone. The
mapping of profiles to projects is kept with the profiles, in the private
profiles repository.

A profile may belong to work whose feedback goes to a separate researcher
instance with its own autobahn. An instance can keep judging such a profile
with no tasks, until the other instance judges it, then drop it. The autobahn
URL and token are per instance, set in the instance's configuration, never
in a profile.

A profile gains an optional `autobahn = "<project key>"` field. A profile
without one gets no tasks, and its flags are answered in the web UI.

### Grouped evaluation (later)

One request per paper covering every profile would write the paper's
mechanism sentence and read its abstract once instead of 13 times. Each
profile still needs its own verdict and reason, so the saving is a fraction
of the decode time, not a multiple; it is not measured. 13 profiles are
about 45,000 tokens of prompt, against the 8,192-token slots the servers
run now. Its quality is unknown, and it is measured against the leads'
labels like any other judge change before it is adopted.

## Posting flags as tasks

[design-realtime.md](design-realtime.md) changes when this
runs. Built: `researcher-post.timer` runs `match post` every 2
minutes and `researcher-feedback.timer` runs `match feedback` hourly, each
with `--if-free`, which exits 3 when another run holds the command's lock
(`<db>.post-lock`, `<db>.feedback-lock`). Built: `match post`
reads flags from `judgements` instead of `digested`, so a flag is posted
minutes after it is judged. This section describes that build.

`match post` creates one task per flag in the profile's project. It reads
`judgements`: a pair is a candidate when the model's verdict under the
profile's current prompt hash is strong or weak (design-realtime.md, section
1, "The candidate set"). It creates no task before `post_from`, a UTC date
in the instance config set when posting is enabled, and does not post a pair
that a digest dated before `post_from` reported at its verdict or a stronger
one. A weak flag from before that date that later turns strong is posted
strong. The write goes
through `/mcp`; the JSON API at `/api` accepts no task writes.

Token: one per researcher instance, read from the file named by
`[autobahn] token_file`. It can create and read tasks in every project its
actor can reach in that autobahn instance; there is no per-project scope.
To set one up, an autobahn admin creates a dedicated actor `researcher`
with `token-create --worker --no-claim`, trusted (not `--held`), and
stores the token mode 0600 at `/var/lib/researcher/autobahn-token` on the
VM, which `token_file` then names. A held actor works too: its
`create_task` returns the task proposed, in backlog, whatever state was
asked for; `task_ref` is recorded either way, and `match feedback` reads a
proposed task as open.

Task shape:

- Title: `research: <paper title>` (truncated to fit), or
  `research: [<profile>] <paper title>` when more than one profile posts to
  the project (below).
- State `backlog`; priority 2 for a strong flag and 3 for a weak one, so a
  task's priority is the same whether it was strong when posted or raised
  later (below).
- Labels `research-flag` and `research-<profile>`.
- Body:
  - the arXiv link and the abstract;
  - the question: is this paper relevant to the project, and if so, to
    which problem? When more than one profile posts to the project the
    question names the profile: "Is this paper relevant to KEY (profile
    `paging`), and if so, to which of its problems?"
  - how to answer (below).
  - The body leaves out everything the judge wrote (mechanism sentence,
    verdict, reason, matched problems), so the lead's answer is not
    anchored to it. The mechanism sentence is written against the profile,
    and on none verdicts it often states that the paper misses the
    project's layer, which would mark a recall sample. The same body is
    used for recall samples, which must look like flags.
- Acceptance: "Labelled `relevant` or `not-relevant` and moved to done, with
  a one-sentence summary."

The feedback design assumes one profile per project, so that a lead's answer
labels exactly one profile ("Profiles and autobahn projects"). Two profiles
posting to one project breaks that: the pair key is (paper, profile), so a
paper both profiles flag would get two tasks, and a question about "the
project" asks the lead about every problem in it, which weakens the
profile's label.
So when the run's plan maps more than one profile to the project, the task
names the profile, in the title and in the question
(`PostPlan::names_profile` in `src/post.rs`). The title keeps its
`research: ` prefix, with the profile between it and the paper title, so a
long title is the part cut to fit and `find` still recognises a lost task by
the prefix. A project one profile posts to omits the profile from its title and
question.

A paper two profiles of one project both flag gets one task (AB-5484,
`docs/journal/2026-12-31-researcher-cross-profile-link.md`). Before
creating a pair's task, `match post` looks for another profile's `flag` row
of the paper whose task is in the project, by the ref's key or by that
profile's project in the plan, leaving out a task `match feedback` recorded
`missing`. If none takes the link, it searches for the task of each other
profile's row of the paper with a NULL `task_ref`, as for a lost task
(below), and records one found for that pair. If none is found, the pair is
on its first attempt, and such a row was tried less than 30 minutes ago, the
pair creates nothing and is retried 30 minutes later: that `create_task` may
still commit. The task found gets a progress note naming the second
profile; one autobahn reports `not found` is passed over. The second pair's
row becomes kind `link:<profile>` with `task_ref` NULL (`posted.link`), and
a stronger verdict raises the task as for a weak flag turned strong. A
declined, canceled or done task keeps the paper. The task's question names
the first profile, so its answer is recorded for that pair only.

A new table `posted (paper_id, profile, task_ref, kind, verdict, prompt,
posted_at)` records each task, with `kind` `flag`, `sample` or
`link:<profile>` (the pair shares `<profile>`'s task, above), and the
verdict and prompt hash the task was posted under. `match post` inserts
the row with `task_ref` NULL before calling `create_task` and fills it in
afterwards. On a row whose `task_ref` is NULL (a run that stopped between
the two, or a `create_task` whose response was lost), it searches the
project for the arXiv id before creating the task again. It takes a task
whose title starts `research: `, whose body has the paper's arXiv link,
that no other `posted` row has, and that carries no `research-<profile>`
label of another profile, where a profile counts as another's when it is in
the run's plan or has a `posted` row of its own (so a profile unmapped or
removed from the plan still marks a task as that profile's), preferring one
with this profile's label. A `research-` label that names no such profile,
such as a lead's `research-later`, does not count. A lead label equal to a
profile's label (`research-later` when a profile is named `later`) counts as
that profile's, and the comparison is exact: `research-netstack` is not
the label of a profile named `net`. `profile check` and the loading of
profiles for a run refuse a profile named `flag`. Every task carries
`research-flag`, so with a profile named `flag` every task would carry
another profile's label, and recovery for every other profile would skip its
own lost task and create a second one. `posted.verdict` is set to the
verdict sent before each `create_task`, so the verdict recorded for a
recovered task is the one its priority was created for, whatever a lead has
since set the priority to. So a pair is posted at most once provided the
lost task can still be found in its project. Recovery does not find a lost
task, and creates a second one, if before the search, 30 minutes or more
after the last attempt, it was retitled, its link was edited out of its body,
or it was relabelled with another profile's `research-<profile>` label. A
failed `create_task` skips that pair and the run continues; the pair is tried
again by a run 30 minutes or more after that attempt. `posted.posted_at` is
the time of the last attempt. Three consecutive pairs (or, in `match
feedback`, tasks) that fail because autobahn is unreachable end the run.
[design-realtime.md](design-realtime.md),
section 2, has this rule and the one for pairs judged more than 7 days ago
(`match post --skip-old`).

Every flag is posted, with no cap (owner's decision, 2026-12-10). Under the 7
profiles of 2026-12-10 that was about 45 tasks a weekday, about 20 of them in
one project. Over 2026-12-02 to 12-10, the seven profiles added since flagged
3 strong and 42 weak pairs in about 47,000, about 6 a weekday. The open count of `research-flag` tasks per project,
shown on the feedback page, tells whether the leads keep up.

If a weak flag later turns strong and its task has no answer recorded,
`match post` reads the task's priority with `get_task` and sets it to 2
only if it is 3, so a priority the lead set to 2 or lower is kept. Either
way `posted.verdict` becomes `strong` and the raise is not tried again. The
raise waits until 30 minutes after `posted.posted_at`, and a failed one is
tried again 30 minutes later. A
task autobahn reports `not found` in a project the actor can see is not
raised and not tried again; see below for a project it cannot see. A posted
flag later judged none (after a profile edit) keeps its task, and its
answer still counts as a label for the pair.

## How a lead answers

The lead:
1. adds the label `relevant` or `not-relevant`;
2. completes the task with a one-sentence summary:
   - for `relevant`, the problem it bears on and how;
   - for `not-relevant`, why not. For example, "acts at the cluster
     scheduler, which this project does not control".

A canceled task, or one completed with neither label, is recorded as no
answer. Labels can be read without parsing text. The summary is free text,
stored as given.

The answer is read at the first `match feedback` run after the task is
done or canceled. After that run, a label added or a reopen is not read,
unless the task carries `verdict-revised` ("Revising an answer" below). So
the task body tells the lead to add the label before completing the task.

### Revising an answer

A recorded answer is changed by a revision: a trusted actor's `update_task`
whose labels after the edit carry `verdict-revised` and exactly one of
`relevant` and `not-relevant`, and that adds `verdict-revised` or changes
which of the two the task carries, after a one-sentence progress note. An
edit that made the task proposed again (`reproposed`, a held actor's) is not
one. The server needs no change for it: a trusted actor may edit the labels
of a done or canceled task, proposed or not, and the edit is a
`task_updated` event with `labels` `from` and `to`. An accept of a declined
flag, or a cancel of an accepted one, is not a revision: the first reopens
the task into the backlog, the second is not a decline.

`answer` (`post.rs`) takes the newest of the accepts, declines and revisions
as the answer, with the revising actor as the source and its newest note at
or before the edit as the reason. After reading the unanswered tasks,
`match feedback` (`read_revisions`) searches each project that has a task
with a recorded answer for tasks labelled `verdict-revised`, done and
canceled included, as full tasks (`detail: "full"`: a brief has no
`updated_at`), and reads with `get_task` each one whose `updated_at` is
after its recorded answer's time. A label edit moves `updated_at` to the
edit's time or later, and a progress note does not move it. So a run costs
one `search_tasks` page per such project, plus one `get_task` per revised
task changed since its answer; a revised task changed again after its
revision (completed, say) is read on every run, and nothing is written.
Once a task carries `verdict-revised`, any later accept or decline is read
too: the newest accept, decline or revision is the answer.

The rows keep the ref they were recorded under, and a renamed or merged
project's tasks come back under the new key. When the search's tasks are in
another project than the key searched, the run reads one recorded ref with
`get_task`: if it comes back with its number under the new key, the project
was renamed and each ref keeps its number; otherwise it was merged, and
each recorded ref of that key is read for its current ref (one `get_task`
per recorded answer of a merged project, each run). Every revised task is
read under its recorded ref, which autobahn still resolves, and a read that
returns another task than the search's is skipped with a warning. When the
answer
differs from the row, `feedback.revise` replaces the row's source, answer,
reason and time. The row keeps only the newest answer; the earlier ones are
in the task's history. A web answer and a `missing` row are not revised. A
linked pair has no row of its own, so a revision of the shared task changes
its holder's row only.

## Reading answers back

For each `posted` row with a `task_ref` and no `feedback` row carrying it
(a linked row has none, so a shared task is read once),
`match feedback` reads the task with `/mcp` `get_task` (state, labels,
completion summary, history) and, once the task is done or canceled, writes a
row to a new table. It does not search by label, so a lead who replaces the task's labels
does not lose the answer.

```
feedback (paper_id, profile, source, answer, reason, task_ref, client,
          answered_at)
```

- `source` is the actor that completed the task, `missing` for a task
  absent from a project the actor can see (for example after autobahn's
  database was restored from before the task was created), or `web` for
  an answer given in the UI. A `missing` task is recorded with answer
  `none` at the time of the run, and is not read again.
- autobahn answers `not found` both for a task that does not exist and for
  one the token's actor cannot see; it has no operation that deletes a task
  or project or moves a task. So on a task `not found`, `match feedback`
  (and the raise in `match post`) calls `search_tasks` on the task's
  project, once per project per run. Only when that succeeds is the task
  recorded `missing`. Otherwise the task counts as failed, nothing is
  recorded, the command exits 1, and the task is read again next run. This
  catches a token for another actor, or a `url` and `token_file` for
  another autobahn instance, unless that actor can see a project with the
  same key, since project keys are unique only within one instance. A task
  whose project is itself gone (a restore from before the project existed)
  fails on every run until its `posted` row is removed by hand.
- `answer` is `relevant`, `not-relevant` or `none`.
- `client` is the client address for a web answer, NULL for a task.
- A pair can be answered more than once (a task and the web form). A
  revision replaces the task's row in place, so a task still has one.
  `match labels --from-feedback` uses the latest answer that is not
  `none`.

`daily.sh` runs `match feedback` before `match post`, both with
`--if-free`, and tries a skipped post again for about 10 minutes
([design-realtime.md](design-realtime.md), section 3).

## Recall sample

Leads only see flagged pairs, so their answers measure precision and say
nothing about missed papers. `match post` also posts each day, per profile,
N randomly chosen pairs the judge rated none, in the same task shape. A
starting value is N = 1, which is about 12 extra tasks a day across the
mapped profiles. Their answers estimate the judge's miss rate on the pairs
it rejects. Their `posted.kind` is `sample`; nothing on the task shows it.

If about 1 rejected pair in a few hundred is relevant (not measured), N = 1
needs months to measure a miss rate. The sample is for catching a systematic
miss (a class of paper the judge always rejects), which a reason in a lead's
answer can show from one example.

## Using the answers

- `match labels --from-feedback` writes the answered pairs as a labels file.
  Built: a pair's line is its latest answer that is not `none`, a pair whose
  answers are all `none` gets no line, and answers of a profile with no
  profile file are left out, `match eval` refusing a label naming one. It runs
  by hand, not on a timer. `match eval` then measures any judge change against
  the leads' answers.
  Changes are quoted against the noise floor of the same configuration
  run several times, measured on the leads' labels once there are enough
  of them.
- `not-relevant` reasons that repeat for a profile become a proposed edit
  to that profile's `criteria` or `exclude`. The profile's owner decides,
  and the edit is measured against the labels before it is adopted. A
  profile edit re-judges that profile's pairs: about 2.5 hours on the
  first run, up to about 19 hours at 60 days (README).
- Labelled pairs as examples in the prompt are a later option. A prompt
  change re-judges every pair (about 33 hours on the first run, up
  to about 10 days at 60 days).

## Deployment

The personal instance moves from launchd on a Mac to a VM beside
autobahn, where it runs unattended on systemd timers: harvest, judge,
digest, `match feedback` and `match post` daily, and the last two also on
their own timers. `scripts/daily.sh` runs on
Linux, and a systemd unit replaces `install-daily.sh`. It judges through
the inference gateway with a bearer token of its own. The PDF mirror
stays on the host that has it.

The VM serves the portal on the LAN only. Its pages are the web UI below,
plus a listing and search of the paper metadata (arXiv metadata, abstracts
included, is CC0; PDFs are not served and pages link to arXiv).

Other instances, first an instance on a Mac, pull paper metadata
from the portal's activity stream (`GET /stream?after=<seq>`) and keep
their own profiles, database, digests and autobahn settings in an instance
directory. Their rows match the producer's. Nothing flows from a consumer
back to the producer or the portal. `researcher serve`, `fetch --from`
and `--instance` implement this.

## Web UI

> **Superseded for new portal views (2026-12-16):** see
> [docs/research-portal.md](../../../docs/research-portal.md). Existing
> standalone HTML pages in `researcher serve` (`/`, `/days`, `/day/<date>`,
> `/papers`) remain as a minimal frozen fallback for consumer instances and
> direct inspection, while all unified and new portal views (progress/runs,
> papers, paper detail, digest, feedback/precision) live in `autobahn-server`'s
> Svelte UI (`/research/*`) over `researcher serve`'s read-only `/api/v1/*`
> JSON API. The unauthenticated web feedback form (`source = web`) below is
> dropped in favour of `autobahn`'s proposed-task inbox (`AB-545`, `AB-566`,
> `AB-551`).

Pages added to `researcher serve`, which already serves `/stream`. It renders
server-side HTML from the SQLite database and listens on 127.0.0.1 by default;
the VM sets a LAN address. Its only write will be the feedback form, which inserts
into `feedback` with `source = web`. For that, `serve` will open the database
read-write; today it opens it read-only. The form is unauthenticated: any host
on the LAN can submit an answer, and `feedback` records the client address.

### Progress by day (built first)

Release 0.8.0 replaced the per-day sections and highlights of `/` described
here with totals, heatmaps of papers and flags per day, and a sortable,
filterable table of every flag; the README's "Progress pages" describes
the page as it is. `/day/<date>` is unchanged.

The first page, ahead of the rest. It needs no new table and no schema
version: everything comes from the schema-11 tables, and it opens the
database read-only.

- `/` (or `/days`): one section per UTC submission day, newest first, 14
  days by default (`?days=N`, at most 90; `?until=YYYY-MM-DD`). Each shows
  the papers `match judge` would judge; whether datestamp days D+1 to D+4
  are final in every harvested set that has a final day and a log row for
  one of those days; pairs judged against papers × current profiles, under
  each profile's current prompt hash and the model, with a bar; strong,
  weak and none counts; `posted` rows with a task ref; flags awaiting a
  task (pairs that `match post` takes as candidates, of a profile with an
  `autobahn` key, whose task has not been made, including a pair whose
  `create_task` failed; none before `post_from`; "posting off" without
  `post_from`); and how
  many flags a digest has reported at their verdict or a stronger one.
- Up to 3 strong flags per day (`?highlights=N`): most matched problems and
  implementations first, ties to the most recently judged.
- A "now" line from `judgements.judged_at`: verdicts in the last 10 minutes,
  the rate, the latest verdict, and the pairs of the shown days not judged
  with the time left at that rate. This stands in for `runs` until it
  exists.
- `/day/<date>`: every strong and weak flag of the day, by profile.
- A meta refresh every 30 s. SSE was ruled out: tiny_http answers on 4
  worker threads, each held for the whole of a response, so every open page
  holding an event stream would take a thread from `/stream` and the pages.

Profiles are read on every request, so a profile edit shows as pairs not
yet judged without restarting `serve`. The model is `serve --model` or the
instance's `[judge] model`.

### Later pages

Pages:

- **Papers:** the metadata, newest first, with search by title, author,
  category and date, and each paper's verdicts. Built as `/papers`; the
  README's "Papers page" describes it.
- **Progress (rest):** what the page by day does not show:
  - the current or last judge run: pairs done and total, and server URL;
  - the mirror's PDF count against its target;
  - the last daily run's start, end and exit status.
- **Digest:** flags by date and profile, with the mechanism sentence, the
  matched problems, the reason and the arXiv link. Each flag shows its
  feedback state: confirmed, rejected, open task or not posted. Confirmed
  flags are listed first and rejected ones dimmed.
- **Paper:** every profile's verdict on one paper, and every answer
  recorded for it.
- **Feedback:** answer counts and open tasks per profile, precision by
  profile and verdict, and the not-relevant reasons grouped by profile.

Judge runs, the mirror and the daily run are otherwise in log lines only. A new table, `runs (id, kind, started,
finished, done, total, url, status)`, is written by the judge every 100
pairs and at exit. The daily script records its start and exit through a
new `researcher run start|finish` command.

The server is tiny_http, synchronous, as the binary has no async runtime.

## Schema

Version 11 adds `posted` and `feedback` (version 10 added the harvest
subset tables, version 9 `papers.seq` and the stream cursors); `runs` comes
in a later version. These are new tables only, so the migration needs no
ALTER of an existing table. `posted.verdict` becomes `strong` when a weak
flag turns strong and its raise is done or not needed (the task was
already at priority 2 or lower, or is absent from a project the actor can
see), and is set to the flag's verdict before each `create_task`, so it is
the verdict the task's priority was last set for. Paper search has no FTS5
table: a LIKE search that matches nothing reads all 1.08M rows in 0.7 s
(README, "Papers page"). The bundled SQLite (libsqlite3-sys 0.40.0) is built
with FTS5 if that becomes too slow.

## Build order

1. Profile `autobahn` field, schema v11, `match post` and `match feedback`,
   behind a token setting. Tested against a fake `/mcp` server that serves
   recorded responses.
2. The progress-by-day page: built, from the schema-11 tables.
3. `match labels --from-feedback`: built.
4. The papers list and search page: built, with no schema change.
5. Built: `runs` and `/api/v1/runs`, plus the Runs/Mirror section on
   `/research` in `autobahn-server` (updated scope in
   [docs/research-portal.md](../../../docs/research-portal.md)).
6. Built: digest, paper detail, and feedback/precision JSON endpoints in
   `researcher serve` and Svelte pages in `autobahn-server`, linking to `autobahn`'s
   proposed-task inbox in place of the web feedback form (updated scope in
   [docs/research-portal.md](../../../docs/research-portal.md)).
7. The recall sample, once leads are answering flags.
8. Serving the pages on the LAN and the move to the VM.

## Open questions

- One profile has 0 flags in about 10,600 pairs judged on 2026-12-10, and
  another 0 in about 6,500 over 2026-12-02 to 12-10. Their criteria may reject
  papers that would be relevant. A recall sample there, or labelling a day
  of their pairs by hand, would show which.
- Which actor answers: the lead session, a dispatched worker, or the
  owner. `feedback.source` records it either way.
- A task's priority shows whether the judge rated the flag strong or weak,
  which the body otherwise leaves out so the lead is not anchored to it.
  Posting every flag at one priority would hide it, and so would dropping
  the raise to priority 2.
