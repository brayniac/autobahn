---
status: shipped
opened: 2026-12-26
updated: 2026-12-26
task: AB-2531
branch: task/ab-2531
prs: []
commits: [21276fb, ff59048, 6461b1e]
---
# Client registry, project lead settings and lead placement

## Goal

Automatic leads must start only on a client that can lead the project: the
right OS, the workers the project uses, hardware labels. Clients register
their capabilities, projects declare what they need, and the server
matches. Design: AB project doc `design/lead-sessions-in-tmux` (version 8),
section 7, `allow_merge` in section 5, and the decided Q10 (a) and Q12 (c).
Builds on the lead lease (`2026-12-25-lead-lease.md`), `lead_demand`
(`2026-12-25-lead-demand.md`) and the notification outbox
(`2026-12-26-push-notifications.md`). The client side is AB-2513.

## What changed

- Migration
  `crates/autobahn-server/migrations/0031_clients_and_lead_settings.sql`:
  table `clients`, columns `projects.lead_enabled`, `lead_requires`,
  `lead_allow_merge`, table `lead_alerts`. Commit 21276fb.
- `crates/autobahn-server/src/service/clients.rs`: `register_client`,
  `list_clients`, `touch_client`, `capability`, `sweep_stale_clients`,
  `check_lead_alerts` and `lead_alerts`. Commit 21276fb.
- `service/lead_demand.rs`: `settings`, `capable`, `missing`,
  `capable_note`; `client` moves `last_seen`. `service/leads.rs`:
  `check_client_capable` now refuses. `service/projects.rs` and
  `model.rs`: `update_project`'s `lead` and `Project::lead`
  (`LeadSettings`). `mcp.rs`, `api.rs`: the tools `register_client` and
  `list_clients`, `PUT /api/clients/{id}`, `update_project`'s `lead`.
  `service/attention.rs`: `catch_up` reports `lead_alert_raised` and
  `lead_alert_cleared`. Commit 21276fb.
- `src/main.rs`: `serve --no-lead-alert-minutes` and the sweep and alert
  check in the 60 s loop, before the notification drain. Web UI: the
  inbox's Alerts section and the project page's settings and client list
  (`web/app.rs`, `web/mod.rs`, `web/src/pages/Inbox.svelte`,
  `web/src/pages/Project.svelte`, `web-dist/` rebuilt). Commit ff59048.
- Tests: `tests/clients.rs` (manual clock), the clients and alerts test in
  `tests/web.rs`, the 0031 rollback in `tests/memory_schema.rs`, and
  registrations added to `tests/lead_leases.rs` and `tests/lead_demand.rs`,
  whose claims name clients. Commits 21276fb, ff59048, 6461b1e.
- Docs: "Client registry and lead placement" in `docs/design.md`, "Lead
  placement alerts" in `README.md`, CHANGELOG.

## Decisions

- `lead_projects` is stored as project ids, resolved at registration with
  the caller's visibility; an unknown or invisible key refuses the call.
  Reason: a key the caller cannot see would otherwise make the client show,
  and count as capable, in another customer's project. A rename keeps the
  match. Reopen if a client must register before a project exists.
- A client is capable only while its owner can still see the project, so
  removing a member stops their clients.
- Ownership: `register_client` refuses an id held by another actor, as the
  task says, so another token of the same person is refused too. Moving
  `last_seen` and the capability check accept any token of the person who
  registered it, as the lead lease's "same session" does
  (`Row::held_by`), because the lead's own `claim_lead` runs on the agent
  CLI's token, not the client service's. A client of another person counts
  as not registered.
- Alive means `now - last_seen <= 5 min` (alive at exactly 5 minutes);
  deletion is `last_seen < now - 30 days`.
- Without `client`, `lead_demand` returns `capable: false` and
  `missing: []` rather than null, matching the design's response shape.
  `capable_note`, absent when capable, was added so a refused client can
  say why.
- The alert threshold is computed, not timed: it counts from the latest of
  the oldest demand, the last moment a capable client was alive
  (`last_seen + 5 min`) and the last lead session's end. Reason: a restart
  keeps the count, and the fake-clock tests are exact. The alert check
  reads `lead_demand` without `research_inbox` or `finished_experiments`,
  as the web UI does, since those are client inputs.
- Only active, unmerged projects alert. Clearing reasons are recorded
  (`capable_client_alive`, `demand_ended`, `lease_held`, `lead_disabled`,
  `project_inactive`); clearing sends no notification.
- The notification is queued after the alert row commits. If queueing
  fails the alert stays without a push and the next pass does not retry it;
  the inbox still shows it.
- The server does not refuse an agent changing the lead settings: the
  design makes that a rule of the unattended lead's skill (section 5), and
  `update_project` has no human-only fields today. Reopen if an unattended
  lead is seen changing them.

## Ruled out

- Matching on `facts` (Q12 (b)): decided against; they are display only.
- A `needs-owner` task for the alert (Q10 (b)): decided against.

## Verification

`cargo test -p autobahn-server` passes; `cargo clippy --locked --workspace
--all-targets -- -D warnings` is clean; `bash scripts/ci-web.sh` passes
with Node 26.15.0 and web-dist matching the source.

## Left to do

- AB-2513: the client computes its tags, keeps `<state_dir>/client-id`,
  calls `register_client` at start, on a config change and every 6 hours,
  and passes `client` to `lead_demand` and `claim_lead`.
- Old cleared `lead_alerts` rows are kept; nothing prunes them.
