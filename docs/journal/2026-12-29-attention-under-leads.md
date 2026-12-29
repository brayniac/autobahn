---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3790
branch: task/ab-3790
prs: []
---
# With leads enabled, `attention` leaves out the lead's review and triage

## Goal

In a project run by unattended leads, `attention` paged the owner for the
machine's own queue. Observed on a lead-run project: the web overview
counted 10 attention items while the owner's inbox was empty, and none of
the 10 needed the owner — 3 `review`, 4 `open_questions` and 3 `blocked`
(the blocked ones are AB-3697's, covered once `blocked_on` is set). The task
asked that with a project's `lead.enabled` true (the flag AB-3708 made
authoritative for launches) `attention` leave out `review` and
`open_questions`, decide every other kind by the test "would an unattended
lead handle this without the owner?", and noted that `proposed` likely
moves too. With `lead.enabled` false nothing changes.

## What shipped

`LEAD_HANDLED_KINDS` in `crates/autobahn-server/src/service/attention.rs`
is `review` and `open_questions`; each has `NOT p.lead_enabled` in its SQL.
No schema change and no parameter. Per kind:

- `review`: left out. A task in review is lead demand: `lead_demand`'s
  `review` reason (`service/lead_demand.rs`) summons a lead to review it.
- `open_questions`: left out. For a task in review, the lead that reviews
  the handoff answers its open questions, passes them to the next worker or
  escalates them to the owner. For a task in any other state no lead starts
  because of the question: it stays in the latest handoff until someone
  picks the task up, and neither `attention` nor the overview badge shows
  it.
- `failed_attempt`, `lease_expired`, `proposed`: kept; see Decisions.
- `blocked`: unchanged, filtered by `blocked_on` (AB-3697).
- The four memory kinds: kept. The project flag cannot scope them; their
  items can belong to a customer, a repository or a person.

The left-out items stay reachable: a task in review in `lead_demand`,
`project_brief` and `search_tasks`; open questions in the task's latest
handoff (`get_task`, `list_handoffs`). Owner questions (`ask_owner`) and
tasks labelled `needs-owner` are not `attention` kinds, with leads on or
off; they reach the owner through the web Inbox and the overview's "Needs
you" badge.

The web overview's "With lead" badge now counts tasks in state `review`
from `project_brief`'s task counts, not the feed (`status_badge` in
`crates/autobahn-server/src/web/mod.rs`), so a queued review still reads
"With lead" under leads. The two sources count the same tasks: the counts
leave out open proposed tasks, and an open proposed task is always in
`backlog`. Under leads an open handoff question no longer counts toward
"With lead" or the Attention column. The UI renders the server's values
(`r.badge`, `r.attention` in `web/src/pages/Overview.svelte`) and computes
no count of its own, so it needs no change.

Docs: `docs/design.md` ("Attention and catch-up", and the overview badge
rules) and the `attention` tool description in
`crates/autobahn-server/src/mcp.rs`.

Tests: `crates/autobahn-server/tests/attention.rs`
(`lead_enabled_leaves_out_review_and_open_questions_only`, with a swept
and an unswept expired lease; `lead_enabled_filters_per_project`;
`open_questions_lists_an_owner_question_with_leads_enabled`) and
`tests/web.rs` (`overview_badges_name_the_rule_behind_them`: LEADSON reads
"With lead" from its review with attention 0, LEADPROP's proposal reads
"Needs you" and is in `/inbox.json`). The per-kind fixtures set
`lead.enabled = false`, since it defaults to true (migration 0031).
Removing either filter, or adding it to `failed_attempt`, either
`lease_expired` query or `proposed`, fails a test.

## Decisions

- Keyed off `lead.enabled` alone, which is true unless set: AB-3708 made it
  the one authoritative switch, and the server cannot see whether a client
  lists the project in `[leads.projects]`. A project that no lead runs
  should set it to false, which also stops surprise launches.
- `failed_attempt` and `lease_expired` keep paging. `lead_demand` has no
  reason for them (`LEAD_DEMAND_KINDS`), so no lead starts, and the
  `lead-resume` skill's `references/unattended.md` forbids an unattended
  lead to dispatch a task that no handoff names or that its own review
  filed.
- `proposed` keeps paging, though the task said it likely moves. The same
  file forbids an unattended lead to accept what needs an owner, and no
  lead step lists proposals. The web Inbox (`inbox_data`) and the
  overview's Proposed column read this kind, so filtering it would hide
  proposals from the only person who can accept them.
- `open_questions` is filtered for every task state, as the owner asked,
  though no lead starts for a question on a task not in review. Reopen if a
  question left on a ready task is missed. Filtering it only for tasks in
  review was ruled out: the owner asked not to be paged for every handoff
  question.
- A first version (0e83a8d) filtered all five; its review rejected that for
  the reasons above, and ba1f48c narrowed it.

## Ruled out

- Filtering `failed_attempt` and `lease_expired`. Reopen when `lead_demand`
  has a reason for them and an unattended lead may dispatch such a task
  (AB-3694).
- Filtering `proposed`. Reopen if the owner asks for it; the Inbox and the
  Proposed column would then need another source.
- A parameter on `attention` (or a non-paging kind) to show the left-out
  items: the task preferred the existing surfaces, and AB-3697 made the
  same call for `blocked` external. Reopen if someone asks where the items
  went and those surfaces do not answer it.
- Filtering in the web layer only: the MCP `attention` tool and
  `/api/attention` page agents and people alike; one rule in the service
  keeps them agreeing.

## Left to do

Nothing for this task.
