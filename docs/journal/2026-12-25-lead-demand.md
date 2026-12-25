---
status: shipped
opened: 2026-12-25
updated: 2026-12-25
task: AB-2511
branch: task/ab-2511
prs: []
commits: [39b31a2, 26b887d, 6d50224]
---
# lead_demand: does this project need a lead?

## Goal

Give autobahn-client's leads loop (AB-2513) one call that says whether a
project needs a lead session now, why, and whether a lead already holds the
lease. Design: AB project doc `design/lead-sessions-in-tmux` (version 8),
section 1. Also the follow-ups from AB-2510's review (review 01a2ae58-5ff5,
PR #270), which are in the same files.

## What changed

- `crates/autobahn-server/src/service/lead_demand.rs`: `Service::lead_demand`
  with the reasons `review`, `group_decision`, `ready_dispatch`,
  `research_flag` and `experiment_returned`, each with `since`, plus
  `lead_lease` and `last_release` from `Service::lead_lease`
  (`service/leads.rs`). MCP tool `lead_demand` (`src/mcp.rs`) and
  `GET /api/lead_demand` (`src/api.rs`). Commit 26b887d.
- `crates/autobahn-types/src/experiment.rs`: the park-line parser
  (`PARK_PREFIX`, `is_experiment_id`, `parked_experiments`) moved from
  `crates/autobahn-client/src/experiment.rs`, which re-exports it, so the
  server reads a parked handoff exactly as the client's resume pass does.
- `record_lead_usage` returns `lease_renewed` (`RecordedLeadUsage` in
  `crates/autobahn-types/src/lead.rs`, set from `renew_for_usage`'s row
  count in `service/accounting.rs`). Commit 39b31a2.
- Tests: `crates/autobahn-server/tests/lead_demand.rs` (11 tests, commit
  6d50224); in `tests/lead_leases.rs`, another person presenting the
  holder's session id to `claim_lead`, `renew_lead` and `release_lead`, the
  user filter of the usage renewal (the old block used another session id),
  a reservation's release, and a job worker refused by all three tools; in
  `tests/merge.rs`, a lease on each project and `lead_leases` in the
  leftover-rows list. Commit 39b31a2.
- docs/design.md: "Lead demand", the `lease_renewed` and repeated-release
  text in "Lead leases", the MCP tools row, and the serial list in the merge
  section.

## Decisions

- `experiment_returned` takes the finished experiments from the caller
  (`finished_experiments: [{id, finished_at}]`; over HTTP
  `finished=<id>@<time>,...`). Reason: the server has no SystemsLab
  connection (no `systemslab` in `crates/autobahn-server/src`); the client
  already reads SystemsLab for its resume pass
  (`crates/autobahn-client/src/experiment.rs`). `finished_at` is required
  because section 4 of the design counts a reason only if its `since` is
  after the last suspend, and the park handoff's time would be before it.
  Reopen if the server gets its own SystemsLab client.
- `group_decision` treats "chosen branch not merged" as "a selection chose
  an attempt and the task is not done". The server does not see merges; the
  lead completes the task after the merge. Only a task's newest group
  counts, since an older one cannot be selected, and a task under a live
  lease is left out, as for `review`.
- `ready_dispatch` reads only paths `handoffs/lead-YYYY-MM-DD` (the newest
  date), so a topic lead's `handoffs/lead-YYYY-MM-DD-<scope>` does not
  stand in for the unscoped lead's. "With no job" is "no live lease and no
  `open` or `abandoning` attempt group": the server has no job table, and a
  dispatched job holds the task's lease. `since` is the later of the doc
  version and the task's last update, so an edit to the task moves it.
- Only the unscoped lease is reported: v1 runs one automatic lead per
  project (design Q1 (c)).
- `client` is checked for form only, with the lease's rules
  (`normalize_client`), until AB-2531 gives it meaning.
- `lead_demand` is not refused to a job worker: it is a read, like
  `attention`.
- A repeated release of a launch reservation stays refused ("expired or was
  never claimed"), and the docs now say so, rather than storing reservation
  releases to make it idempotent. Reason: storing it would either overwrite
  the last release, which section 4's clean-suspend check reads, or need
  another column; the reservation is gone either way. Reopen if the client's
  retry after a failed launch needs a success.
- `lease_renewed` is `#[serde(default)]`, so a client reading an older
  server sees false.

## Ruled out

- Leaving `experiment_returned` out until the server can see SystemsLab:
  the task's acceptance needs a test per reason, and the client has the
  data. Reopen with a server-side SystemsLab client.
- Counting a ready task named in any lead handoff doc, or in the topic
  docs: an older handoff's list is stale, and a topic lead's list is its
  own.

## Verification

`cargo test -p autobahn-server --test lead_demand --test lead_leases --test
merge`: all pass. Mutations checked during development: dropping the user
check from `held_by` and `renew_for_usage` fails
`another_person_presenting_the_holders_session_is_refused` and
`record_lead_usage_renews_the_sessions_lease`; dropping the lease condition
from the `review` query fails `review_counts_a_task_no_one_holds`.
`cargo test -p autobahn-server` passes.

## Left to do

- autobahn-client's `record_lead_usage` tool does not pass `lease_renewed`
  on to the lead, and skips the server call when there are no new windows;
  a lead calls `renew_lead` to learn of a lost lease until it does.
- AB-2531: `settings`, `capable`, `missing` and `client`'s `last_seen`.
- AB-2529: the `owner_answered` reason.
- AB-2513: the client calls `lead_demand`, passing `finished_experiments`
  for projects not in `[resume.projects]`.
