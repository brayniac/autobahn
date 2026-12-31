---
status: shipped
opened: 2026-12-30
updated: 2026-12-30
task: AB-4045
branch: task/ab-4045
prs: []
---
# The project pipeline view on /p/{KEY}

## Goal

Task 3 of `docs/pipeline.md` section 9 (design AB-3996, journal
`2026-12-29-task-stage-pipeline.md`; the derivation it reads is AB-4044,
`2026-12-29-stage-derivation-read.md`): `/p/{KEY}` shows its open tasks by
derived stage, in SDLC order, with the Waiting band above the strip, as the
default view (the owner's answer AB-3996#q2, 2026-12-29). The board stays
one click away. Built in the layout rules of `docs/web-ui-redesign.md`
(L2, L4, L5).

## Done

- `crates/autobahn-server/src/web/mod.rs`: `?view=pipeline|board`
  (`ProjectView`), `?stage=`, and `pipeline_section`, which reads every
  open task of the project (or of the `?ws=` workstream) with
  `search_tasks_page`, 500 a page, so the counts are not capped; adds the
  closed tasks with an open owner question (from `open_questions`, the
  inbox's query); and groups them into the strip (inbox, backlog,
  research, ready, development, measuring, review, merge) and the Waiting
  band ("Needs you", then "Blocked"). Each stage shows 20 rows
  (`BOARD_CARDS`) by priority, then newest change, with "+N more" to
  `?stage=`, which lists up to 500 (`BOARD_STATE_CARDS`) and says when it
  stops there. `done` is a count of tasks done in the page's `?days=`
  period by their last change (`Service::done_since`,
  `crates/autobahn-server/src/service/tasks.rs`).
- `crates/autobahn-server/src/web/app.rs`: `Pipeline`, `StageColumn`,
  `StageRow`, `QuestionLink`, and `view`, `pipeline_href`, `board_href`,
  `view_note` and `pipeline` on `ProjectData`; `web/src/lib/types/api.ts`
  regenerated.
- `web/src/pages/Project.svelte`: the view switch, the Waiting band (the
  "Needs you" group in the needs-you badge colours, `web/src/app.css`),
  the strip (the board's grid, one-line rows: ref, title, detail), the
  done count as text; the board as before under `?view=board`. A board
  card's workstream tag links to `?view=board&ws=` (`boardWsHref`,
  `web/src/lib/data.ts`).
- `crates/autobahn-server/src/service/stage.rs`: `question_detail`, the
  needs-you detail of a question, shared with the band's rows for a
  question on a task in another stage.
- `docs/pipeline.md` section 4 corrected (what the band lists, the links
  that open the board, the row and the done count) and the two leftovers
  of the AB-4044 review (section 2 "Four refinements", section 3's broken
  line).
- Leftovers of the reviews of AB-4044 and AB-3986: the `needs_owner`
  comments on `Task` (`model.rs`) and `TaskBrief` (`brief.rs`) say the task
  is flagged for the owner; `examples/seed_ui_fixture.rs` no longer names
  the unstructured list; `tests/stage.rs` gains
  `a_state_change_by_update_task_ends_the_job_stretch`,
  `an_edit_without_a_state_change_does_not_end_the_job_stretch` (the
  `task_updated` arm of `newest_job_claims`) and
  `a_needs_owner_label_on_an_accepted_task_keeps_merge`. Mutation-checked
  on `newest_job_claims`: with the `task_updated` arm ignoring every edit
  (`"task_updated" => {}`) the first fails, and with every edit ending the
  stretch (`"task_updated" if false => {}`) the second fails
  (`cargo test -p autobahn-server --test stage job_stretch`, one failure
  each).
- Tests: `crates/autobahn-server/tests/web_pipeline.rs` (router: the
  default view, the board unchanged under `?view=board`, measuring with the
  experiment id, merge with the branch, `?state=` and `?proposed=` opening
  the board, unknown `?view=` and `?stage=`, caps and `?ws=`, the Waiting
  band without a label-only task); `tests/web.rs`'s board tests read
  `?view=board`; `web/test/project.test.ts` covers the strip, the band
  and the switch.
- After the T2 review of ef898eb (2026-12-30):
  - `docs/pipeline.md` sections 2, 5 and 9 say the band lists the tasks
    with an open question and only counts the label-only ones, and
    section 4 says the project page does not yet leave `body` and
    `acceptance` out of its read. `docs/design.md`'s route table and
    `README.md` describe the pipeline view; the `period_links` comment in
    `web/app.rs` says which filters a period link keeps.
  - `tests/web_pipeline.rs` gains
    `the_waiting_band_lists_only_this_projects_questions` (another
    project, and one hidden with `--ui-exclude-project`, each with open
    and closed tasks with questions), `done_counts_the_tasks_done_in_the_period`
    (one task done 40 days ago, read with `?days=30` and `?days=90`),
    `more_than_500_tasks_in_a_stage_are_all_counted` (505 ready tasks),
    and assertions in the existing tests for the sort (a P0 task created
    last is the first row), the oldest question (a second question on two
    tasks), `?ws=` on a closed task (`?ws=login` and `?ws=-`), and
    `needs_conversion` under `?stage=`. Mutation results are in "How to
    verify".
  - The strip has its own grid, `minmax(120px, 1fr)` with a narrower gap
    (`web/src/app.css`), so its eight stages sit on one row from a window
    of about 1,040 px; below 760 px it falls back to the board's 180 px.
    The band's class is `waiting-band`, so it no longer shares `.waiting`
    with the inbox's to-do list.
  - The workstream legend links to `?view=board&ws=` under the board and
    to `?ws=` (the pipeline) otherwise; a pipeline row draws its
    workstream tag (not a link, as the row's ref is the link); a to-do's
    link says "Done or decline", from `QuestionLink.kind`.
  - `examples/seed_ui_fixture.rs` writes UUID-shaped experiment ids, so
    its parked tasks show under Measuring.

## Decisions (and why)

- **The Waiting band lists open questions and `needs-you`, not
  `needs_owner`.** `docs/pipeline.md` had it list every task with
  `needs_owner`, which includes a task whose only signal is the
  `needs-owner` label. By AB-3986 (PR #327) such a task is the lead's to
  convert, so the band shows it only as the inbox's count ("needs
  conversion", the same rule as `unconverted_owner_tasks`,
  `service/questions.rs`), and the task stays on the strip in its own
  stage. The document now says so.
- **"Needs you" is one list, and `?stage=needs-you` lists the same.** It
  holds the `needs-you` stage and every task with an open question in
  another stage, closed ones included, so its count links to exactly what
  it counts (rule L4). A row of another stage shows that stage as a tag
  and the question's line as its detail, with a link to its inbox card.
- **`?state=` or `?proposed=` without `?view=` opens the board.** The
  overview (PR #323) links counts to `/p/{KEY}?state=...` and
  `/p/{KEY}?proposed=true`, the inbox links research flags to
  `?proposed=true`, and the board's own "+N more" links carry `state=`;
  all keep working with no change at their source. The board's links
  that would carry neither (its filter-clear links, period links, card
  workstream tags) add `view=board`. The "Workstream: X ✕" link clears
  `?ws=` in the view shown: on the pipeline it keeps a known `?stage=`
  (`/p/WEB?ws=login&stage=ready` clears to `/p/WEB?stage=ready`), on the
  board a known `?state=` and `?proposed=`. An explicit `?view=` wins, and
  a parameter the shown view does not read gets a note (rule L7).
- **Only the shown view is read.** The pipeline view does not load the
  board's columns, nor the board the pipeline, so neither page costs the
  other's queries.
- **Every open task is read for the counts.** Section 4 asks for counts
  with no 500-row limit. The read pages through `search_tasks_page`, which
  also fills the stages; it loads `body` and `acceptance`, which section 4
  wanted left out. Reopen if the page is measurably slow on a large
  project: a body-less select in the service is the fix.
- **`?stage=done` and `?stage=canceled` get the unknown-stage note.** The
  pipeline lists open tasks; `done` is a count with no list (L4), and
  `canceled` is not shown, as the board treats `?state=done`.

- **The strip stays columns, narrower, not full-width stage rows.** With
  full-width rows (as the band's groups), Merge would sit below up to 140
  rows of the seven stages before it; columns put all eight stages on one
  row, directly under the Waiting band. In a window 900 px high that row
  starts below the first screen, under the header, the Lead and Clients
  sections and the band; shortening those is the redesign's job. Reopen
  with the redesign's W7.

## Ruled out

- **Listing every `needs_owner` task in the band**, as the document first
  said: the label-only tasks are lead hygiene (AB-3986). Reopen if the
  owner asks to see them.
- **Making `?state=` filter the pipeline too** (by mapping states to
  stages): stages and states are not one-to-one (`blocked` splits into
  three stages), so a state filter on the pipeline would not list what the
  overview's count counts. The board answers those links.

## Left to do

- The fleet-wide `/pipeline` page (task 4 of `docs/pipeline.md` section
  9).
- The redesign's W7 (`docs/web-ui-redesign.md` section 4.2 items 1-5)
  reworks the board's filter row and the workstream legend's links around
  this view.

## How to verify

```sh
cargo test --locked -p autobahn-server --test web_pipeline --test web --test stage
bash scripts/ci-web.sh
.autobahn/pre-handoff
```

Mutations of the review of ef898eb, each run against
`cargo test --locked -p autobahn-server --test web_pipeline` (one test
fails for each):

| Mutation | Failing test |
|---|---|
| (a) no `project != scope.key` filter on questions | `the_waiting_band_lists_only_this_projects_questions` |
| (b) `done_since` returns 0 | `done_counts_the_tasks_done_in_the_period` |
| (c) `done_since` ignores the period | `done_counts_the_tasks_done_in_the_period` |
| (d) only the first 500-task page is read | `more_than_500_tasks_in_a_stage_are_all_counted` |
| (e) a closed task with a question ignores `?ws=` | `the_waiting_band_lists_questions_and_needs_you_but_not_a_label_alone` |
| (f) the newest question instead of the oldest | `the_waiting_band_lists_questions_and_needs_you_but_not_a_label_alone` |
| (g) no sort | `a_stage_shows_twenty_rows_and_links_to_the_rest` |
| (h) no note above 500 rows under `?stage=` | `more_than_500_tasks_in_a_stage_are_all_counted` |
| (i) `needs_conversion` kept under `?stage=` | `the_waiting_band_lists_questions_and_needs_you_but_not_a_label_alone` |

The strip, seen with `examples/seed_ui_fixture.rs` in headless Chromium:
at 1280 and 1440 px all eight stages sit on one row, directly under the
Waiting band; at 500 px they stack two to a row, as the board's columns
do, and long words in the band and the strip wrap
(`overflow-wrap: anywhere`).
