---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3694
branch: task/ab-3694
prs: []
---
# Ready work filed outside a lead session makes lead demand: `ready_aged`

## Goal

`lead_demand`'s only reason for ready work was `ready_dispatch`, read from
the newest `handoffs/lead-YYYY-MM-DD` doc's "Next dispatches" section; a
ready task not named there was deliberately not demand (adopted Q3 (a) of
`design/lead-sessions-in-tmux`; see
[2026-12-25-lead-demand](2026-12-25-lead-demand.md)). On the first day of
full-auto (2026-12-28, per AB-3694's body) an unattended lead suspended
with only a blocked task in Next dispatches, an attended session then filed
five ready tasks, demand stayed zero, and the leads service idled for about
2.5 hours until the handoff doc was edited by hand. Make such work wake a
lead.

## Decision

The owner chose option 1 on 2026-12-28 (recorded in AB-3694's body; the
question AB-3694#q1 asks the same thing): a `ready_aged` reason, opt-in per
project.

## What shipped

- Server, `crates/autobahn-server/src/service/lead_demand.rs`: reason
  `ready_aged`, after `ready_dispatch` in `LEAD_DEMAND_KINDS`, only when the
  caller passes `ready_aged_minutes` (1 to 43200, else refused). A task
  counts when it is `ready`, `proposed = 0`, under no live lease, in no
  `open` or `abandoning` attempt group, last updated at least that long
  ago, and not already a `ready_dispatch` reason. `since` is the update plus
  the threshold. The MCP args (`LeadDemandArgs` flattens
  `LeadDemandQuery`) and `GET /api/lead_demand?ready_aged_minutes=N`
  (`api.rs`) take it; the MCP description in `mcp.rs` lists it.
- Client: `[leads.projects.<KEY>] ready_aged = false` and
  `ready_aged_minutes` (default 45, `DEFAULT_LEAD_READY_AGED_MINUTES`) in
  `config.rs`; `leads::server::DemandAsk` carries both opt-ins, built by
  `DemandAsk::of`, and `LeadServer::demand` takes it in place of the
  `research_inbox` bool. The loop (`leads/mod.rs`) and `leads check`
  (`leads/cli.rs`) pass it. `ready_aged_minutes` is sent only when set.
- Docs: `docs/design.md` "Lead demand" (call forms, table row, a note with
  the incident, decision, ruled-out options and reopen condition) and the
  client config block; `README.md`'s `[leads.projects]` example;
  `plugins/autobahn-skills/skills/lead-resume/references/unattended.md`
  (autobahn-skills 0.4.22).

Tests (`crates/autobahn-server/tests/lead_demand.rs`):
`ready_aged_counts_a_ready_task_past_the_threshold` (44 min no, 45 yes,
threshold is the caller's, an update restarts it),
`ready_aged_is_opt_in` (a day-old ready task is no demand without the
parameter; 0 and 43201 refused), `ready_aged_skips_proposed_leased_grouped_and_other_states`
(proposed tasks forced to ready in SQL, a live lease, a running group,
blocked and backlog; the lapsed lease counts again; flags count only as
`research_flag`), `ready_aged_does_not_repeat_a_ready_dispatch`, and HTTP
checks in `http::lead_demand_over_mcp_and_http`. Client:
`leads::tests::demand_asks_carry_each_projects_opt_ins` and the config
parse test. The proposed and lease conditions were each removed from the
SQL once and a test failed each time. Verification:
`cargo test --locked --workspace`.

## Decisions

- Default threshold 45 minutes, inside the owner's 30-60 range: long enough
  that an attended session filing and dispatching a batch is not raced by
  an automatic launch, short enough that the observed 2.5-hour stall would
  have been under an hour (45 plus the client's `start_after_minutes`,
  default 10, which counts from `since`).
- The threshold is a request parameter, not a server setting: the opt-in is
  client-side like `research_inbox`, and the owner asked for it in
  `[leads.projects]`. Two clients with different thresholds see different
  demand; reopen if that matters.
- Opt-in by `ready_aged = true`, with `ready_aged_minutes` alone not opting
  in: a threshold without the switch is a likely half-edit, and the switch
  reads like `research_inbox`.
- `since` is the crossing time, not the task's update, so
  `start_after_minutes` adds to the threshold instead of being absorbed by
  it.
- Proposed tasks are excluded in the SQL even though `update_task` refuses
  to move a proposed task out of `backlog` today: a research flag must not
  wake a lead without `research_inbox` whatever path makes one ready.
- An old server ignores `ready_aged_minutes` (serde drops unknown fields),
  so a new client against it gets no `ready_aged` reasons, not an error.

## Ruled out

- A rule for what the suspending lead writes in Next dispatches: it cannot
  see work filed after the suspend, the observed case.
- A convention that the attended session edits the lead handoff: manual,
  and the failure was forgetting it.

Reopen either if `ready_aged` causes launch churn on projects with
deliberately parked backlogs despite the opt-in.

## Left to do

The owner confirms AB-3694#q1 in the web inbox with "ready-aged" so the
question record closes; then the lead applies it. Turning `ready_aged` on for
a project is a client.toml edit on the machine that leads it.
