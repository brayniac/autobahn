---
status: open
opened: 2026-12-14
updated: 2026-12-14
task: AB-523
branch: task/ab-523
prs: []
---

# Where research-flag tasks live

## Goal

A research tool, kept in a separate private repository, files arXiv papers it
flags as tasks labelled `research-flag`. Its first run on 2026-12-14 filed
about 1,190 across 14 projects in `ready`. The owner moved new flags to
`backlog` the same day. This entry records whether autobahn needs more than
that, and the design.

## Current result

Outcome open: the design is written and reviewed in three rounds, and waits
for the owner's decision. `docs/design.md`, "Research flags", weighs a new
state, a default exclusion of the label from open-task reads, a count only,
and a separate project per project, and recommends the default exclusion
(option 2). No code changed.

Measured on the production server on 2026-12-14 (the queries are in the
design section):

- AB: 523 tasks, 319 of them flags (300 open in backlog, 19 done).
- AB's `project_brief` `open_tasks` (limit 100) held 80 flags and 9 of the
  16 backlog tasks that are not flags.
- `autobahn-client maintain` reads every task with `limit: 500`
  (`TASK_LIMIT` in `crates/autobahn-client/src/maintain/mod.rs`), so 23 of
  AB's done or canceled tasks are not read. The limit is older than the
  flags; the flags took AB past it. Paging that read is a separate task.

## Decisions

- Recommended option 2 with exclusion by default: `search_tasks` leaves
  `research-flag` tasks in `backlog` or `ready` out of calls that list open
  tasks and give no `label`, unless asked (`include_flags`), so the brief, the
  board and older skills lose them with no change, and the research tool's
  recovery search (`open_only: false`) is unaffected. The first draft
  (15c9ec1) made exclusion opt-in; review found that its claim "an older skill
  sees flags as today" was false for the brief, and that every reader would
  have needed a change.
- `counts` in `project_brief` keeps counting flags; `research_flags` is
  added. Reopen if a reader uses `counts.backlog` as planned work and cannot
  read `research_flags`.

## Ruled out

- A new state (option 1): a migration that rebuilds `tasks` (its state has a
  `CHECK` constraint, `crates/autobahn-server/migrations/0001_init.sql`), new
  arms in the client's release fallbacks, and the same brief and board
  changes. Same reasons as `2026-12-08-experiment-tasks.md`. Reopen if the
  owner wants flags out of every state-filtered list through the state itself,
  or a second bulk kind of non-dispatchable task appears.
- A count only (option 3): meets none of the other criteria. Reopen if every
  lead answers flags daily, so open flags stay few.
- A separate project per project (option 4): leads must look at two projects
  and 14 siblings appear. Reopen if the owner prefers no autobahn change.
- A typed column instead of the label: needs a migration and a research-tool
  change, and cannot be cleared by a lead who turns a flag into work, which
  is the wanted behaviour here. Reopen if labels gain per-actor write rules
  and flags must not be cleared.

## Review findings

Design review of 15c9ec1 (fresh agent, 2026-12-14): the mixed-version claim
for older skills was false; exclusion by default and a typed column were not
weighed; the maintain limit was called a bug the flags caused when it is
older; readers that still count flags (`list_projects`, the overview backlog
column, `workstream_state_counts`) were not listed; the board's flags
section assumed a sort and a `?label=` filter that do not exist; the
`maintain` skill ships in the client binary; the design named another
project's task keys and private file paths. All are answered in 55afe2c.

Round 2 on 55afe2c (fresh agent, 2026-12-14): the default rule dropped a
flag from a `needs-owner` or other label search while the overview still
counted it, and from state searches once claimed; it now applies only with no
`label` and only to flags in `backlog` or `ready`. The design said flags are
created in `backlog`; the research tool still creates them in `ready`, so the
overview's ready column and Ready rule also subtract flags. A proposed flag's
effect on "Needs you" is stated. Path and wording fixes.

Round 3 on c493256 (the round-2 agent checking its findings): all eight
answered; the board's column counts subtracted claimed flags that the cards
still show, and one mixed-version bullet stated the old rule. Both fixed,
with wording fixes.

## Left to do

- Owner decision on the option and on the overview badge (design section,
  "Questions for the owner").
- File the implementation tasks listed under "Recommendation", and the
  separate paging task for `maintain`'s read.
