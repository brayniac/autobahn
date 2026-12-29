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
  `service/projects.rs`), unconditional. The call sites are seven in the
  server and one in the client: `GET /api/projects` (`api.rs`), the MCP
  `list_projects` (`mcp.rs`), the overview, lead rows and activity
  (`web/mod.rs`), the usage page's `visible_projects` (`web/usage.rs`), the
  scorecard (`scorecard.rs`), and the client's `project_repo`
  (`crates/autobahn-client/src/lib.rs`), which looks a key up in the MCP
  listing. Filtering once there covers them and any future caller.
- Not every caller is a display surface. The overview used the listing to
  decide which customers and repositories belong to a hidden project; a
  merged source's `repo` and `repos` stay on its `_MERGED` row, so with the
  row gone a repository-scoped memory activation of a source merged into an
  excluded project would have shown on the overview. That check now reads
  `list_projects_with_merged` (`pub(crate)`, same visibility rule, merged
  rows included); the rows still come from `list_projects`. Test:
  `overview_hides_a_repository_activation_of_a_project_merged_into_a_hidden_one`
  (`tests/web.rs`). `project_repo` asked for the `_MERGED` key gets no
  repository now; the client looks up the key a task's ref resolves to,
  which is never the leftover. No other caller derives an exclusion from
  the listing.
- `lead_alerts` with no project named and `catch_up` over every project
  (`service/clients.rs`, `service/attention.rs`) also leave the row out.
  Naming `OLD_MERGED` still reads its alerts and events, as `get_project`
  does.
- `get_project` and `project_usage` by the exact `_MERGED` key still work,
  as the design doc always said: that is explicit addressing, not a listing.
- `check_lead_alerts` already skipped merged rows (it reads a `merged` flag
  and clears an open alert with `project_inactive`, `service/clients.rs`).
  The test (`tests/clients.rs`, `alert_sweep_skips_a_merged_project`) sets
  the merged row active through SQL, because the merge leaves it done and
  no service call reactivates it; otherwise the status check alone passes
  it.
- Hiding the row hides its own events. The merge moves tasks, docs,
  workstreams, lead usage and every event but `OWN_EVENTS`
  (`project_created`, `project_updated`, `project_renamed`,
  `project_merged`, `training_changed`; `service/merge.rs`) to the
  destination. Those stay on the row and no longer show on the activity
  page or an unscoped `catch_up`. The merge itself is recorded on the
  destination, so it still shows.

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
`tests/web.rs` (`the_overview_leaves_out_a_merged_project`,
`overview_hides_a_repository_activation_of_a_project_merged_into_a_hidden_one`).
`tests/merge.rs` also covers `catch_up`, and `tests/clients.rs` an unscoped
`lead_alerts`.
