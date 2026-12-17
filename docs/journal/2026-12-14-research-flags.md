---
status: open
opened: 2026-12-14
updated: 2026-12-17
task: AB-523
branch: task/ab-523
prs: []
---

# Where research-flag tasks live

## Goal

A research tool (`crates/researcher` since AB-553; in a separate private
repository when this was written) files arXiv papers it flags as tasks
labelled `research-flag`. Its first run on 2026-12-14 filed about 1,190 across 14 projects in `ready`, and they crowded the brief, the
board and the activity views. This entry records the design for where flags
wait and how they are answered. The owner's first decision that day, that
new flags go to `backlog` (a research-tool change not yet made; it still
creates flags with `"state": "ready"`, `create_task` call in its
`src/post.rs`), is superseded by the later decision to make the tool's actor
held, so its flags arrive proposed.

## Current result

The design is revised for the owner's decisions of
2026-12-14, through three self-review rounds (9 to 11 below) and the lead's
review of 4b46b54 (round 12, fix first, answered in 806c946), and a fresh
review of b22b304 (round 13, fix first, answered in f3f8e3e); round 14 on
f65ef68 and round 15 on e8c04df are ready for the owner, their nits
answered in c1cbeaf and c02a36a. The lead's review of 7da71d4 found
nothing blocking (one journal nit, fixed in 6b3c35b). The owner answered the
three remaining questions on 2026-12-14 with the recommended options
("Decisions"). Outcome open: the implementation tasks are to be filed.

The first draft, reviewed in eight rounds, weighed seven options and
recommended option 3, a label-based exclusion from the brief, the board and
the overview. The owner chose an untriaged inbox instead, built on proposed
tasks (`docs/design.md`, "Research flags", "Owner decisions"). The revised
design:

- treats every open proposed task as the inbox: out of `project_brief`'s
  `open_tasks`, `counts` and open-task counts, the board's backlog column,
  the overview's backlog column and the activity views, and into a brief
  `inbox` field, a board Inbox column and an overview `research_flags`
  column; `search_tasks` gains an additive `proposed` filter;
- leaves flags (proposed tasks labelled `research-flag` and created by an
  actor whose per-actor `files_flags` setting is on) out of `attention`
  and so out of the "Needs you" badge, and shows them on the Inbox page as
  counts per project; activity views hide events of every proposed task,
  declined ones included;
- answers a flag in two calls with no server change: a `log_progress` note,
  then `accept_task` or a decline through `update_task`; the note comes
  first because the research tool reads an answer within the hour and
  `log_progress` does not move `updated_at`;
- treats an answer as final once the research tool reads it: `run_feedback`
  reads only tasks with no `feedback` row (its `src/post.rs`), so a later
  reversal stays in autobahn only;
- lists the research tool's changes: its actor made held by the owner with
  `actor-intake` after the server release; its feedback reading taking an
  accept as relevant and a decline as not relevant, shipped before any lead
  declines, because the current reading records a canceled task as no answer
  and never reads it again (`run_feedback` in its `src/post.rs`); its flag
  body; and its now unnecessary change to file in `backlog`;
- proposes a one-off admin subcommand to mark the open existing flags
  proposed;
- gives the cadence as a `lead-resume` step first, and a sweep only after
  an experiment measures a local model's agreement with leads on 150
  flags against a lead-lead control. A sweep is a client change: the
  `maintain` sweep runs only on a non-empty GitHub diff and admits only a
  `claude-code` worker (`crates/autobahn-client/src/maintain/mod.rs`), and
  a dispatched worker cannot accept (`record_attempt` clears `can_accept`,
  `crates/autobahn-server/src/service/training.rs`). The flag pass is a
  client command, on its own timer, that calls the inference gateway with
  no tools, because `triage_worker_problems` cannot check a
  non-`claude-code` worker's tool allowlist.

Measured on the production server on 2026-12-14, with read-only calls; the
figures are not in the tree:

- AB: 523 tasks (the sum of `counts`), 319 of them flags (300 open in
  backlog, 19 done), from `project_brief` for AB with `detail: "full"` and
  `search_tasks` for AB with `label: "research-flag"`, `open_only: false`
  and `limit: 500`.
- AB's `project_brief` `open_tasks` (limit 100) held 80 flags and 9 of the
  16 backlog tasks that are not flags; `counts.backlog` read 316. A second
  call later the same day again held 80 flags; by then 9 of AB's 16 ready
  tasks were new flags (AB-524 to AB-532).
- `attention` over every project returned no item of kind `proposed`
  (revision, 2026-12-14), so no proposed task is waiting today.
- `autobahn-client maintain` read every task in one call with `limit: 500`
  (`TASK_LIMIT` in `crates/autobahn-client/src/maintain/mod.rs` then), so 23
  of AB's done or canceled tasks were not read. The owner's choice did not
  change that; AB-549 has since paged the read (end of
  this section).

Read from code, not observed: a held actor's priority change does not
re-propose a task (only title, body, acceptance and labels do, `update_task`
in `crates/autobahn-server/src/service/tasks.rs`), so the research tool's
priority raise keeps working once its actor is held; a declined task keeps
`proposed = 1` in `canceled`; `complete_task`, `claim_task` and
`release_task` refuse a proposed task.

Implementation task 8 (paging `search_tasks` and `maintain`'s all-tasks
read) is done in AB-549: `Service::search_tasks_page` in
`crates/autobahn-server/src/service/tasks.rs` and `Live::read_tasks` in
`crates/autobahn-client/src/maintain/mod.rs`. Implementation tasks 1
(AB-545) and 2 (AB-546) are also done below; tasks 3 to 7 and 9 remain.

## Decisions

Owner, 2026-12-14:

- Proposed tasks are the inbox for research flags; the research tool's
  actor becomes held. Accept means relevant and the flag becomes backlog
  work; decline means not relevant, recorded as `canceled` plus
  `not-relevant`.
- Open flags have no badge effect, including "Needs you"; the overview
  gets a count column.
- Existing flags are marked proposed by a one-off `propose-tasks` admin
  run after the research tool's actor is held (owner question 1).
- A sweep is trusted at 85% agreement with the leads, no more than 10
  points below the lead-lead control, and no more than 3 of the first 30
  lead accepts declined (owner question 2).
- A trusted sweep judges; leads apply or override (owner question 3).
- Cadence: a `maintain` sweep if a local worker's judgements can be
  trusted, otherwise a `lead-resume` step when the lead is out of other
  work.
- No expiry.
- No new task state and no separate declined state.

Decided in the design, with reopen conditions there:

- The inbox treatment applies to every proposed task, because none can be
  claimed or dispatched; only the badge and `attention` treat flags
  differently. Other proposed tasks keep setting "Needs you". Reopen when
  another held actor files more than a few tasks a day.
- Flags are identified by label and creating actor, not label alone,
  because a held actor can relabel any proposed task it can see without
  re-proposing it (`update_task` has no creator check).
- An answer is final once the research tool reads it; a re-read of
  corrected answers is not chosen (cost: a paged `search_tasks` per
  project per hour, which needs task 8, then a `get_task` per changed
  flag). Reopen if wrong answers are reported in the tool's records.
- The flag pass gives the model no tools, so the one-MCP-server
  restriction is not needed; a dispatched pi worker is not used. It is its
  own client command, not a step of `maintain`'s `sweep()`, which returns
  early on GitHub and sweep-task state.
- The measurement's per-flag files stay out of this public repository.
- The measurement is an ordinary task, not `experiment` (that label
  dispatches the SystemsLab prompt, `crates/autobahn-client/src/experiment.rs`),
  marks its sample with an `agreement-sample` label the lead step lists
  first, and gives the model the flag's priority because the lead sees it.
- Answer in two calls with no new tool surface; `labels` and `note` on
  `accept_task` and a `decline_task` tool are not chosen (Ruled out).
- The lead step answers strong flags first and newest first within a
  priority; old weak flags may wait indefinitely.
- `counts` and the open-task counts leave out open proposed tasks (the
  earlier draft kept flags in `counts`; that decision is withdrawn with
  option 3).
- The paging cursor (AB-549) is a task id, not a position in `search_tasks`'
  order, because state, priority and `updated_at` move tasks between pages;
  `docs/design.md` "Paging `search_tasks`" states what a paged read
  guarantees. `GET /api/tasks` got no cursor: it returns a bare array. Reopen
  if a REST caller needs more than 500 tasks.

## Ruled out

- Option 3, the earlier recommendation: the brief, board and overview leave
  waiting flags out by label, with `search_tasks` unchanged. Not chosen by
  the owner, who chose the proposed-task inbox autobahn already has over a
  second exclusion keyed on a label. Its brief count, activity filter,
  overview column and board section carry over, keyed on the proposed
  marker. Reopen if proposed tasks stop being a fit for flags (for example
  if flags must be claimable before triage).
- Option 2 (`search_tasks` excluding flags by default with
  `include_flags`), option 4 (ordering flags last) and option 5 (a count
  only): the same label-based approach, not chosen for the same reason and
  with the same reopen condition.
- Options 6 and 7, flags in a separate project per project or one shared
  project: not chosen; the owner kept flags in the project they ask about.
  Reopen if flags must be visible to people who cannot see the work
  project.
- A one-write answer (`labels` and `note` on `accept_task`, a new
  `decline_task`): saves one call per flag and adds an `updated_at` check
  to declines, at the cost of public tool surface. Reopen if call counts
  limit how many flags leads answer, or a decline of changed text gives a
  wrong answer.
- A new state (option 1): ruled out by the owner on 2026-12-14, as is a
  separate declined state. The design had also found it needs every change
  option 3 makes plus a migration that rebuilds `tasks` (its state has a
  `CHECK` constraint, `crates/autobahn-server/migrations/0001_init.sql`).
  Same reasons as `2026-12-08-experiment-tasks.md`.
- A typed column instead of the label: needs a migration and a research-tool
  change, and cannot be cleared by a lead who turns a flag into work. Reopen
  if labels gain per-actor write rules and flags must not be cleared.
- Leaving existing flags as ordinary tasks, answered the old way: not
  chosen by the owner (question 1), because leads would follow two
  procedures and the views stay crowded until every old flag is answered.
  Reopen if `propose-tasks` cannot be run.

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

Round 9 on 53fda2c, the revision (fresh agent, 2026-12-14, fix first): the
`maintain` sweep cannot run a local model or run with an empty GitHub diff,
and its skill ships in the client; a dispatched triage actor loses
`can_accept` at its first recorded attempt; applying a sweep's verdict
without reading the flag bypasses the intake gate; the activity filter
showed declined flags' events; keying flags on the label alone let a held
actor hide its own proposed task from "Needs you"; `propose-tasks` re-run
would re-propose accepted flags; the agreement plan was biased to strong
flags, had a bar inside its noise and no blinding; the lead step starves old
weak flags; a cheaper two-call answer with no new tool was not weighed; the
research tool can post to more than one server; workstream counts were
left out; the admin command is `autobahn-admin`; and wording. All answered
in d184cae. Its suggestion to move the options to the
journal is not taken: the task asks to keep the comparison in the design as
background.

Round 10 on d184cae (the same agent checking its findings): all 13
answered; the suggestion to move the options is accepted as disputed. New
findings: `[research] flag_actors` named a configuration file the server
does not have (now a per-actor `files_flags` setting set by
`autobahn-admin actor-flags`, as `can_claim` is); the experiment's sample
could not come from the lead step's usual list, and its size was
open-ended while question 2 quoted a fixed cost (now the lead answers the
drawn refs, in draws of 50 up to 300); a wrong "below"; the caller and
mixed-version paragraphs still described the old activity filter; a
re-proposed accepted task's history leaves the activity views (stated and
accepted); a decline's label list is read-then-write (stated); wrapping.
All answered in a92879d.

Rounds 9 to 11 were reviews by agents of this task's worker sessions, not
the lead's.

Round 11 on 627837f (the same agent): all eight round-10 fixes hold;
verdict ready for the owner. Nits answered in the next commit: the claim
that the judging sweep runs before the lead's read was not enforced (now
stated as an accepted race) and journal wrapping. Option 3's long line is
older than this revision and left as is.

Round 12 on 4b46b54 (the lead's fresh review, 2026-12-14, fix first; every
server-side claim held): "the later event decides" was wrong, since the
research tool reads an answer once; the precedence of a re-proposing label
edit against an accept was unstated; question 3 lacked the anchoring cost
of "judges" and the feedback-source cost of "answers"; the one-MCP-server
restriction cannot be checked on a pi worker; the measurement used the
`experiment` label, named no runner, no way for other leads to find the
sample, no duration, and hid that the lead sees the priority; the note came
after the answer, so a read could miss it; the audit cannot correct a wrong
answer; a held actor can relabel any proposed task, not only its own;
`status_badge` needs the flag count for the Quiet reason; and turning
`files_flags` off is hard to reverse. All answered in 806c946.

Round 13 on b22b304 (fresh agent, 2026-12-14, fix first; every claim about
today's code held): the measurement and audit copies would have put other
projects' keys and summaries in this public repository (now under the job's
or client's state directory); a flag pass inside `maintain`'s `sweep()`
would wait on GitHub, because `sweep()` returns early while a sweep task
runs and fails on a project with no readable repository (now its own
client command and timer); and shipping the new flag body before the actor
is held would let a lead cancel a trusted flag, which records no decline
(the body now ships after task 4). Nits: the sample label's `updated_at`
effect, a changed verdict's note, the draw rule, recall samples, the
`files_flags` turn-off order, the re-read cost, terminology and wording.
All answered in f3f8e3e.

Round 14 on f65ef68 (the round-13 agent checking its findings): all
fifteen fixes hold; verdict ready for the owner. Nits answered in c1cbeaf:
the measurement's files move to the client's state directory, since a job
directory does not outlive steps 2 and 3; the sample label is written per
draw; the re-read cost needs paging (task 8) and a `get_task` per changed
flag; task 6 ships only once task 1 is on every server its leads read, and
the step answers only flags `get_task` shows proposed; the design says it
builds the owner's "`maintain` sweep" as its own command; the "judges"
wording; line wrapping.

Round 15 on e8c04df (the same agent): all six fixes hold; verdict ready for
the owner. One nit, answered in c02a36a: the `proposed: true` check
was only in the upgrade order, not in the lead step or task 6.

## Implementation task 1 (AB-545, branch task/ab-545)

The server and web UI changes of the design's "Server and web UI", built
as written. Where the code settled a detail, `docs/design.md` "Server and
web UI" now lists it.

- `files_flags`: migration `0019_files_flags.sql`,
  `Service::set_actor_files_flags`, `autobahn-admin actor-flags`
  (`crates/autobahn-server/src/main.rs`). Not on `Actor` or `whoami`: no
  check reads it from the caller, only from a task's creator in SQL
  (`OPEN_FLAG` in `service/mod.rs`).
- `proposed` on `TaskFilter`, `search_tasks` and `GET /api/tasks`.
- `project_brief`: `counts` and `inbox` (`Inbox` in `model.rs`, also in
  `ProjectBriefShort`); `open_tasks` read with `proposed: false`;
  `PROJECT_SELECT` and `WORKSTREAM_SELECT` count `proposed = 0` only;
  `workstream_state_counts` leaves out `OPEN_PROPOSED`.
- `recent_activity` gains `hide_proposed`, true for the brief only;
  `activity_data` drops events whose task ref is in
  `proposed_task_refs`, before `ACTIVITY_LIMIT`.
- `attention` kind `proposed` adds `AND NOT OPEN_FLAG`; `status_badge`
  takes the open-flag count for the Quiet reason only.
- Board Inbox column and `?proposed=`, overview `research_flags`, Inbox
  page `flags` (`open_flags_by_project`); `web/app.rs`, regenerated
  `web/src/lib/types/api.ts`, the three Svelte pages and `web-dist`.

Decided in the build:

- `?proposed=true` shows the Inbox column alone and `?proposed=false`
  hides it; an unknown value empties the board with a note, as an
  unknown `?state=` does. The column is left out under `?ws=` or
  `?state=`, as the design says, so `?proposed=true&state=ready` is an
  empty board. Reopen if a lead needs the inbox filtered by workstream.
- The Quiet reason names flags only when the project has no other open
  task, as the design states; a project with backlog work and flags keeps
  "N in backlog, nothing started".

Tests: `crates/autobahn-server/tests/research_flags.rs` (10 tests,
including the acceptance criterion and the research tool's two
`search_tasks` calls), `actor_flags_through_the_binary` in `tests/cli.rs`,
and the web tests in `web/test/`. Existing tests in `tests/intake.rs` and
`tests/web.rs` were changed where they read a proposed task in the brief,
the backlog column or the activity feed. Mutation check: removing the
`attention` exclusion and the brief's event filter together fails three
of the nine tests (one run, both mutations at once).

Measured once, debug build, in-memory SQLite: `project_brief` with 3,000
hidden flag events and 25 work tasks took 16 ms. Not measured on the
production database.

Review of ed2a9a9 (a fresh `/cs:review`): 12 mutations, each killed; no
code finding blocked. It measured `recent_activity` at 23,000 events, 3
runs each on a debug build with an in-memory database: 28-36 ms with the
filter, 29-31 ms without (now in `docs/design.md`). Answered after it:

- Migration number: AB-535 (#156) took 0018, so `files_flags` is
  `0019_files_flags.sql`, after a rebase onto main with #156 (657edf8).
- A held actor's edit could keep a task out of `attention`: a triage
  worker (held, no `files_flags`) that rewrote an open flag, or edited an
  accepted one (which re-proposes it), left a task that still matched
  `OPEN_FLAG`. `OPEN_FLAG` now also requires no `task_updated` event by
  an actor other than the creator that set the title, body or acceptance
  or changed the labels (657edf8). Test
  `a_flag_edited_by_another_actor_returns_to_attention`; it fails with the
  event condition made false, and with the creator exception removed
  (one run each).
- `OPEN_FLAG` is built from `RESEARCH_FLAG_LABEL`'s literal with
  `concat!`, so the label is written once (657edf8).
- The board's clear-`?ws=` and clear-`?state=` links and a column's "+N
  more" keep a known `?proposed=` (4592f13).
- `docs/design.md`: the intake gate no longer calls the paper finder held,
  and the activity filter's cost is the measurement above (e65b55b).

Review of 64e083e (a fresh `/cs:review`): no code defect found; attempt
01a27764 was recorded as rejected for doc and test gaps. Answered in the
commit that adds this paragraph:

- Eight definitions of a flag (README, CHANGELOG, `actor-flags --help`,
  the `attention` tool description, `Inbox.flags`, two service doc
  comments, the test file header) left out the edit rule. All state it now.
- Nothing tested that accept and decline are not text edits. Added
  `an_accepted_flag_its_creator_edits_is_still_a_flag` and
  `a_declined_and_reopened_flag_its_creator_edits_is_still_a_flag`. Counting
  `task_accepted` events in `OPEN_FLAG` fails both; counting state changes
  fails the second (one run each).
- A work column's "+N more" link keeping `?proposed=false` was untested.
  `the_board_shows_the_inbox_apart` asserts it, and fails when the link is
  built without the filter (one run).

## Interim backlog state for `match post` (AB-580, branch task/ab-580)

Until the research tool's actor is held for the inbox switch-over, `match post`
now passes `"state": "backlog"` instead of `"state": "ready"` to `create_task`
(`crates/researcher/src/post.rs`), and the feedback design
(`crates/researcher/docs/design-feedback.md`, "Task shape"), README
(`crates/researcher/README.md`) and CLI help text (`crates/researcher/src/main.rs`)
state `backlog`. Existing flags are unchanged.

Verified in code and tests:

- `answer` and `run_feedback` (`crates/researcher/src/post.rs`) treat every
  state other than `done` and `canceled` as open, so ordinary and proposed
  `backlog` flags count as open (`a_backlog_flag_is_counted_as_open` and
  `answers_are_read_back` in `crates/researcher/tests/contract.rs`, and
  `an_open_task_has_no_answer` in `crates/researcher/src/post.rs`).
- `find` (`crates/researcher/src/post.rs`) calls `search_tasks` with
  `open_only: false` and no state filter, and does not inspect `state`;
  `a_lost_task_is_found_again` (`crates/researcher/tests/contract.rs`) recovers
  both a `done` task and a `backlog` task.
- Mutation checks: restoring `"state": "ready"` fails
  `a_flag_becomes_a_task`, `a_backlog_flag_is_counted_as_open`,
  `a_lost_task_is_found_again`, `answers_are_read_back`, and
  `each_flag_becomes_one_task_in_its_profiles_project`; treating `backlog` as
  closed in `answer` fails `an_open_task_has_no_answer`,
  `a_backlog_flag_is_counted_as_open`, `answers_are_read_back`, and
  `a_held_actors_flag_is_proposed`; adding `"states": ["ready"]` to `find`
  fails `a_lost_task_is_found_again`.

## Implementation task 2 (AB-546, branch task/ab-546)

Implemented `autobahn-admin propose-tasks --label <LABEL> [--project <KEY>] [--dry-run]`
per `docs/design.md` "Research flags" -> "Existing flags":

- `Service::propose_tasks` (`crates/autobahn-server/src/service/tasks.rs`),
  with report types `ProposeTasksReport`, `ProposeProjectReport`, and
  `SkippedLeasedTask` re-exported from `service/mod.rs`.
- `Cmd::ProposeTasks` and `format_propose_tasks` in
  `crates/autobahn-server/src/main.rs` (and listed in
  `crates/autobahn-server/debian/autobahn-admin`).
- Selection matches tasks carrying the normalized `--label`, created by an
  actor with `files_flags = 1`, in `backlog` or `ready`, with `proposed = 0`,
  no `task_accepted` event, and neither `relevant` nor `not-relevant`.
  Matching tasks with a live lease (`lease_actor_id IS NOT NULL` and
  `lease_expires_at > now`) are skipped and reported; expired leases
  (`lease_expires_at <= now`) are not treated as live and are cleared along
  with `after_lease_cleared`.
- Updates set `proposed = 1`, `state = 'backlog'`, advance `updated_at` via
  the shared `next_proposed_updated_at` helper used by `update_task` (moving
  into at least the next whole second), and record a `task_updated` event
  with `actor_id = NULL` (matching other CLI admin events) and
  `reproposed: true` (plus `state: {from, to}` when moving from `ready`).
  `tasks_fts` is unchanged because title, body and acceptance do not change.
- Runs one `BEGIN IMMEDIATE` write transaction per project (skipping dead
  `merged_into IS NOT NULL` shells when `--project` is omitted). When
  `--project` is provided, resolves current keys and `project_key_aliases`
  via `push_key_match` and refuses `<KEY>_MERGED` shells via `refuse_merged`.
  `--dry-run` runs the same selection query over read connections without
  starting a write transaction or modifying the database.
- Tests: 8 service tests in `crates/autobahn-server/tests/propose_tasks.rs`
  (covering every selection predicate, timestamp/event payload and inbox
  visibility, live vs expired lease boundary, `--dry-run`, idempotency with
  later `accept_task`, `--project` filtering and alias resolution, and a
  trigger-injected mid-project failure verifying strictly one transaction per
  project) plus `propose_tasks_through_the_binary` in
  `crates/autobahn-server/tests/cli.rs`.
- Mutation checks: 18 targeted mutations (label filter, `files_flags = 1`,
  state filter, `proposed = 0`, `task_accepted` exclusion, `relevant` and
  `not-relevant` exclusions, live-lease skip, `>= now` boundary, ignoring
  expiry, `updated_at` next-second bump, `reproposed: true`, `state = 'backlog'`,
  `dry_run` write guard, project alias resolution, one global tx across
  projects, per-task tx commit, and CLI `--dry-run` forwarding) — all 18
  failed the tests and restored cleanly.

## Left to do

- Implementation tasks 3 to 7 and 9 in the design's order: the research
  tool's remaining changes, the admin steps, the skills, the measurement,
  and the flag pass. (Tasks 1, 2 and 8 are done: AB-545, AB-546, AB-549.)
