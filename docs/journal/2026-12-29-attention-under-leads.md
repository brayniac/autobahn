---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3790
branch: task/ab-3790
prs: []
---
# With leads enabled, `attention` pages only owner-actionable items

## Goal

In a project run by unattended leads, `attention` (and so the web
overview's badge and Attention column) paged the owner for the machine's
own queue: tasks in review the lead reviews, handoff open questions the
lead triages, failed runs the lead re-dispatches. Observed on a lead-run
project: a "Needs you" count of 10 with an empty owner inbox, none of the
10 needing the owner. With a project's `lead.enabled` true (the flag
AB-3708 made authoritative for launches), leave the lead's queue out of
the feed; with it false, change nothing.

## What shipped

One rule, applied per kind by the test "would an unattended lead handle
this without the owner?" (`LEAD_HANDLED_KINDS` in
`crates/autobahn-server/src/service/attention.rs`):

- Left out under `lead.enabled`: `review` (lead demand — `lead_demand`'s
  `review` reason summons a lead), `failed_attempt` and `lease_expired`
  (the lead re-dispatches; the web badge already classed both as "With
  lead" work), `open_questions` (the reviewing lead answers, passes on, or
  escalates with the `needs-owner` label or `ask_owner`), and `proposed`
  (a lead is a trusted actor and accepts or declines).
- Paging in every project: `blocked` with `blocked_on` `person` or unset
  (AB-3697), and the four memory kinds — `review_memory` and the owner
  rule and audit notices are the person's, and their items can belong to a
  customer, a repository or a person, which a project flag cannot scope.
- Open owner questions are not an `attention` kind; the owner-question
  flow (`ask_owner`, the web inbox's `open_questions`) is untouched.

The filter is `NOT p.lead_enabled` in each of the five kinds' SQL
(`service/attention.rs`), no schema change and no parameter. The web UI
renders the server's counts (`r.attention`, `r.badge` in
`web/src/pages/Overview.svelte`), so no UI change. The suppressed items
stay reachable in `project_brief`, `search_tasks`, `list_handoffs` and
`lead_demand`.

The overview badge's "With lead" now counts tasks in state `review` from
the brief's counts instead of the feed (`status_badge`,
`crates/autobahn-server/src/web/mod.rs`): the feed no longer carries
review items under leads, but a queued review is still the lead's work and
the badge should keep saying so. The sources differ only for an open
proposed task in state `review`, which counts leave out; a proposed task
reads "Needs you" first, so the badge is the same.

Docs: `docs/design.md` ("Attention and catch-up") and the `attention` tool
description in `crates/autobahn-server/src/mcp.rs` state the rule.

Tests: `crates/autobahn-server/tests/attention.rs`
(`lead_enabled_leaves_the_lead_handled_kinds_out`,
`lead_enabled_filters_per_project`,
`an_open_owner_question_pages_with_leads_enabled`); the per-kind tests set
`lead.enabled = false` in `world()`, since the flag defaults to true
(migration 0031). Verification: `cargo test --locked --workspace`.

## Decisions

- Keyed off `lead.enabled` alone, which defaults to true: AB-3708 made it
  the one authoritative switch, and the server cannot see whether any
  client actually lists the project in `[leads.projects]`. A project
  watched by a person alone should set `lead.enabled = false`, which also
  stops surprise launches.
- `failed_attempt` and `lease_expired` move too, though the task text only
  named `review` and `open_questions`: both are re-dispatch work, and the
  web badge already counted them as "With lead". `lead_demand` does not
  list them as reasons, so they wait for the next lead session rather than
  summon one; they still show in `project_brief`.

## Ruled out

- A parameter on `attention` (or a separate non-paging kind) to show the
  suppressed items: the task asked to prefer the existing surfaces
  (`project_brief`, `search_tasks`, the lead's flows), and AB-3697 made
  the same call for `blocked external`. Reopen if someone asks where the
  suppressed items went and the existing surfaces do not answer it.
- Filtering in the web layer only: the MCP `attention` tool and
  `/api/attention` page agents and people alike, and the web inbox's
  proposed list reads the same feed; one rule in the service keeps them
  agreeing.

## Left to do

Nothing for this task.
