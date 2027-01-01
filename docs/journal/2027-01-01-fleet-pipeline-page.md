---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-4046
branch: task/ab-4046
prs: []
---
# The fleet-wide /pipeline page

## Goal

Task 4 of `docs/pipeline.md` section 9 (design AB-3996, journal
`2026-12-29-task-stage-pipeline.md`; it follows the project pipeline of
AB-4045, `2026-12-30-project-pipeline-view.md`): a `/pipeline` page and
`/pipeline.json` with one row per project the UI shows, its stage counts,
and under it the tasks of the stages that need attention (needs-you,
measuring, review, merge, development). A count links to the project's
pipeline at `?stage=`. The counts come from one query across the shown
projects, without `body` and `acceptance` and without the 500-row limit.
Linked from the nav; hides what `/` hides (`--ui-exclude-project`).

## Done

- `crates/autobahn-server/src/service/tasks.rs`: `Service::pipeline_tasks`,
  one select over the given project ids of every open task and every closed
  one with an open owner question, with `body` and `acceptance` read as
  `''` (`TASK_SELECT_NO_TEXT`; both selects now come from one
  `task_select!` macro, so their columns cannot drift), stages filled by
  `fill_stages`. `Service::done_since_by_project`: the done counts of every
  project in one grouped query, with the conditions of `done_since`.
- `crates/autobahn-server/src/web/mod.rs`: routes `/pipeline` and
  `/pipeline.json` (`fleet_pipeline_data`). The project pipeline's grouping
  is split out of `pipeline_section` so both pages use it:
  `oldest_questions`, `needs_conversion`, `pipeline_tasks` (the sort),
  `in_stage` (the counting rule, "Needs you" with the question tasks) and
  `StageRows::column` (rows, cap and "+N more").
- `crates/autobahn-server/src/web/app.rs`: `FleetPipelineData`,
  `FleetStage`, `FleetPipelineRow`, `FleetStageCount`;
  `web/src/lib/types/api.ts` regenerated.
- `web/src/pages/Pipeline.svelte`, `web/src/pipeline.ts`,
  `web/pipeline.html`, the entry in `web/vite.config.ts`, styles in
  `web/src/app.css`; "Pipeline" after "Projects" in the nav of the Svelte
  pages (`web/src/lib/Layout.svelte`) and the askama ones
  (`templates/web/base.html`). `web-dist/` rebuilt.
- Tests in `crates/autobahn-server/tests/web_pipeline.rs`:
  `the_fleet_pipeline_counts_match_the_project_pipelines` (every count,
  `done` and `needs_conversion` of two projects equal `/p/KEY`'s, with a
  parked experiment, an accepted attempt, a question on an open and on a
  canceled task, a label-only task, a blocked-on-person and a blocked task,
  and 22 tasks in review for the cap), `the_fleet_pipeline_leaves_out_hidden_projects`
  and `the_fleet_pipeline_reads_days_leniently_and_is_in_the_nav`;
  `web/test/pipeline.test.ts`. `tests/web.rs` adds `/pipeline` to
  `PAGES` (Host check, CSP, no writes, theme link) and `/pipeline` and
  `/pipeline.json` to `an_exclusion_survives_a_project_rename`. Two view
  switch tests of `web/test/project.test.ts` read `<main>`, since the nav
  now has a "Pipeline" link too.
- `docs/pipeline.md` section 4, the route tables of `docs/design.md` and
  `README.md`.

## Decisions (and why)

- **The columns are the Waiting band's two stages, then the strip's
  eight, then done.** Section 4 says "stage counts as the columns of the
  strip"; the band's stages are counted too, first, as on `/p/KEY`, because
  "Needs you" is what the owner acts on. `canceled` is not shown, as on
  the project page.
- **Counts follow `/p/KEY` exactly, with one shared rule.** The acceptance
  criterion is that they match. "Needs you" on `/p/KEY` counts the
  needs-you stage plus every task with an open question, closed ones
  included, so the fleet query reads closed tasks with an open question
  too, and both pages count through `in_stage`.
- **Every project `/` lists, active or not, in `/`'s order.** The page is
  "one row per project the UI shows"; a paused project's open tasks are
  still real. Inactive rows are dimmed and name their status.
- **An attention stage with no task is left out of a project's rows**, so
  a quiet project is one table row. Its zero still shows in the counts.
- **No workstream tags on the fleet rows.** They would cost a workstream
  read per project; the project page has them one click away.

## Ruled out

- **Calling `pipeline_section` per project.** It pages through
  `search_tasks_page` (with `body` and `acceptance`) and reads the open
  questions once per project: N projects, N times the reads, which the
  task asks to replace with one query. Reopen if the two pages' counts
  ever need logic `in_stage` cannot share; the project page can instead
  move onto `pipeline_tasks` (see "Left to do").

## Left to do

- `/p/KEY`'s pipeline still reads through `search_tasks_page` with
  `body` and `acceptance`. Moving it onto `pipeline_tasks` needs the
  `?ws=` filter there; not done here to keep this change to the new page.

## How to verify

Results on the branch (2027-01-01): `cargo test --locked -p autobahn-server`
passed, 957 tests in 44 binaries with 0 failed; `bash scripts/ci-web.sh`
passed after the `project.test.ts` fix, with 326 vitest tests and web-dist
matching the source. Mutation check: with the closed-task clause of
`pipeline_tasks` disabled (`OR 0 AND EXISTS ...`),
`the_fleet_pipeline_counts_match_the_project_pipelines` fails (WEB's
needs-you is 2 on `/pipeline` and 3 on `/p/WEB`).

```sh
cargo test --locked -p autobahn-server --test web_pipeline
cargo test --locked -p autobahn-server
bash scripts/ci-web.sh
.autobahn/pre-handoff
```
