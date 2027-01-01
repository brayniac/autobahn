# A derived SDLC stage per task, and the pipeline view

Design for AB-3996, 2026-12-29. Status: accepted; the owner's answers of
2026-12-29 are folded in (section 10). Journal:
`docs/journal/2026-12-29-task-stage-pipeline.md`; the server derivation
(task 2, AB-4044) is in `docs/journal/2026-12-29-stage-derivation-read.md`.

The owner reads the project page to see where work stands, and the board by
state does not say. The states (`backlog`, `ready`, `in_progress`, `review`,
`blocked`, `done`, `canceled`; `tasks.state`, migration 0001) are the
scheduling machine: leases, dispatch, demand and the review gate depend on
them. What the owner wants to read is the delivery pipeline — development,
review, measuring, merge, research — and the system already records almost
all of it outside the state. The clearest symptom: a parked experiment shows
as "Blocked", when that task is measuring, not blocked (owner direction,
2026-12-29, on AB-3996).

This design adds a **derived `stage`**: a read-time function of data the
server already has, returned as a field on task reads, never stored as
truth; and a **pipeline view** in the web UI that groups tasks by stage in
SDLC order. Nothing about the state machine changes (section "What does not
change").

## 1. Signals the server already has

Every stage below derives from these. None is new, and none is cached:
section 3.1 says why there is no park-line column.

| Signal | Where it lives | Written by |
|---|---|---|
| `state` | `tasks.state` (migration 0001) | the state machine |
| `proposed` | `tasks.proposed` (migration 0014, "Intake gate" in docs/design.md) | intake gate |
| labels | `task_labels` (migration 0011) | lead, workers, researcher |
| `blocked_on` (`person` \| `external`) | `tasks.blocked_on` (migration 0032; journal 2026-12-28-blocked-on.md) | `update_task`; set to `external` by a parked experiment release; cleared on leaving `blocked` by trigger |
| live lease, and whether it is a job's | `tasks.lease_expires_at`, `lease_session_id` (`Task::lease_job`, `crates/autobahn-server/src/model.rs`) | claim/renew/release |
| claimed from | `tasks.in_progress_from` (migration 0009); `from_state` in `task_claimed` | `claim_task` |
| park lines in the newest handoff | `handoffs.body`, parsed by `autobahn_types::experiment::parked_experiments` (prefix `autobahn-park: systemslab `) | the experiment worker's handoff ("Experiments" in docs/design.md); later the Integrator's `autobahn-park: ci` lines ("Parking on CI") |
| newest attempt, its outcome and its newest review | `attempts` (`outcome` `succeeded` \| `failed`, `attempts_task` index), `reviews` (`reviews_attempt` index; verdict `accept` \| `reject`, migration 0003) | job end (`record_attempt`), lead (`review_attempt`) |
| newest attempt group and its selection | `attempt_groups`, `group_selections` (migration 0018) | group dispatch, `select_attempt` |
| slots of the newest group | `group_jobs.state` (migration 0018) | group dispatch |
| newest job claim | the newest `task_claimed` or `lease_renewed` event whose session id is a job id (other than a renewal of the job already holding the lease), with whether its attempt is recorded and how its lease ended (`events`, `events_task` index) | `claim_task` from a dispatch |
| open owner question | `owner_questions.state = 'open'` (migration 0029) | `ask_owner` |
| `needs-owner` label | `task_labels` | lead skills |

Two signals the server does not have today, and which phase 1 therefore
derives around (section 6): live PR/CI status, and whether a done task's
artifact is deployed.

## 2. The stage taxonomy and its derivation table

The names are the owner's (2026-12-29, AB-3996#q1): the task-state name
wherever a state matches a stage (`backlog`, `ready`, `blocked`), the
design's names for the rest. The `blocked` stage is narrower than the
`blocked` task state: a parked experiment is `measuring` and a task waiting
for a person is `needs-you`, so `blocked` is only the rest — waiting on a
machine or the clock. One stage per task, derived by the first matching
row: the row order **is** the precedence (section 5).

"Working" means `state = in_progress`, or a live lease, or an open attempt
group. The merge gate is open when the newest attempt is outside a group,
succeeded, and its newest review is `accept`; or is in a group whose newest
selection chose an attempt. It is shut while the newest job claim has no
attempt yet: a job's attempt is uploaded after the task enters review, so
the accept of an earlier attempt would otherwise show as `merge`. Four
refinements:

- A job claim released by its holder without a handoff never ran a
  worker — every autobahn-client release before a worker ran leaves the
  handoff out and passes `job_outcome` instead (`dispatch.rs`,
  `supervisor.rs`) — so it will record no attempt and does not shut the
  gate; otherwise an accepted task would read `review` until another
  attempt arrived. Only the first lease-ending event after the claim
  counts (a release, a completion, an expiry, a state change by
  `update_task`, or another session's claim). A forced release by someone
  else (`task_released` with `forced_over` set) does not count: the job
  may still be running and upload its attempt.
- A claim with a job id by an actor that already holds a plain lease is
  recorded as `lease_renewed`, and is still the job's claim; an ordinary
  renewal of the job's own lease is not a new claim. A `lease_broken` is
  not read: the dispatch's claim that broke the lease follows it.
- An accepted task whose rework job dies without recording an attempt
  (its lease expires, or is force-released) stays in `review` until
  another attempt arrives; the shut gate cannot tell a dead job from a
  slow one.
- An attempt counts as the newest job claim's when it carries the claim's
  job id, or was recorded at or after the claim, for a client that did not
  record the job id.

| # | Stage | Condition |
|---|---|---|
| 1 | `canceled` | `state = canceled` |
| 2 | `done` | `state = done` (phase 2 puts `deploy` before this row) |
| 3 | `inbox` | proposed |
| 4 | `merge` | `in_progress`, claimed from `review`, lease not a job's, merge gate open |
| 5 | `review` | `in_progress`, claimed from `review`, lease not a job's |
| 6 | `research` or `development` | working; `research` with a label of section 2.1 |
| 7 | `needs-you` | open owner question (a decision or an action, AB-3986), or `blocked` on `person`, or `blocked` with `blocked_on` unset and not parked; a `needs-owner` label with no open question is the lead's to convert and does not set this stage |
| 8 | `measuring` | `blocked`, label `experiment`, park lines in the newest handoff |
| 9 | `blocked` | `blocked` |
| 10 | `merge` | `review`, merge gate open |
| 11 | `review` | `review` |
| 12 | `research` | a label of section 2.1 |
| 13 | `ready` | `ready` |
| 14 | `backlog` | `backlog` |

Reads also return `needs_owner`, true when the task has an open owner question,
or is open and labelled `needs-owner` (the label with no open question is
conversion debt, AB-3986). The Waiting band lists the tasks with an open
owner question beside their own stage, so it shows a question on a task that is
being worked on; it only counts the tasks that carry the label with no open
question (section 4). It also reads open questions on closed tasks, with the
query the inbox uses (`open_questions`). A job waiting behind `max_jobs` holds
the lease and reads as `development`; phase 2 can have the client report the
queue.

Notes on the rows:

- Rows 4 and 5 are a lead (or a person) reviewing in its own session:
  `claim_task` moves a `review` task to `in_progress` and records
  `in_progress_from = 'review'` (`crates/autobahn-server/src/service/tasks.rs`,
  the claim's `UPDATE`), so without them a lead's review would read as
  development. A job's lease on such a task is rework, and falls to row 6.
- Row 6 comes before the `blocked` rows because `claim_task` leaves a
  `blocked` task `blocked` (the same `UPDATE` moves only `backlog`, `ready`
  and `review`): a resumed experiment holds a live lease while still
  `blocked`, and it is being worked, not measuring.
- Row 7 "not parked" means row 8's condition does not hold, so a parked
  experiment whose `blocked_on` was never set is still `measuring`. A parked
  experiment marked `person` by hand is `needs-you`: a person said a person
  must act.
- Row 9 takes the rest of `blocked`: `blocked_on = 'external'` without park
  lines, for example a backfill someone marked `external` by hand.
- Row 12 is reached only in `backlog` or `ready`; rows 1-11 take the other
  states.

The function is total: rows 1-3 take `canceled`, `done` and every open
proposed task; rows 4-6 take every working task; rows 7-9 take the rest of
`blocked`; rows 10-11 the rest of `review`; rows 12-14 `ready` and
`backlog`. An `in_progress` task is always working, so it never reaches
row 7.

There is no `test` stage. A worker's own test runs are part of
`development`, experiments are `measuring`, and CI is `merge` once phase 2
reports it.

Phase 2 adds two rows without renumbering the rest (section 6): `1b` —
`deploy`, before `done`: `state = done`, the project declares a deploy step,
and no deploy record covers the task (question Q3); and `8b` — `merge` with
detail "waiting on CI": `blocked` with `autobahn-park: ci` lines in the
newest handoff, once the Integrator writes them ("Parking on CI" in
docs/design.md).

### 2.1 The research set

Labels that put a task in `research`: `research-read` (reading tasks,
journal 2026-12-22-research-skill.md), `research`, `design` and
`investigation` — all four, the owner's answer to Q4 (2026-12-29). The last
three are a convention this design introduces; nothing writes them today,
so `research-read` does the work and the lead labels design and
investigation tasks when filing. `research-flag` is not in the set: an open
flag is proposed and reads as `inbox` (row 3), and an accepted flag spawns
a `research-read` task. The set is one `const` in the server
(`RESEARCH_LABELS`, `crates/autobahn-server/src/service/stage.rs`), so
widening it is a one-line change.

### 2.2 Cases walked through the table

| Case | Signals | Row | Stage |
|---|---|---|---|
| Lease expired, sweep not yet run | `in_progress`, not claimed from `review`, lease past expiry | 6 | `development`, "lease of `<holder>` expired `<age>` ago" |
| Lease expired, swept | the sweep moves `in_progress` to `ready`, or to `review` when claimed from review | 13 or 11 | `ready` or `review` |
| Single attempt rejected, task left in review | `review`, newest attempt's newest review `reject` | 11 | `review`, "rejected `<age>` ago, awaiting rework" |
| Single attempt rejected, task sent back | `ready` | 13 | `ready`, "rework after rejection" |
| Group between slots | an open group, one slot ended, the next planned | 6 | `development`, "1 of 3 done" |
| Group accepted, no selection | `review`, group finished, attempts accepted, no selection | 11 | `review`, "group finished, no attempt chosen" |
| Parked experiment, `blocked_on = person` | `blocked`, `experiment`, park lines, `person` | 7 | `needs-you`, "blocked on a person" |
| Parked experiment, `blocked_on` unset | `blocked`, `experiment`, park lines | 8 | `measuring` |
| Open question, running task | live job lease, question open | 6 | `development`; `needs_owner` true |
| Open question, task in review, accepted | `review`, gate open, question open | 7 | `needs-you`, "question `#qN` open" |
| Open question, blocked task | `blocked`, question open | 7 | `needs-you` |
| Open question, canceled task | `canceled`, question open | 1 | `canceled`; `needs_owner` true, so the Waiting band shows a question that should be withdrawn |

The question on an accepted task in review wins over `merge` on purpose:
the lead may merge it, but the owner's answer may change what is merged.

### 2.3 The stage detail (one-liner)

`stage_detail` is derived with the stage and answers "what exactly is it
waiting on or doing", the line the owner reads on the pipeline view. Empty
when there is nothing beyond the stage name. Per stage:

| Stage | Detail |
|---|---|
| `inbox` | "proposed by `<creator>` `<age>` ago" (held creator as the board shows it) |
| `backlog` | empty |
| `research` | "queued" when `ready` (empty in `backlog`) / "reading under `<lease holder>`" / the `development` details for a group-run task |
| `ready` | "ready for `<age>`" / "newest attempt failed `<age>` ago" / "rework after rejection" |
| `development` | "`<lease holder>` holds the lease, expires in `<t>`" / "lease of `<holder>` expired `<age>` ago" / "1 of 3 done" for a group between slots (the total leaves out `replaced` and `canceled` slots) |
| `measuring` | "waiting on experiment `<id>`" (first id, "+N more" when several) |
| `review` | "attempt by `<agent>` awaits review (`<age>`)" / "rejected `<age>` ago, awaiting rework" / "in review, no attempt recorded" / "group finished, no attempt chosen" / "group abandoned, no attempt chosen" / "accepted `<age>` ago; a newer job's attempt is not yet recorded" (gate shut by the newest job claim) / "held by `<holder>`" (rows 4-5) |
| `merge` | "accepted `<age>` ago; branch `<attempts.branch>` unmerged" or "attempt of slot `<n>` chosen from group" |
| `needs-you` | "question `#qN` open `<age>`: `<question, first 100 chars, whitespace runs and newlines collapsed to one space>`" / "blocked on a person for `<age>`" |
| `blocked` | "blocked on external for `<age>`" |
| `done`, `canceled` | empty |

Ages and holders come from columns the reads already load
(`lease_expires_at`, `updated_at`, question rows, the newest attempt). The
detail is presentation, not contract: clients must not parse it, and the
docs for the field say so.

## 3. Where derivation runs, and its cost

Server-side, at read time, in the service layer — one function in a new
`crates/autobahn-server/src/service/stage.rs` — so the MCP tools, the JSON
endpoints and the web UI cannot disagree. `stage` and `stage_detail` are
`Option`, skipped by sqlx, filled only by `get_task`, `search_tasks` and
`project_brief`, and omitted elsewhere. `TaskBrief`
(`crates/autobahn-server/src/brief.rs`) needs its own fields: `project_brief`
returns only `stage` (and `needs_owner`), without the detail, for size.
Computed, never stored: there is no `tasks.stage` column, no event, and
nothing to migrate when a rule changes.

Per page of tasks (the board reads at most 20 per column, `?state=` at most
500; journal 2026-12-14-board-column-caps.md), the signals need:

- columns already loaded: `state`, `proposed`, `blocked_on`,
  `lease_expires_at`, `lease_session_id`, `in_progress_from`, labels;
- one batched query over the page's task ids for the newest attempt — its
  outcome, agent, branch and time, its newest review's verdict and time, and
  its group's newest selection (`attempts_task` and `reviews_attempt`
  indexes);
- one for the newest group, its slot counts and its newest selection
  (`attempt_groups_task`, `group_jobs`, `group_selections`);
- one for open owner questions (`owner_questions_state` index);
- one for the newest job claim, over the lease lifecycle events
  (`events_task` index), only for the page's tasks in `review` or
  `in_progress` — the states whose rows read the merge gate;
- the park lines, next.

Up to five extra indexed queries per read (attempts, groups, questions, and
the job claims and park lines when the page has a task that needs them),
each `IN`-bounded by the page size (the last two by the matching subset),
is in line with what the board and `attention` already do.

### 3.1 Reading park lines

Only a `blocked` task labelled `experiment` needs its newest handoff. One
query reads those bodies for the page (`group_id IS NULL`, newest first),
and `parked_experiments` parses them. `lead_demand` already does this per
project (`crates/autobahn-server/src/service/lead_demand.rs`). A cache
column was ruled out: it is overwritten in place, so it cannot give the
park lines at a past time. Reopen if the read is measurably slow.

### 3.2 The stage at a past time

The stage is a pure function `stage(history, t)`. The history is the task's
events plus the rows of `handoffs`, `attempts`, `reviews`,
`group_selections`, `group_jobs` and `owner_questions`, each used only if
its time is at or before `t`. The function never reads the clock or a value
that is overwritten in place. A live read builds the same signals from
current columns with `t` = now. A stage timeline is the function applied at
each change and each lease expiry, so a later taxonomy recomputes the past.

Values that are overwritten in place come from their own timestamps: a
question is open at `t` when `created_at <= t` and neither `answered_at`
nor `withdrawn_at` is at or before `t`; a group's state comes from
`group_created`, `group_abandoned` and its slots' times, not from
`attempt_groups.state`; labels from the `task_created` and `task_updated`
events, and `needs-owner` also from `label_added` in
`owner_question_asked` and `label_removed` in `owner_answered` and
`owner_question_withdrawn`.

A lease's expiry at `t` is computed from events up to `t`: `at` plus
`lease_minutes` for a `task_claimed` or `lease_renewed`, then at least 30
minutes after each later `progress` or `handoff_written` event by the same
actor. A release, a completion, a state change, `lease_expired` or
`lease_broken` ends it; after a `lease_broken`, the claim that broke the lease
follows in the same transaction and starts a new one.

Two values were not recorded before task 1 (AB-4043), which adds them:

- `blocked_on` in the `task_released` event;
- `group_jobs.ended_at`, because a group's finish writes no event.

Migration 0039 fills `ended_at` for slots already `ended`, `canceled` or
`replaced`: the attempt's `created_at`, else the later of the group's
`updated_at` and the slot's `claimed_at`. An open group's `updated_at` is
when it was created or last reopened, so for its slots without an attempt
this is an approximation: too early for a slot that ended after that time,
too late for one that ended before the group was reopened. In a finished
group `updated_at` is when the group finished, so the value is too late for
a slot without an attempt that ended before the last one. New writes set it
when a slot first leaves `planned` or `claimed` for one of those states.
A slot exists from its `group_created` or `group_jobs_added` event.

Older history uses these defaults: no labels before migration 0011;
`blocked_on` replayed from the release rule for a `task_released`
event without the key (before AB-4043), and unset before 0032;
`lease_expired` without `to` means `ready`.

## 4. The web pipeline view

A read-only view of tasks grouped by stage, in SDLC order, replacing
kanban-style reading. The owner does not drag anything; every mutation
stays in MCP and the state machine.

- **Order**: the flow strip runs `inbox`, `backlog`, `research`, `ready`,
  `development`, `measuring`, `review`, `merge`, then `done` as a count for
  the period (no cards; `canceled` not shown). The two waiting stages,
  `needs-you` and `blocked`, sit as a separate "Waiting" band above
  the strip — they are interruptions of the flow, not steps of it, and
  `needs-you` is the one the owner must act on, so it comes first and is
  highlighted like the project page's "Needs a lead" row. Its "Needs you" group
  also lists every task with an open owner question (a decision or an
  action), beside its own stage, closed tasks included. It does not list a
  task whose only signal is the `needs-owner` label: `needs_owner` is true
  on it, but by AB-3986 it is the lead's to convert, not the owner's to
  read, so the band shows those only as the count the inbox shows ("needs
  conversion").
- **Per project**: the pipeline is a section of `/p/{KEY}`, and the default
  view (the owner's answer to Q2, 2026-12-29); the board stays reachable via
  `?view=board`, and `?view=pipeline` names the default, combining with the
  existing `?ws=` filter as the board does. The kanban board stays for
  operators. A URL with `?state=` or `?proposed=` and no `?view=` opens the
  board: those are the board's parameters, and the overview's counts
  (`/p/{KEY}?state=...`, `/p/{KEY}?proposed=true`), the inbox's research
  flags and the board's own "+N more" links name them without a view. The
  board's links that would otherwise carry neither (its filter-clear links,
  its workstream tags) add `view=board`. A parameter the shown view does
  not read (`?stage=` on the board, `?state=` or `?proposed=` under
  `?view=pipeline`) gets a note.
- **Fleet-wide**: a new `/pipeline` page (and `/pipeline.json`): one row
  per project the UI shows, stage counts as the columns of the strip, and
  under each project the tasks of the attention-worthy stages (`needs-you`,
  `measuring`, `review`, `merge`, `development`) as rows. A stage cell
  links to the project pipeline filtered to that stage (`?stage=`), which
  lists up to 500 like the board's `?state=`.
- **A task row** shows ref (linked to `/t/{REF}`), title, and
  `stage_detail` — "waiting on experiment 7f2c…", "accepted 2 d ago; branch
  task/ab-123 unmerged", "question #q2 open 5 h: …". A row listed under
  "Needs you" for a question while in another stage shows that stage as a
  tag and the question's line as its detail. Caps per stage as the
  board's per-column caps (20), with "+N more" links to `?stage=`; a stage
  heading's count links there too (rule L4 of docs/web-ui-redesign.md).
  `done` is the count of tasks done in the page's period (`?days=`, by
  their last change), plain text: no list shows exactly those.
- **Counts** derive the stage of every open task with no 500-row limit;
  `/pipeline` runs the query once across the visible projects, without
  `body` and `acceptance` (`Service::pipeline_tasks`, AB-4046, journal
  `2027-01-01-fleet-pipeline-page.md`). The project page does not leave
  them out yet: it pages through `search_tasks_page`, which loads them
  (AB-4045, journal `2026-12-30-project-pipeline-view.md`). Both count
  with one rule (`in_stage` in `web/mod.rs`), so their counts agree.
- Plumbing follows the existing pages: data structs in `web/app.rs`, ts-rs
  bindings regenerated, `web-dist/` rebuilt, CSP unchanged, router tests
  pin `?view=`, `?stage=` and unknown values (empty view with a note, as
  the board treats unknown `?state=`).

## 5. Consistency rules

- **Exactly one stage per task.** The derivation is one ordered table; the
  first matching row wins, and the function is total over every
  (state, signals) combination (section 2).
- **Precedence when signals conflict** is the row order. The cases that
  motivated it:
  - Work in hand wins over everything but terminal and proposed (rows 4-6
    before 7-14): a lead reviewing, a job running, a resumed experiment.
    An open question or `needs-owner` on such a task does not change its
    stage; an open question lists it in the Waiting band beside its stage,
    and the label alone is only counted there (section 4). Reopen if the
    owner misses questions this way: the alternative is to move row 7
    above row 4.
  - A question or a person on a task not being worked wins over parked,
    external, review and merge (row 7 before 8-11): the owner's answer may
    change what is measured or merged.
  - A parked experiment whose `blocked_on` was set to `person` by hand is
    `needs-you` (row 7 before 8): the explicit marker outranks the park
    lines.
  - `review` state with park lines in an old handoff: row 8 requires
    `blocked`, so the task is `review` or `merge`. The state machine
    outranks stale text.
  - An accepted review with a newer attempt: the merge gate reads the
    **newest** attempt's newest review, so the task is `review`, not
    `merge`; new work reopens the gate. (`review_attempt` may review an
    older attempt than the newest; that review does not advance the
    stage.) A failed newest attempt keeps the gate shut too.
- **Tests pin the derivation table.** A table-driven test in
  `crates/autobahn-server/tests/` builds one task per row of section 2, per
  case of section 2.2 and per conflict case above, through the public
  service calls (claim, handoff with park lines, record_attempt,
  review_attempt, groups, ask_owner), and asserts the stage, `needs_owner`
  and a detail substring. A replay test runs each case's calls, then
  asserts that `stage(history, now)` equals the live read, and that
  `stage(history, t)` for each earlier step equals what the live read
  returned at that step. A rule change must edit the table in the doc and
  the test together.
- **The stage never feeds back into behaviour.** No scheduling, demand,
  attention or gate reads `stage`; it is presentation. This keeps the
  derivation free to change without migrations or semantics reviews.

## 6. Phase split

**Phase 1 (no new client or lead writers):** rows 1-14 of section 2, `stage`,
`stage_detail` and `needs_owner` on reads, the stage timeline once task 1
records its two values, usage by stage (section 6.1) and the pipeline
views. The `merge` stage is coarse: "accepted, task not done" with the
unmerged branch named, and no CI visibility; `done` is terminal with no
deploy stage. Every signal is already written by the server, the client or
the lead skills.

**Phase 2 (one new writer each):**

- **CI**: when the Integrator ships ("Parking on CI" in docs/design.md), a
  `role: integrator` job parks a blocked task on `autobahn-park: ci
  <owner/name>@<sha> <id>` lines. Row 8b turns those into `merge` with
  detail "waiting on CI for `<sha>`". The park-line read of section 3.1
  then also parses `ci` lines with their sha, and the same read covers
  blocked tasks without the `experiment` label. No GitHub poller: the
  server stays disconnected from CI, as `lead_demand` is from SystemsLab.
- **Deploy**: the server has no release or deploy record; releases today
  are tags, package publishes and CHANGELOG entries in the repositories,
  plus release tasks in the tracker, none of which the server can read as
  "this task's artifact shipped". The owner deferred the stage (Q3,
  2026-12-29): `done` is the last stage, and no deploy stage or setting is
  built until they revisit after using the pipeline page. If they want it,
  the small version is a per-project setting (a `deploy` flag beside
  `lead` in `projects`, set by `update_project`) plus a deploy record: a
  release task or label the release procedure already creates, named in
  the setting. Row 1b then reads it.
- **PR state** (open/merged without CI): same route as CI, the
  Integrator's merge report, not a webhook. Reopen webhooks only if the
  coarse `merge` stage proves misleading in practice.
- **Queued jobs**: the client could report a job waiting behind
  `max_jobs`, so it reads as `ready` rather than `development`.

### 6.1 Usage by stage

Two views read the same usage rows (`attempts`, `reviews`, `lead_usage`).
Each row goes whole into one bucket of each view, so the totals are equal.

- By stage: an attempt counts in the stage at its job's `task_claimed`
  event (`attempts.job_id`), not at `created_at`, which is after the task
  reached review. Use the job's first `task_claimed`; without one, or
  without a job id, `created_at` minus `duration_ms`, taken as 0 when unset.
  A review counts in the stage at `usage_started_at`, else at
  `created_at`. Lead windows go in "no stage": one can span a day and many
  tasks.
- By actor: an attempt counts in its task's stage at that time, a review
  in `review`, and a lead window in `orchestration`. This covers all
  recorded spend, including project-level lead windows, which have no task
  to join through.

Rows with no usage are counted and shown as "usage not recorded". A review
a lead does in its own turns counts as orchestration. A review with `usage`
but no transcript window can be counted twice if its session is also
recorded.

"Accounting schema" in docs/design.md plans a `usage_ledger` with a role
and a task per row, and a task tag for `record_lead_usage` ("Recording the
role"). When it ships, these views read it, and tagged lead windows move
from "no stage" to their task's stage. Phase 2 needs nothing more here.

## 7. What does NOT change

- The task states, their transitions, and every rule that reads them:
  leases, dispatch, `lead_demand`, `attention`, the review gate, release
  states, the intake gate.
- Lease semantics and demand reasons.
- Every existing tool's contract: `stage`, `stage_detail` and
  `needs_owner` are additive fields on reads; no tool takes a stage
  argument, and nothing writes one. Task 1's additions are new keys in
  existing events and a new nullable column.
- The kanban board stays; the pipeline view is a second (possibly default)
  read of the same data.
- Parking still reuses `blocked` ("Experiments" in docs/design.md ruled a
  new state out); this design is the complement: the reading layer that
  makes `blocked`-as-parked legible.

## 8. Ruled out

- **A stored `tasks.stage` column kept by writers.** Every state-changing
  path (and handoff, review, question, group and label writes) would have
  to maintain it, and a missed writer shows a stale stage with no way to
  tell. It would also break `stage(history, t)`: a stored stage has no
  past. Derivation at read time cannot drift. Reopen only if the read-time
  queries measurably slow the board or `search_tasks`.
- **A park-line cache column** (`tasks.park_lines`, in the first draft of
  this design). It is overwritten in place, so it cannot answer for a past
  time, and only `blocked` tasks labelled `experiment` need a handoff body
  (section 3.1). Reopen if that read is measurably slow; a cache must then
  be keyed by handoff, not by task.
- **New task states for measuring/merge/needs-you.** The "Experiments"
  design already rejected a `parked` state: a migration, state-machine and
  client changes for a condition the data identifies. The same holds for
  every stage here. Reopen condition unchanged from that design.
- **Deriving only in the web UI.** The MCP clients and the lead skills
  would re-implement (and skew from) the table; the lead reads
  `search_tasks`, not the web. The service is the one place both share.
- **A GitHub/CI poller on the server for the merge stage.** The server
  stays passive and disconnected from lab and CI; the caller-reports
  pattern (`lead_demand.finished_experiments`, Integrator park lines)
  already covers it. Reopen if the Integrator does not ship and the coarse
  `merge` stage misleads.
- **Stage-driven behaviour** (e.g. dispatch or attention reading stages):
  rejected to keep the derivation freely changeable; see section 5.
- **A second usage-accounting scheme for stages.** Section 6.1 reads the
  existing rows now and the planned `usage_ledger` later.

## 9. Implementation tasks

Filed in the AB backlog by the lead, each self-contained (worker
instructions in the task body). Order: 1 and 2 (AB-4044, shipped), then 3
(AB-4045) and 6, then 4; 5 when the Integrator ships. Deploy is not filed:
the owner deferred it (Q3, 2026-12-29).

1. **server: record what a past stage needs.** `blocked_on` in
   `task_released` and `group_jobs.ended_at` (migration 0039, with the
   backfill of `docs/pipeline.md` section 3.2). Acceptance: a test per
   writer reads the value back; the backfill is tested on slots with and
   without an attempt; a reopened group keeps its earlier slots' end times;
   the CHANGELOG has the rollback statements.
2. **server: derived `stage`, `stage_detail` and `needs_owner` on task
   reads.** `service/stage.rs` with the table of `docs/pipeline.md` section
   2 (rows 1-14, details per 2.3, research set per 2.1) as a function of a
   signals struct and a time, and the live read that fills the struct from
   current columns; `Option` fields on `Task` and `TaskBrief` per
   section 3; batched signal reads and the park-line read per sections 3
   and 3.1; returned by `get_task`, `search_tasks` and `project_brief`.
   Acceptance: the table-driven test of section 5 with one case per row,
   per case of section 2.2 and per conflict case; tool descriptions
   updated; no behaviour reads the stage; tests mutation-checked. The replay
   test of section 5 belongs to task 6.
3. **web: the project pipeline view.** `/p/{KEY}` gains the pipeline
   section per `docs/pipeline.md` section 4 (strip order, Waiting band
   with the tasks that have an open question and a count of the label-only
   ones, per-stage caps and `?stage=`, `?view=` switch; default per the
   owner's answer to Q2); ts-rs bindings and
   `web-dist/` rebuilt; router tests pin the parameters and unknown values.
   Needs task 2 and the answer to Q2. Acceptance: a parked experiment task shows
   under Measuring with its experiment id; an accepted-unmerged task under Merge
   with its branch; board unchanged under `?view=board`.
4. **web: the fleet-wide `/pipeline` page.** One row per visible project
   with stage counts and the attention-worthy stages' tasks per section 4;
   `/pipeline.json`; linked from the nav; same exclusion rules as `/`
   (`--ui-exclude-project`). Needs task 3. Acceptance: counts match per-project
   pipelines; hidden projects absent; router tests.
5. **server: `merge` from `ci` park lines (phase 2, after the Integrator
   writes them).** Row 8b of `docs/pipeline.md` section 2: `blocked` with
   `ci` park lines is `merge`, detail "waiting on CI for `<sha>`"; a `ci`
   park-line parser that keeps the sha; derivation and replay tests
   extended. Blocked on the Integrator rollout stage that makes the
   supervisor read `ci` lines ("Parking on CI", docs/design.md).
6. **server: stage timeline and usage by stage.** Builds the signals struct of
   task 2 from history (`docs/pipeline.md` section 3.2) and applies it at each
   change, for `stage(history, t)`; adds the usage views of section 6.1. The
   data of the task page `/t/{REF}` gains `stage_timeline`;
   `/p/{KEY}/usage.json` gains `by_stage` and `by_actor`; both are shown on
   their pages, the usage views on `/usage?project=KEY` (the project page's
   usage section is one line linking there since AB-4426). Needs tasks 1
   and 2. Acceptance: the replay test of section 5; both usage views equal
   the sum of all usage rows on a fixture with a failed attempt, a windowed
   review, a review without usage and an unattributed lead window.

## 10. The owner's answers

Asked as structured `ask_owner` questions on AB-3996 and answered by the
owner on 2026-12-29. The design above uses the answered values.

**Q1: stage names — the state names (option b).** The design's names,
except `backlog` instead of `idea`, `ready` instead of `queued`, and
`blocked` instead of `waiting-external`. The full set: inbox, backlog,
research, ready, development, measuring, review, merge, needs-you, blocked,
done, canceled. The `blocked` stage is narrower than the `blocked` task
state — a parked experiment is `measuring`, a task waiting for a person is
`needs-you` — which is said wherever the names are documented and in the
tool descriptions (section 2; `get_task`, `search_tasks` and
`project_brief` in `crates/autobahn-server/src/mcp.rs`). There is no test
stage: a worker's own tests are development, and CI will show under merge
later.

**Q2: the default project page — the stage view.** The board stays one
click away under `?view=board` (section 4; the web task, AB-4045).

**Q3: a deploy stage — later.** `done` is the last stage; no deploy stage
or per-project setting is built until the owner revisits after using the
pipeline page (section 6).

**Q4: research labels — all.** The research set is `research-read`,
`research`, `design` and `investigation` (section 2.1).
