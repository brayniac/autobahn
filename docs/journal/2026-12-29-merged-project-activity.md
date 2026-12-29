---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3919
branch: task/ab-3919
prs: []
---
# Recent activity leaves out a merged-away project's own events

## Goal

AB-3805 (2026-12-29-merged-project-hidden.md) took the `<KEY>_MERGED`
leftover of a project merge out of `list_projects`, unscoped `lead_alerts`
and `catch_up` over every project. `GET /api/activity` with no project
(`api.rs`, calling `recent_activity` in `service/mod.rs`) had no such filter
and still returned the events that stay on the row under the `_MERGED` key.
The endpoint needs a token and keeps to what the caller can see, so this is
a consistency gap, not a leak. Found by the review of AB-3805.

## Decisions

- `recent_activity` with no project named, with or without a customer,
  leaves out an event whose project has `merged_into` set. The project is
  `COALESCE(t.project_id, e.project_id)`, the same as `catch_up`
  (`service/attention.rs`), so a task event goes by the task's project. It
  is a `NOT EXISTS` subquery, so an event with no project (for example
  `customer_created`) stays.
- Naming the `_MERGED` key still reads its events, as for `catch_up`.
- The customer-scoped query gets the filter too: it also spans every
  project of the customer, and nothing lists the leftover there either.

## Ruled out

- Filtering in `api.rs`: the service method is the one place every caller
  goes through, and the convention is that access and listing rules live in
  the service layer (`service/mod.rs` module doc).

## Left to do

Nothing.

## How to verify

`cargo test --locked -p autobahn-server --test merge
a_merge_moves_everything_and_old_refs_resolve`: `recent_activity` with no
project, and with customer `acme`, has no `OLD_MERGED` event and still has
`customer_created` with no project; with `OLD_MERGED` named it returns the
row's `project_created`.
