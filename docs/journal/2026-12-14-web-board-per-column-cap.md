---
status: shipped
opened: 2026-12-14
updated: 2026-12-14
task: AB-522
branch: task/ab-522
prs: []
---

# The project board caps each column and links to the rest

## Goal

`/p/KEY` split one list of the project's open tasks between its five columns,
and that list stops at 100: `project_brief` asks `search_tasks` for
`open_only` with `limit: Some(100)`
(`crates/autobahn-server/src/service/projects.rs:427-435`), and `search_tasks`
returns them ordered by state first, then priority, then most recently updated
(`crates/autobahn-server/src/service/tasks.rs:972-976`). So on a project with
more open tasks than the list holds, the states that come last in that order got
no cards at all while an earlier column held scores of them, and the page said
only "N open tasks are not shown: the board lists the first 100 open tasks."
(the `missing` field, pinned by the removed test
`an_unfiltered_board_says_how_many_open_tasks_it_leaves_out` at e93dfd6). The
board is triage: a column with open tasks has to show them, and a reader has to
be able to reach the ones it cannot show. AB-522, a trial twin of AB-521 on the
same defect so the two attempts can be compared.

## What shipped

- `crates/autobahn-server/src/service/tasks.rs`: `Service::open_task_counts`
  (tasks.rs:989), one `GROUP BY state` query over the open tasks of one project
  with the same visibility rule as `search_tasks` and the workstream filter as
  an `EXISTS` subquery, so a task is counted once however the filter is given.
  `None` for every workstream, `Some("")` for the tasks with none,
  `Some(slug)` for one of them, which is `TaskFilter`'s rule.
- `crates/autobahn-server/src/web/mod.rs`: the board's cards come from one
  `search_tasks` call per column (`states: vec![st]`), capped at
  `BOARD_COLUMN_LIMIT` (20), or `BOARD_STATE_LIMIT` (500) when `?state=` has
  narrowed the page to that one column. Five calls on
  `INDEX tasks_state ON tasks (project_id, state)` (`migrations/0001_init.sql:73`),
  and the workstream filter is `INDEX tasks_workstream`. A column's `count` is
  every open task in that state: `project_brief`'s own per-state counts when the
  board is unfiltered, `open_task_counts` when `?ws=` narrows it. A column with
  more open tasks than cards gets `more`, an `app::MoreLink` to
  `/p/{KEY}?ws=…&state=…`. `?state=` takes the five board states and combines
  with `?ws=`; anything else, including `done` and `canceled`, gives an empty
  board with `state_note` saying so, the same shape as an unknown `?ws=`. A
  state with more than 500 open tasks gets a note with the number left out,
  because past `search_tasks`' ceiling there is nothing to link to. The usage
  period links carry both filters. `ProjectData.missing` is gone, and with it
  the "are not shown" line: no task is left off the page without a link or a
  count. `BOARD_STATES` carries `TaskState` rather than `&str` so the filter and
  the title come from one table.
- `crates/autobahn-server/src/web/app.rs`: `MoreLink { href, n }`,
  `BoardColumn.more`, `ProjectData.state_filter` and `state_note`; `missing`
  removed. `web/src/lib/types/api.ts` regenerated, checked by
  `ts_bindings_are_current`.
- `web/src/pages/Project.svelte`, `web/src/theme.css`: a `State: <column> ✕`
  heading beside the workstream one, the `?state=` note, and `+N more` as the
  last thing in a column that left tasks out. The truncation line is gone.
- `README.md` (`/p/KEY` row) and `docs/design.md` (the `/p/{KEY}` route row and
  the "Limits" paragraph of the web section) describe the cap, the link and the
  500 ceiling.

## Tests

`crates/autobahn-server/tests/web.rs` (70 tests, from 68 at e93dfd6), with new
helpers `column`, `column_cards` and `column_count`:

- `a_busy_column_leaves_the_other_columns_their_tasks`: 124 open tasks, and the
  backlog column still holds its three cards.
- `the_board_caps_each_column_and_links_to_the_rest`: 20 of 25 ready cards, all
  of them the P0 ones, and `{"href": "/p/WEB?state=ready", "n": 5}`; a column
  that fits has no link.
- `state_narrows_the_board_to_one_column`: `?state=ready` is one column with all
  25 cards, `state_filter` names it, and `?state=done`, `?state=canceled` and a
  value that names nothing give an empty board with the note.
- `state_and_workstream_filters_combine`: the two filters in either order in the
  query give the same board, and the period links carry both.
- `a_filtered_board_counts_its_own_tasks_and_links_past_its_cap` (rewritten from
  `…and_warns_past_the_limit`): 100 backlog tasks in one workstream show 20 with
  `+80 more`; `?ws=-`, the known-slug and unknown-slug cases are unchanged.

`web/test/project.test.ts` pins the `+N more` link and its href, that a column
which fits has none, the `State:` heading and its link back, and the note for a
state with no column.

## Failing before the change, and mutation checks

Restoring the old board on this tree (one `search_tasks` call with `open_only`
and `limit: Some(100)`, its result split between the columns by state) fails
four tests, and `a_busy_column_leaves_the_other_columns_their_tasks` is the one
that names the defect: it fails at
`assert!(board_has(&data, "someday-0"))`, a backlog task with no card because
120 ready tasks took the list. `the_board_caps_each_column_and_links_to_the_rest`
(25 cards where 20 belong), `a_filtered_board_counts_its_own_tasks_and_links_past_its_cap`
(99 cards) and `state_and_workstream_filters_combine` (no `?state=` link) fail
with it. Two more mutations:

- `MoreLink.n = count` rather than the tasks left out: 3 tests fail.
- a column's `count` = the cards it shows rather than the state's open tasks:
  4 tests fail.

## Ruled out

- One SQL statement with `row_number() OVER (PARTITION BY state …)` for all five
  columns at once. Fewer round trips, but it would carry a second copy of
  `search_tasks`' visibility, workstream and ordering rules; five calls on an
  index that already exists are cheaper to keep right than a second query that
  must be kept in step. Reopen if the board's query count ever shows on the page.
- Paging the board past 500, or a cursor. The board is triage and each column
  already links to its whole state; a paginated board needs URL state and page
  chrome no other page here has. Reopen on a project whose single state holds
  more than 500 open tasks, which the note tells the reader to narrow with
  `?ws=`.
- Keeping `missing` as the sum of the per-column leftovers. Once every column
  says what it left out and links to it, a total across columns says nothing a
  reader can act on.
- Filtering and capping in the browser from the same 100 tasks. The cap has to be
  where the query limit is; a client-side cap on a truncated list still hides
  whole columns.

## Verification

- `cargo test --locked --workspace --all-targets`: 1012 passed, 0 failed,
  7 ignored. An earlier run of the same command failed three `autobahn-client`
  `shared_state` FIFO tests at their 10 s bound under load; all 40 of that
  target's `shared_state` tests pass on their own, and nothing here touches
  `autobahn-client`.
- `cargo clippy --locked --workspace --all-targets -- -D warnings`: clean.
- `cargo fmt --all -- --check`: clean.
- `bash scripts/ci-web.sh`: eslint and prettier clean, `svelte-check` 0 errors
  0 warnings, vitest 141 passed, and the committed
  `crates/autobahn-server/web-dist/` matches a fresh build.

## Left to do

- A state with more than 500 open tasks cannot be listed in full; the page says
  how many are not shown and suggests adding `?ws=`. No test covers that branch,
  since it would need 501 tasks in one state.
- The link is pinned by the Svelte unit test only; there is no browser test of
  the board.
- `project_brief`'s own 100-task list is untouched: it is the MCP contract
  (`docs/design.md:190`), and the board no longer depends on it for cards.
