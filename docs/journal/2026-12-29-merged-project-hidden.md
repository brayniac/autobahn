---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3805
branch: task/ab-3805
prs: []
---
# A merged-away project disappears from every listing

## Goal

`project-merge` leaves the source as a `<KEY>_MERGED` row with `merged_into`
set (2026-12-14-project-merge.md). The row must stay: old keys and refs
resolve through it, and `update_project` and friends answer "merged into
DEST" from it. But `list_projects` with `include_inactive: true` still
returned it, so the web overview, the usage and activity pages, the inbox's
lead rows and the scorecard showed it, and a sweep iterating the listing
could hit its write refusal (the 2026-12-28 mass lead-disable did). Hide it
from every listing while everything that resolves through it keeps working.

## Decisions

- One filter in `list_projects` itself (`AND p.merged_into IS NULL`,
  `service/projects.rs`), unconditional. Every caller is a display surface:
  `GET /api/projects` (`api.rs`), the MCP `list_projects` (`mcp.rs`), the
  overview, lead rows and activity (`web/mod.rs`), the usage page's
  `visible_projects` (`web/usage.rs`) and the scorecard (`scorecard.rs`).
  Filtering once there covers them all and any future caller.
- `get_project` and `project_usage` by the exact `_MERGED` key still work,
  as the design doc always said: that is explicit addressing, not a listing.
- `check_lead_alerts` already skipped merged rows (it reads a `merged` flag
  and clears an open alert with `project_inactive`, `service/clients.rs`);
  this change adds the test (`tests/clients.rs`,
  `alert_sweep_skips_a_merged_project`), not behavior.
- No data is hidden with the row: the merge already moved tasks, docs,
  workstreams, events, lead usage and memories to the destination
  (`service/merge.rs`), so the leftover's listings were always empty.

## Ruled out

- A `include_merged` flag on `list_projects` for whoever wants to see merge
  leftovers: the task asked to prefer not adding one, and reading by exact
  key covers the need. Reopen if an operator needs to enumerate leftovers;
  until then `SELECT key FROM projects WHERE merged_into IS NOT NULL` on the
  database answers it.
- Filtering at each call site: eight call sites, and a future one would
  forget.

## Left to do

Nothing.

## How to verify

`cargo test --locked --workspace`. The tests: `tests/merge.rs`
(`list_projects` with and without `include_inactive`, `project_brief` through
the old key), `tests/clients.rs` (`alert_sweep_skips_a_merged_project`),
`tests/web.rs` (`the_overview_leaves_out_a_merged_project`).
