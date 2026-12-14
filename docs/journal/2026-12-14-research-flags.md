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

A research tool files arXiv papers it flags as tasks labelled
`research-flag`. Its first run on 2026-12-14 filed about 1,190 across 14
projects in `ready` (RESEARCH-399). The owner moved new flags to `backlog`.
This entry records whether autobahn needs more than that, and the design.

## Current result

Outcome open: the design is written, waiting for the owner's decision.
`docs/design.md`, "Research flags", weighs a new state, a label the server
sets aside, a count only, and a separate project per project, and
recommends the label (option 2). No code changed.

Measured on the production server on 2026-12-14 (recorded in the design
section with the queries):

- AB: 523 tasks, 319 of them flags (300 open in backlog, 19 done).
- AB's `project_brief` `open_tasks` (limit 100) held 80 flags and 9 of the
  16 backlog tasks that are not flags.
- `autobahn-client maintain` reads every task with `limit: 500`
  (`crates/autobahn-client/src/maintain/mod.rs`), so 23 of AB's done or
  canceled tasks are not read. This is a bug the flags caused; the design
  lists its fix as implementation step 2.

## Decisions

- Recommended option 2: flags stay in `backlog`; `search_tasks` gains an
  opt-in `exclude_label`; `project_brief`, the board, the overview and the
  maintain collector leave `research-flag` out. Reason: it fixes every
  measured problem with no migration, and the research tool needs no change.

## Ruled out

- A new state (option 1): needs a migration that rebuilds `tasks` (its state
  has a `CHECK` constraint, `migrations/0001_init.sql`), new arms in the
  client's release fallbacks, and the brief change anyway. Reopen if the
  owner wants flags out of every state-filtered list without readers opting
  in, or a second bulk kind of non-dispatchable task appears.
- A count only (option 3): fixes none of the measured problems. Reopen if
  every lead answers flags daily, so open flags stay few.
- A separate project per project (option 4): no autobahn change, but leads
  must look at two projects and 14 siblings appear. Reopen if the owner
  prefers no autobahn change.

## Left to do

- Owner decision on the option and on the overview badge (design section,
  "Questions for the owner").
- File the implementation tasks listed under "Recommendation".
