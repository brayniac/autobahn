---
status: shipped
opened: 2026-12-26
updated: 2026-12-26
task: AB-2543
branch: task/ab-2543
prs: []
commits: [3c99584]
---
# Web UI: lead status across projects

## Goal

The owner could not tell which projects had lost their lead session and
needed a new one, although the server has known since AB-2510 and AB-2511
(`2026-12-25-lead-lease.md`, `2026-12-25-lead-demand.md`): the lease per
project and scope, the last release, and `lead_demand`'s reasons. Design: AB
project doc `design/lead-sessions-in-tmux`, sections 1 (lead demand) and 6
(the inbox). Read-only visibility; launching (AB-2513), notifications
(AB-2530) and capability tags (AB-2531) are out of scope.

## What changed

- `crates/autobahn-server/src/service/leads.rs`: `LeadStatus` gains
  `expired_lease` (a lease past its expiry that the sweep has not cleared)
  and `last_end` (`LeadEnd`: `released` or `expired`, by, session, at). The
  expiry comes from the newest `lead_expired` event of the scope
  (`last_expiry`), read at the expiry time in its data. Commit 3c99584.
- `crates/autobahn-server/src/service/lead_demand.rs`: `LeadDemand` passes
  both through. Both are skipped in JSON when unset. Commit 3c99584.
- `crates/autobahn-server/src/web/mod.rs`: `lead_rows` and `lead_row` build
  `app::LeadRow` from `Service::lead_demand`; `inbox_data` fills
  `InboxData.leads`, `project_data` fills `ProjectData.lead`. No SQL in
  `src/web/`. Commit 3c99584.
- `web/src/lib/LeadStatus.svelte`, used by `Inbox.svelte` (a Leads
  section after Questions) and `Project.svelte` (a Lead section above the
  board); the CSS in `web/src/app.css` uses the theme's badge variables.
  `web-dist/` rebuilt; `web/src/lib/types/api.ts` regenerated. Commit
  3c99584.
- Docs: "Lead leases", "Lead demand" and the Web UI table in
  `docs/design.md`; CHANGELOG.

## Decisions

- **Demand from `Service::lead_demand`, one call per project.** The task
  asks that the web layer not repeat the demand queries. A project costs
  one `lead_demand` call (about six queries); the inbox already makes per
  item calls (`resolve_task` per question). Reopen if `/inbox` gets slow
  with many projects: add a batch form of `lead_demand` in the service.
- **No `research_inbox`, no `finished_experiments`.** Whether research flags
  count is the client's `[leads.projects]` setting, which the server does
  not have, and only the client reads SystemsLab. So `research_flag` and
  `experiment_returned` never show on the inbox; open research flags have
  their own inbox section already. Reopen when AB-2531's project lead
  settings put the opt-in on the server.
- **"Died" is a `lead_expired` event newer than the last release.** The
  `lead_leases` row keeps only the last clean release; the sweep (and a
  claim over an unswept lease) clears the holder and records `lead_expired`
  (`leads.rs`, `expire`). No migration: the events table already has it.
  A forced takeover is not an end: the new holder shows as the lease.
- **An expired, unswept lease is its own status.** `lead_lease` already
  reports it as not held; the row shows it as "Lease expired" with the
  holder and how long ago, and a project with that and demand is `needed`.
- **Renewed at is derived**: the expiry less the lease length (30 minutes,
  or 5 for a reservation), never before the claim. Renewals record no event
  and the row stores no renewal time.
- **Rows:** active projects, and inactive ones only with a lease or demand,
  so done projects do not fill the section with dim lines.

## Ruled out

- A web-side query over `lead_leases` and `events`: the task asks for the
  service path, and the lease service is where `lead_expired` is written.
- Calling `lead_demand` with `research_inbox: true`: it would mark every
  project with an open flag as needing a lead, which no client would act on
  unless the project opted in.

## Verification

`cargo test -p autobahn-server`: every test binary passes, including
`tests/web.rs` (`inbox_leads_put_demand_without_a_lead_first_and_highlighted`,
`inbox_leads_show_a_held_lease_with_holder_and_expiry`,
`inbox_leads_show_an_unswept_expired_lease_as_expired`,
`inbox_json_carries_the_lead_rows_from_lead_demand`, which also checks the
counts against `Service::lead_demand` and that the UI routes refuse
POST/PUT/PATCH/DELETE, and `project_page_shows_its_own_lead_status`) and
`tests/lead_leases.rs`
(`lead_status_reports_the_expired_lease_and_how_the_last_session_ended`).
`bash scripts/ci-web.sh`: eslint, prettier, svelte-check, vitest (new cases
in `web/test/inbox.test.ts` and `web/test/project.test.ts`) and the
`web-dist` comparison.
