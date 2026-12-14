---
status: shipped
opened: 2026-12-14
updated: 2026-12-14
task: AB-521
branch: task/ab-521
prs: []
---

# Web UI: the board caps each column, not the project

## Goal

The board on `/p/KEY` showed an empty Backlog column in projects with more
than about 100 open tasks. Its cards were `project_brief`'s `open_tasks`: one
`search_tasks` call with a limit of 100, ordered by state with backlog after
ready. Measured on the production server on 2026-12-14 (ready / backlog open
tasks): 327/16, 332/10, 274/34 and 126/15 in four projects, none of which
showed a backlog card.

## What shipped

- Each column shows up to 20 cards, by priority then `updated_at DESC`, and a
  "+N more" link to `?state=<state>`, which lists up to 500
  (`crates/autobahn-server/src/web/mod.rs`, `project`).
- `?ws=` column counts come from `Service::workstream_state_counts`
  (`service/tasks.rs`). Before, they counted the cards shown.
- The "N open tasks are not shown" note and `ProjectData.missing` are gone.

## Decisions

- One `search_tasks` call per column, at most five. It already applies the
  visibility check and, within one state, the wanted order. A window function
  would need a second copy of that query. Reopen if the page's read time
  matters; it was not measured.
- `project_brief` and its 100-task `open_tasks` are unchanged: MCP callers
  read them (owner's scope).
- The removal links and "+N more" links are built by the server, like the
  period links, so the page does not repeat the known-value checks.
- A `?state=` value that is not a column (including `done`) empties the board
  with a note, as an unknown `?ws=` does.

## Left

Nothing. Paging past 500 was out of scope.
