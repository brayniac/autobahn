---
status: shipped
opened: 2026-12-29
updated: 2027-01-01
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
full-auto (2026-12-28, per AB-3694's body) an unattended lead suspended at
18:19Z with only a blocked task in Next dispatches. An attended session had
filed four ready tasks in the 20 minutes before the suspend (18:00Z to
18:09Z), which that handoff did not name, and filed a fifth at 21:00Z, after
it. Demand stayed zero, and the leads service idled for about 2.5 hours
until the handoff doc was edited by hand. Make such work wake a lead, and
let the lead act on it.

## Decision

The owner chose option 1 on 2026-12-28 (recorded in AB-3694's body; the
question AB-3694#q1 asks the same thing): a `ready_aged` reason, opt-in per
project.

On 2026-12-29 the owner answered AB-3694#q2: in a project with
`ready_aged` on, an unattended lead may dispatch an aged ready task its
triage finds fit although no handoff names it; for one it does not
dispatch, it asks the owner or moves it to `backlog`, and its handoff says
what it did with each. Without the opt-in, "start a new line of work"
stays on the may-not list.

## What shipped

- Server, `crates/autobahn-server/src/service/lead_demand.rs`: reason
  `ready_aged`, after `ready_dispatch` in `LEAD_DEMAND_KINDS`, only when the
  caller passes `ready_aged_minutes` (1 to 43200, else refused). A task
  counts when it is `ready`, `proposed = 0`, under no live lease, in no
  `open` or `abandoning` attempt group, not labelled `needs-owner`, and
  last updated at least that long ago. A task also named in Next
  dispatches is reported under both kinds. `since` is the update plus the
  threshold. The MCP args (`LeadDemandArgs` flattens
  `LeadDemandQuery`) and `GET /api/lead_demand?ready_aged_minutes=N`
  (`api.rs`) take it; the MCP description in `mcp.rs` lists it.
- Client: `[leads.projects.<KEY>] ready_aged = false` and `ready_aged_minutes`
  (default 45, `DEFAULT_LEAD_READY_AGED_MINUTES`) in `config.rs`, where
  `Config::check_leads` refuses a `ready_aged_minutes` outside 1 to 43200 when
  the file is loaded (the server would refuse every `lead_demand` call for the
  project, so no lead would start); `leads::server::DemandAsk` carries both
  opt-ins, built by `DemandAsk::of`, and `LeadServer::demand` takes it in place
  of the `research_inbox` bool. The loop (`leads/mod.rs`) and `leads check`
  (`leads/cli.rs`) pass it. `ready_aged_minutes` is sent only when set.
- Docs: `docs/design.md` "Lead demand" (call forms, table row, a note with
  the incident, decision, ruled-out options and reopen condition) and the
  client config block; `README.md`'s `[leads.projects]` example.
- Skills (autobahn-skills 0.4.27): lead-resume's `references/unattended.md`
  gains "Ready-aged tasks" (read the opt-in from client.toml, pass
  `ready_aged_minutes` to `lead_demand`, check each task's body,
  acceptance, gates and holders, then dispatch, ask or move to `backlog`)
  and the matching may and may-not lines; lead-resume's Unattended summary
  points at it and its grooming step says a promotion can start a later
  lead; lead-suspend's handoff gains a "Ready-aged" section.
  Corrected 2027-01-01 (AB-4160): the triage shipped with a fourth
  outcome, leave a fit task `ready` when the worker budget is used up
  (its "leave it `ready`" item in `references/unattended.md`, from
  ebeccf0b), and since AB-5490 (fb50d53e) a fifth, named first: release a
  release task, only as "Releasing" allows. lead-suspend's "Ready-aged"
  template names all five from au 0.4.37.

Tests (`crates/autobahn-server/tests/lead_demand.rs`):
`ready_aged_counts_a_ready_task_past_the_threshold` (44 min no, 45 yes,
threshold is the caller's, an update restarts it),
`ready_aged_is_opt_in` (a day-old ready task is no demand without the
parameter; 0 and 43201 refused), `ready_aged_skips_proposed_leased_grouped_and_other_states`
(proposed tasks forced to ready in SQL, a live lease, a running group,
blocked and backlog; the lapsed lease counts again; flags count only as
`research_flag`), `ready_aged_skips_a_task_labelled_needs_owner`,
`ready_aged_also_reports_a_ready_dispatch`, and HTTP checks in
`http::lead_demand_over_mcp_and_http`. Client:
`leads::tests::demand_asks_carry_each_projects_opt_ins`, the config parse
test, `config::tests::ready_aged_minutes_out_of_range_is_refused_on_load`,
and against AB-3981's filter
`leads::tests::a_task_aging_past_the_threshold_while_a_lead_runs_starts_one_more_lead`
(one more lead after the clean end, and only one, though the task stays
ready and is listed again) and
`leads::tests::a_task_aged_before_the_launch_starts_no_lead_after_its_clean_end`.
The proposed and lease conditions were each removed from the SQL once and
a test failed each time. In `effective_reasons`, filtering `ready_aged`
against the end (as `ready_dispatch`) failed the first client test, and
exempting it from the filter failed both. Verification:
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
- A task named in Next dispatches is reported as both `ready_dispatch` and
  `ready_aged`. Since AB-3981 the client compares a reason's `since` after
  a clean end with that lead's launch, and only `ready_dispatch` with its
  end (`effective_reasons`, `crates/autobahn-client/src/leads/decide.rs`).
  `ready_aged` dates from the crossing, which no handoff moves, so it
  belongs with the first group and cannot start leads in a loop: a task a
  lead was started for and left is not demand again until it is updated.
- `needs-owner` tasks are left out in the SQL: they wait on the owner, and
  design.md already listed them as not a reason.
- A backlog task a lead promotes to `ready` (AB-3729) becomes `ready_aged`
  demand one threshold after the promotion, so grooming can start a later
  lead in an opted-in project. The five promotions per session,
  `min_gap_minutes` and `max_sessions_per_day` bound it.
- An old server ignores `ready_aged_minutes` (serde drops unknown fields),
  so a new client against it gets no `ready_aged` reasons, not an error.

## Ruled out

- A rule for what the suspending lead writes in Next dispatches: it cannot
  see work filed after the suspend, as one of the five observed tasks was.
- A convention that the attended session edits the lead handoff: manual,
  and the failure was forgetting it.
- Reporting a named, aged task only as `ready_dispatch` (the first version
  of this branch, 850c92b): that reason dates from the handoff doc, written
  before the release, so the client ignores it after a clean end and the
  task never starts a lead.

Reopen either if `ready_aged` causes launch churn on projects with
deliberately parked backlogs despite the opt-in.

## Follow-up: AB-4157

From AB-3694's review, in the `ready_aged` query in
`crates/autobahn-server/src/service/lead_demand.rs`:

- Abandoning a group before any slot was claimed (`abandon_now` in
  `service/groups.rs`) sets the group's `updated_at` but not the task's, so
  `since` was the crossing from before the group. If a lead launched in
  between and ended clean, the client filtered the task out and no lead
  started for it. The query now dates from the later of the task's
  `updated_at` and the largest `updated_at` of its groups; every group of a
  counted task has ended (none is `open` or `abandoning`), so that is the
  newest group's end. Touching the task's `updated_at` in `abandon_now` was
  not chosen: it would change what every other reader of the task sees for
  a group-only event.
- No test covered the `abandoning` state in the group condition.

Tests: `ready_aged_dates_from_the_end_of_an_abandoned_group` (a group
abandoned at T0+180 min gives `since` T0+225 min; it failed on the old
query, which reported T0+45 min) and
`ready_aged_skips_a_task_in_an_abandoning_group` (it fails with the
condition narrowed to `('open')`).
`ready_aged_dates_from_the_latest_of_several_groups_and_the_update` fails
when the oldest group's end, or the group's end alone, dates the task.
`docs/design.md` and the `lead_demand` tool text say the new `since`.

`since` can now move without an update of the task: a lead that makes a
group and abandons it moves it, so the task is demand once more after that
lead's clean end. Abandoning an older `finished` group does the same, once.
Both are bounded by `min_gap_minutes` and `max_sessions_per_day`.

## Left to do

The owner confirms AB-3694#q1 in the web inbox with "ready-aged" so the
question record closes; then the lead applies it. Turning `ready_aged` on for
a project is a client.toml edit on the machine that leads it.
