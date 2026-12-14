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
about 1,190 across 14 projects in `ready`. The owner decided that day that
new flags go to `backlog`. The research tool's change, filed in its own
project, is not yet made: it still creates flags with `"state": "ready"`
(`create_task` call in its `src/post.rs`). This entry records whether
autobahn needs more than that, and the design.

## Current result

Outcome open: the design is written and reviewed in eight rounds, and waits
for the owner's decision. `docs/design.md`, "Research flags", weighs seven
options: a new state; `search_tasks` leaving waiting flags out by default;
the brief, board and overview leaving them out with `search_tasks`
unchanged; ordering flags last; a count only; a separate project per
project; and one shared project. It recommends the third (option 3). No code
changed.

Measured on the production server on 2026-12-14. These figures are not in
the tree; they come from read-only calls: `project_brief` for AB with
`detail: "full"`, and `search_tasks` for AB with `label: "research-flag"`,
`open_only: false` and `limit: 500`.

- AB: 523 tasks (the sum of `counts`), 319 of them flags (300 open in
  backlog, 19 done).
- AB's `project_brief` `open_tasks` (limit 100) held 80 flags and 9 of the
  16 backlog tasks that are not flags; `counts.backlog` read 316. A second
  `project_brief` call later the same day again held 80 flags, and its 20
  `recent_events` were all work events. By then 9 of AB's 16 ready tasks
  were new flags (AB-524 to AB-532), from `search_tasks` with `label:
  "research-flag"` and `states: ["ready"]`: flags keep arriving in `ready`
  until the research tool's change is made.
- Before the move to backlog the brief held about 89 flags and no backlog
  tasks; that is computed from the counts, not measured.
- `autobahn-client maintain` reads every task with `limit: 500`
  (`TASK_LIMIT` in `crates/autobahn-client/src/maintain/mod.rs`), so 23
  (523 less 500) of AB's done or canceled tasks are not read. The limit is
  older than the flags; the flags took AB past it. Paging that read is a
  separate task.

## Decisions

- Recommended option 3: `project_brief`, the board and the overview leave
  `research-flag` tasks in `backlog` or `ready` out, through a `TaskFilter`
  field only the server sets, and the brief's events and the web
  `/activity` page leave out events of flag tasks. `search_tasks` and `GET
  /api/tasks` keep their defaults; the paging task for `maintain` adds an
  additive cursor to `search_tasks`. Earlier drafts recommended a default
  exclusion inside `search_tasks` with an `include_flags` parameter
  (55afe2c); the fourth review asked for the cheaper form to be weighed,
  and it meets every criterion except the maintain read, which needs
  paging; today the flags are the reason for that paging.
- `counts` in `project_brief` keeps counting flags, because it matches
  what `search_tasks` with `states` returns; `research_flags` is added.
  Reopen if a reader uses `counts.backlog` as planned work and cannot read
  `research_flags`.
- The MCP `catch_up` tool keeps flag events: it pages by id from the
  caller's mark, so nothing is lost. Reopen if a lead reports it unusable
  after a research run.

## Not recommended, pending the owner

The owner chooses among these in the design's question 1; none is ruled out
until then.

- `search_tasks` excluding by default (option 2): adds a public
  `include_flags` parameter and changes every open-state search; it fixes
  `maintain` sooner, with a client change.
- Order flags last (option 4): fails the board, activity and maintain
  criteria.
- A count only (option 5): meets none of the other criteria. Enough only if
  every lead answers flags daily.
- A separate project per project (option 6): leads must look at two projects
  and 14 siblings appear.
- One shared project (option 7): one extra project, but every project's
  flags sit under one customer and the work project's brief has no count.

## Ruled out

- A new state (option 1), not offered in owner question 1: it needs every
  change option 3 makes plus a migration that rebuilds `tasks` (its state
  has a `CHECK` constraint,
  `crates/autobahn-server/migrations/0001_init.sql`) and new arms in the
  client's release fallbacks. Same reasons as
  `2026-12-08-experiment-tasks.md`. Reopen if a second kind of task needs to
  leave state-filtered lists and a label has failed for it.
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

Round 4 on dc9ad8f (the lead's fresh review, 2026-12-14, fix first): the
cheaper forms of option 2 were not weighed (exclusion in the brief, board
and overview only; ordering only; one shared project); flag events fill the
brief's `recent_events` and the overview's last activity; nothing tells a
lead to answer flags; the default rule treated `open_only: false` and all
seven states differently and did not exempt `mine`; the owner question left
out the count-only option and this entry called options "ruled out" before
the owner chose; the Goal said the owner moved new flags to backlog; the
design said the move "did not change" the brief; and minor points (the
recovery search's `detail`, unsourced figures, `counts` against
`open_tasks`, the board flags section's `open_only`). All are answered in
8988b3d; the options are renumbered 1 to 7, and the
recommendation moved from the default exclusion (now option 2) to option 3.
The finding said `lead-suspend` uses `mine: true`; its step 5 tells the
lead not to, but option 2's rule exempts `mine` anyway.

Round 5 on 8988b3d (fresh agent, 2026-12-14, fix first): the web
`/activity` page keeps only the newest 1000 events of its window
(`ACTIVITY_LIMIT` in `crates/autobahn-server/src/web/mod.rs`), so flag
events do push work events off it; owner question 1 had five options and
question 3 mixed expiry into the cadence choice; "emptied the ready queue"
was no longer true; the brief's event filter did not say it runs before
`LIMIT`, keeps task-less events, or what it costs; option 3 said "all in the
server" though the overview and board need Svelte and generated-type
changes, and left out `ProjectBriefShort`; option 3 had no "what a caller
can no longer do"; the comparison table stated options 4, 6 and 7 without
their conditions; the board flags section's filters under `?ws=` and
`?state=` and its overlap with claimed flags were unstated. All are answered
in 096d84b: the `/activity` page joins the activity
criterion and option 3, question 1 drops option 1, expiry is question 4,
and the board section reads `states: ["backlog", "ready"]`.

Round 6 on c7c212c (the round-5 agent checking its findings): all nine
answered, verdict ready for the owner. It found three problems the fixes
introduced: option 1 was listed as pending the owner while question 1 no
longer offers it (moved to "Ruled out"); the board flags section's count
had no source under `?ws=` (the section now shows only on the unfiltered
board); and some lines were not rewrapped.

Round 7 on 632fb78 (the lead's reviewer, checking its round-4 findings):
all eight answered; three text findings. Option 3 was described as adding
no parameter though its paging task adds a cursor to `search_tasks`; the
journal's round count and two citations were wrong; owner questions 2 to 4
gave no N values and left out costs. All answered in d89d0f2.

Round 8 on d89d0f2 (the same reviewer): all three answered; the fix left
option 3's own description, the hard-to-reverse list and this entry still
saying no parameter, and the two-call interim's limit named only open
tasks. All answered in b704a86.

## Left to do

- Owner decisions on the option, the overview badge, a cadence for
  answering flags, and expiry (design section, "Questions for the owner").
- File the implementation tasks listed under "Recommendation", including
  the paging task for `maintain`'s read.
