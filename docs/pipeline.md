# A derived SDLC stage per task, and the pipeline view

Design for AB-3996, 2026-12-29. Status: proposed; the owner questions at the
end are open. Journal: `docs/journal/2026-12-29-task-stage-pipeline.md`.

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

Every stage below derives from these. None is new; the one addition is a
cache column for the park lines (section 3).

| Signal | Where it lives | Written by |
|---|---|---|
| `state` | `tasks.state` (migration 0001) | the state machine |
| `proposed` | `tasks.proposed` (migration 0014, "Intake gate" in docs/design.md) | intake gate |
| labels | `task_labels` (migration 0011) | lead, workers, researcher |
| `blocked_on` (`person` \| `external`) | `tasks.blocked_on` (migration 0032; journal 2026-12-28-blocked-on.md) | `update_task`; set to `external` by a parked experiment release; cleared on leaving `blocked` by trigger |
| live lease, and whether it is a job's | `tasks.lease_expires_at`, `lease_session_id` (`Task::lease_job`, `crates/autobahn-server/src/model.rs`) | claim/renew/release |
| park lines in the newest handoff | `handoffs.body`, parsed by `autobahn_types::experiment::parked_experiments` (prefix `autobahn-park: systemslab `); cached per section 3 | the experiment worker's handoff ("Experiments" in docs/design.md); later the Integrator's `autobahn-park: ci` lines ("Parking on CI") |
| newest attempt and its newest review | `attempts` (`attempts_task` index), `reviews` (`reviews_attempt` index; verdict `accept` \| `reject`, migration 0003) | job end (`record_attempt`), lead (`review_attempt`) |
| newest attempt group and its selection | `attempt_groups` (state `finished` etc.), `group_selections` (migration 0018) | group dispatch, `select_attempt` |
| open owner question | `owner_questions.state = 'open'` (migration 0029) | `ask_owner` |
| `needs-owner` label | `task_labels` | lead skills |
| research flag | `OPEN_FLAG` (`service/mod.rs`): open proposed + `research-flag` label + creator files flags + unedited | researcher |

Two signals the server does not have today, and which phase 1 therefore
derives around (section 6): live PR/CI status, and whether a done task's
artifact is deployed.

## 2. The stage taxonomy and its derivation table

Working names; question Q1 asks the owner to settle them. One stage per
task, derived by the first matching row — the row order **is** the
precedence (section 5).

| # | Stage | Every condition must hold | Reads |
|---|---|---|---|
| 1 | `canceled` | `state = canceled` | state |
| 2 | `done` | `state = done` | state. Phase 2 splits `deploy` out of it (section 6). |
| 3 | `inbox` | `proposed` and not terminal (`OPEN_PROPOSED`) | proposed. Covers research flags and held actors' proposals; always state `backlog`, since a held actor's task is created there and frozen. |
| 4 | `measuring` | `state = blocked`, label `experiment`, park lines in the newest handoff, `blocked_on != 'person'` | state, labels, park cache, blocked_on. The owner's "Blocked — waiting for experiment" case. |
| 5 | `merge` | `state = review`, and the newest attempt's newest review has verdict `accept`, **or** the newest group is `finished` and its newest selection chose an attempt | state, attempts+reviews, groups+selections. Accepted but the task is not `done`, so the merge (and `complete_task`) is still ahead; mirrors `lead_demand`'s "a chosen attempt whose task is not done counts as not merged" ("Lead demand" in docs/design.md). |
| 6 | `review` | `state = review` | state. Detail says whether the newest attempt is unreviewed or rejected. |
| 7 | `needs-you` | an open owner question, **or** label `needs-owner`, **or** (`state = blocked` and `blocked_on != 'external'`) | questions, labels, state, blocked_on. `blocked_on` unset counts as a person, as `attention` treats it (journal 2026-12-28-blocked-on.md). |
| 8 | `waiting-external` | `state = blocked` | state, blocked_on. Reached only with `blocked_on = 'external'` (rows 4 and 7 took the rest): a machine or the clock, e.g. an experiment task whose newest handoff has no park lines. |
| 9 | `research` | label in the research set (section 2.1) | labels. Reached only in `backlog`, `ready` or `in_progress`: the label names the track, the detail says whether it is queued or being read and by whom. |
| 10 | `development` | `state = in_progress` | state, lease. A live lease is the normal case (a job when `lease_session_id` is a job id, else a session); an expired lease stays `development` with "lease expired" in the detail rather than a stage of its own. |
| 11 | `queued` | `state = ready` | state. Dispatchable now; the detail carries the age (AB-3694, ready-aged demand, reads the same condition). |
| 12 | `idea` | `state = backlog` | state. Accepted but not yet groomed to ready. |

The function is total: rows 1–3 take `canceled`, `done` and every open
proposed task; rows 4, 7 and 8 take all of `blocked` (4 needs park lines and
not-person; 7 takes person/unset; 8 takes the remaining `external`); rows 5–6
take all of `review`; rows 9–12 take `backlog`, `ready` and `in_progress`.

Phase 2 adds two rows without renumbering the rest (section 6): `4b` —
`state = blocked` with `autobahn-park: ci` lines in the newest handoff is
`merge` (detail "waiting on CI"), once the Integrator writes them ("Parking
on CI" in docs/design.md); and `2b` — `deploy` between `done` and the rest,
for a project that declares a deploy step (question Q3).

### 2.1 The research set

Labels that put an open, unblocked, unreviewed task in `research`:
`research-read` (reading tasks, journal 2026-12-22-research-skill.md),
`research-flag` (an accepted flag that stays open while its reading is
arranged), `research`, `design` and `investigation`. The last three are a
convention this design introduces; nothing writes them today, so phase 1
ships with the first two doing the work and the lead labelling design tasks
by hand. Question Q4 asks the owner whether to adopt them. The set is one
`const` in the server, so widening it is a one-line change.

### 2.2 The stage detail (one-liner)

`stage_detail` is derived with the stage and answers "what exactly is it
waiting on / doing", the line the owner reads on the pipeline view. Empty
when there is nothing beyond the stage name. Per stage:

| Stage | Detail |
|---|---|
| `inbox` | "proposed by `<creator>` `<age>` ago" (held creator as the board shows it) |
| `idea` | empty |
| `research` | "queued" / "reading under `<lease holder>`" |
| `queued` | "ready for `<age>`" |
| `development` | "`<lease holder>` holds the lease, expires in `<t>`" or "lease expired `<age>` ago" |
| `measuring` | "waiting on experiment `<id>`" (first id, "+N more" when several) |
| `review` | "attempt by `<agent>` awaits review (`<age>`)" or "rejected `<age>` ago, awaiting rework" |
| `merge` | "accepted `<age>` ago; branch `<attempts.branch>` unmerged" or "attempt `<n>` chosen from group" |
| `needs-you` | "question `#qN` open `<age>`: `<question, first 100 chars>`" / "labelled needs-owner" / "blocked on a person `<age>`" |
| `waiting-external` | "blocked on external `<age>`" |
| `done`, `canceled` | empty |

Ages and holders come from columns the reads already load
(`lease_expires_at`, `updated_at`, question rows, the newest attempt). The
detail is presentation, not contract: clients must not parse it, and the
docs for the field say so.

## 3. Where derivation runs, and its cost

Server-side, at read time, in the service layer — one function
`stage(&StageSignals) -> (Stage, String)` in a new
`crates/autobahn-server/src/service/stage.rs` — so the MCP tools, the JSON
endpoints and the web UI cannot disagree. `stage` and `stage_detail` are
added to the `Task` struct (`model.rs`) and so appear on `get_task`,
`search_tasks` (both details; `brief` already returns state and title, and
gains the two fields in its task rows) and `project_brief`'s open tasks.
Computed, never stored: there is no `tasks.stage` column, no event, and
nothing to migrate when a rule changes.

Per page of tasks (the board reads at most 20 per column, `?state=` at most
500; journal 2026-12-14-board-column-caps.md), the signals need:

- columns already loaded: `state`, `proposed`, `blocked_on`,
  `lease_expires_at`, `lease_session_id`, labels;
- one batched query over the page's task ids for the newest attempt and its
  newest review verdict (`attempts_task` and `reviews_attempt` indexes);
- one for the newest group and its newest selection
  (`attempt_groups_task`, `group_selections`);
- one for open owner questions (`owner_questions_state` index);
- the park lines — the costly one, addressed next.

Three extra indexed queries per read, each `IN`-bounded by the page size, is
in line with what the board and `attention` already do.

### 3.1 The park-line cache

The truth for "open park lines" is the newest handoff's body
(`parked_experiments`). Reading it at search time would mean loading the
newest handoff body for every `blocked` task on a page; handoff bodies are
whole markdown documents, and `attention` pays that price only for its own
narrow feed. So the park lines are mirrored to a column at handoff-record
time:

- Migration 0033 adds `tasks.park_lines TEXT` — a JSON array of
  `{kind: "systemslab" | "ci", id}` parsed from the newest handoff, `NULL`
  when it has none. Parsing both kinds from the start costs nothing and
  makes row 4b (CI) a rule change, not a schema change.
- `Service` sets it wherever a handoff row is inserted (the `write_handoff`
  tool and the release path share `record_handoff`), from the body it is
  inserting; handoffs are append-only, so the newest write is always
  current. The migration backfills from each task's newest handoff.
- **The column is a cache, not a second source of truth.** The derivation
  table's row 4 is defined on the newest handoff; a test seeds tasks with
  parked and unparked handoffs and asserts the column equals
  `parked_experiments` of the newest body after every write path (write,
  release, project-merge).

`blocked_on = 'external'` is already set by the parked-experiment release
(journal 2026-12-28-blocked-on.md) but is not used as the measuring signal:
it can be set by hand on any blocked task, and the owner's question is
"which experiment", which only the park lines answer.

## 4. The web pipeline view

A read-only view of tasks grouped by stage, in SDLC order, replacing
kanban-style reading. The owner does not drag anything; every mutation
stays in MCP and the state machine.

- **Order**: the flow strip runs `inbox`, `idea`, `research`, `queued`,
  `development`, `measuring`, `review`, `merge`, then `done` as a count for
  the period (no cards; `canceled` not shown). The two waiting stages,
  `needs-you` and `waiting-external`, sit as a separate "Waiting" band above
  the strip — they are interruptions of the flow, not steps of it, and
  `needs-you` is the one the owner must act on, so it comes first and is
  highlighted like the inbox's "needs a lead" rows.
- **Per project**: the pipeline is a section of `/p/{KEY}`. Which of
  pipeline and board is the default is question Q2; the other stays
  reachable via `?view=board` / `?view=pipeline`, combining with the
  existing `?ws=` filter as the board does. The kanban board stays for
  operators either way.
- **Fleet-wide**: a new `/pipeline` page (and `/pipeline.json`): one row
  per project the UI shows, stage counts as the columns of the strip, and
  under each project the tasks of the attention-worthy stages (`needs-you`,
  `measuring`, `review`, `merge`, `development`) as rows. A stage cell
  links to the project pipeline filtered to that stage (`?stage=`), which
  lists up to 500 like the board's `?state=`.
- **A task row** shows ref (linked to `/t/{REF}`), title, and
  `stage_detail` — "waiting on experiment 7f2c…", "accepted 2 d ago; branch
  task/ab-123 unmerged", "question #q2 open 5 h: …". Caps per stage as the
  board's per-column caps, with "+N more" links.
- **Counts** come from one grouped query per project (stage is derived, so
  it is a read of the same page of tasks the cards need; the count line
  under the strip is exact, computed over all of the project's open tasks
  with the same batched signal reads — the open-task set is what
  `project_brief` already counts).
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
  - `review` state with open park lines in an old handoff: rows 4 and 4b
    require `blocked`, so the task is `review`/`merge`. The state machine
    outranks stale text.
  - A parked experiment task whose `blocked_on` was set to `person` by
    hand: row 4 excludes it, so it is `needs-you`. A person said a person
    must act; the explicit marker outranks the park lines.
  - An open owner question on a task with a live job (row 7 over row 10):
    the owner's list for `needs-you` is "blocked_on person, or an open
    owner question" and the view exists for the owner, so the question
    wins and the detail names it. Reopen if this hides too much running
    work: the alternative is to let a live lease win and carry the
    question in the detail.
  - An accepted review with a newer unreviewed attempt: row 5 reads the
    **newest** attempt's newest review, so the task is `review`, not
    `merge` — new work reopens the gate. (`review_attempt` may review an
    older attempt than the newest; that review does not advance the stage.)
- **Tests pin the derivation table.** A table-driven test in
  `crates/autobahn-server/tests/` builds one task per row of section 2
  (and one per conflict case above) through the public service calls —
  claim, handoff with park lines, record_attempt, review_attempt, groups,
  ask_owner — and asserts the stage and a detail substring. A rule change
  must edit the table in the doc and the test together.
- **The stage never feeds back into behaviour.** No scheduling, demand,
  attention or gate reads `stage`; it is presentation. This keeps the
  derivation free to change without migrations or semantics reviews.

## 6. Phase split

**Phase 1 (no new writers):** everything above — the derivation table rows
1–12, `stage`/`stage_detail` on reads, the park-line cache, the pipeline
views. The `merge` stage is coarse: "accepted, task not done" with the
unmerged branch named, and no CI visibility; `done` is terminal with no
deploy stage. Every signal is already written by the server, the client or
the lead skills.

**Phase 2 (one new writer each):**

- **CI**: when the Integrator ships ("Parking on CI" in docs/design.md), a
  `role: integrator` job parks a blocked task on `autobahn-park: ci
  <owner/name>@<sha> <id>` lines. Row 4b turns those into `merge` with
  detail "waiting on CI for `<sha>`". The cache already stores them
  (section 3.1), so this is a derivation-table change plus tests. No
  GitHub poller: the server stays disconnected from CI, as `lead_demand`
  is from SystemsLab.
- **Deploy**: the server has no release or deploy record; releases today
  are tags, package publishes and CHANGELOG entries in the repositories,
  plus release tasks in the tracker, none of which the server can read as
  "this task's artifact shipped". If the owner wants the stage (question
  Q3), the small version is a per-project setting (a `deploy` flag beside
  `lead` in `projects`, set by `update_project`) plus a marker that the
  release happened — the natural one being a release task or label the
  release procedure already creates, named in the setting. Until then,
  `done` is the final stage and no project shows `deploy`.
- **PR state** (open/merged without CI): same route as CI — the
  Integrator's merge report — not a webhook. Reopen webhooks only if the
  coarse `merge` stage proves misleading in practice.

## 7. What does NOT change

- The task states, their transitions, and every rule that reads them:
  leases, dispatch, `lead_demand`, `attention`, the review gate, release
  states, the intake gate.
- Lease semantics and demand reasons.
- Every existing tool's contract: `stage` and `stage_detail` are additive
  fields on reads; no tool takes a stage argument, and nothing writes one.
- The kanban board stays; the pipeline view is a second (possibly default)
  read of the same data.
- Parking still reuses `blocked` ("Experiments" in docs/design.md ruled a
  new state out); this design is the complement: the reading layer that
  makes `blocked`-as-parked legible.

## 8. Ruled out

- **A stored `tasks.stage` column kept by writers.** Every state-changing
  path (and handoff, review, question, group and label writes) would have
  to maintain it, and a missed writer shows a stale stage with no way to
  tell. Derivation at read time cannot drift. Reopen only if the read-time
  queries measurably slow the board or `search_tasks` after the cache
  (section 3.1) is in.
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
  already covers it. Reopen if Integrator does not ship and the coarse
  `merge` stage misleads.
- **Stage-driven behaviour** (e.g. dispatch or attention reading stages):
  rejected to keep the derivation freely changeable; see section 5.

## 9. Implementation tasks

To be filed in the AB backlog, each self-contained (worker instructions in
the task body), in this order. 1 → 2 → {3, 4} is the dependency chain; 5 is
independent of 3–4.

1. **server: cache the newest handoff's park lines on the task.**
   Migration 0033 `tasks.park_lines` (JSON `[{kind, id}]`, `NULL` when
   none; kinds `systemslab` and `ci` per `docs/pipeline.md` section 3.1);
   written on every handoff insert in the service; backfilled from each
   task's newest handoff; equivalence tests over write_handoff, the
   release path and project-merge; rollback statements in CHANGELOG as
   migrations 0024+ do. Acceptance: the column equals
   `parked_experiments`-style parsing of the newest handoff after every
   write path; a `ci` line is stored with kind `ci`; tests
   mutation-checked.
2. **server: derived `stage` and `stage_detail` on task reads.**
   `service/stage.rs` implementing the table of `docs/pipeline.md`
   section 2 (rows 1–12, details per 2.2, research set per 2.1); fields on
   `Task`; batched signal reads per section 3; returned by `get_task`,
   `search_tasks` and `project_brief` open tasks. Acceptance: a
   table-driven test with one case per derivation row and per conflict
   case of section 5, built through public service calls; tool
   descriptions updated; no behaviour reads the stage; tests
   mutation-checked.
3. **web: the project pipeline view.** `/p/{KEY}` gains the pipeline
   section per `docs/pipeline.md` section 4 (strip order, Waiting band,
   per-stage caps and `?stage=`, `?view=` switch; default per the owner's
   answer to Q2); ts-rs bindings and `web-dist/` rebuilt; router tests pin
   the parameters and unknown values. Acceptance: a parked experiment task
   shows under Measuring with its experiment id; an accepted-unmerged task
   under Merge with its branch; board unchanged under `?view=board`.
4. **web: the fleet-wide `/pipeline` page.** One row per visible project
   with stage counts and the attention-worthy stages' tasks per section 4;
   `/pipeline.json`; linked from the nav; same exclusion rules as `/`
   (`--ui-exclude-project`). Acceptance: counts match per-project
   pipelines; hidden projects absent; router tests.
5. **server: `merge` from `ci` park lines (phase 2, after the Integrator
   writes them).** Row 4b of `docs/pipeline.md` section 2: blocked + `ci`
   park lines → `merge`, detail "waiting on CI for `<sha>`"; derivation
   tests extended. Blocked on the Integrator rollout stage that makes the
   supervisor read `ci` lines ("Parking on CI", docs/design.md).

Deploy (question Q3) is deliberately not filed until the owner answers.

## 10. Questions for the owner

To be asked as structured `ask_owner` questions on AB-3996, one per topic,
in this form (recommendation marked):

**Q1 — stage names.** "The pipeline stages need names you will read every
day (docs/pipeline.md section 2). Which set?" Options: (a) *as proposed* —
inbox, idea, research, queued, development, measuring, review, merge,
needs-you, waiting-external, done, canceled; (b) *reuse state names where
they coincide* — backlog for idea, ready for queued, blocked for
waiting-external; (c) other (say which renames). Recommendation: (a) —
distinct names keep "stage" and "state" from being confused in
conversation and in bug reports, which matters because only one of them is
load-bearing.

**Q2 — the default project page.** "Which view is the default on
`/p/KEY`?" Options: (a) pipeline default, board at `?view=board`; (b)
board stays default, pipeline at `?view=pipeline`; (c) pipeline default on
`/p/KEY` and also replacing the per-project row expansion on `/`.
Recommendation: (a) — the direction that opened AB-3996 says the kanban
reading is the wrong default; operators keep the board one click away.

**Q3 — the deploy stage and per-project deploy config.** "Should done
tasks in projects with a deploy step show a `deploy` stage until the
artifact ships (docs/pipeline.md section 6), at the cost of a small
per-project setting and a marker the release procedure must set?" Options:
(a) yes, phase 2 as sketched (a `deploy` flag on the project plus a
release-task/label marker); (b) no deploy stage, done is final; (c) later
— ask again when phase 1 has been in use for a few weeks. Recommendation:
(c) — the sketch needs a real release procedure to bind to, and phase 1's
value does not depend on it.

**Q4 — the research/design label set.** "Which labels put a task in the
research stage (docs/pipeline.md section 2.1)?" Options: (a)
research-read and research-flag only (what exists today); (b) also adopt
design and investigation as labels the lead applies when filing such
tasks, and research as a catch-all. Recommendation: (b) — the stage is
only as complete as the labelling, and design tasks (like AB-3996 itself)
otherwise read as development.
