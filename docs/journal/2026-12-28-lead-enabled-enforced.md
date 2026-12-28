---
status: shipped
opened: 2026-12-28
updated: 2026-12-28
task: AB-3708
branch: task/ab-3708
prs: []
---
# `lead.enabled = false` stops automatic lead launches

## Goal

`update_project`'s lead settings documented `enabled = false` as "no
automatic lead on any client", but only the no-capable-client alert read it
(`check_lead_alerts` in `crates/autobahn-server/src/service/clients.rs`).
`lead_demand` still returned `needed: true` with `settings.enabled: false`,
the client's leads loop decided from the reasons alone
(`leads::decide::effective_reasons`), and `claim_lead` took the launch
reservation. A client that listed a disabled project in `[leads.projects]`
launched a lead for it. Make the switch switch off.

## What shipped

Enforced in three places, so an old client against a new server, and a new
client against an old server, both launch nothing:

- Server, `service/lead_demand.rs`: `needed` is
  `settings.enabled && !reasons.is_empty()`. The reasons are still returned.
- Server, `service/leads.rs` `claim_lead`: `reserve: true` on a project with
  `lead.enabled` false is refused (`Forbidden`, naming the setting). A claim
  without `reserve`, a hand-run lead's, is not checked.
- Client, `leads/server.rs` reads `settings.enabled` (absent counts as
  true); `leads/decide.rs` waits with "lead.enabled = false in the project's
  lead settings on the server", which the loop logs as "demand, no launch".
  `leads status` shows "off, lead.enabled = false on the server".

Docs: `docs/design.md` "Project lead settings" says where the flag is
enforced; "Lead demand" and the client's launch conditions name it; the
`update_project` and `lead_demand` MCP descriptions in
`crates/autobahn-server/src/mcp.rs` follow.

Tests: `tests/clients.rs`
`lead_enabled_false_suppresses_demand_and_refuses_the_launch_reservation`
(server: needed false, reasons kept, reservation refused, hand-run claim
taken, flipped back on needed and reserved);
`leads::tests::lead_enabled_false_launches_nothing_until_it_is_flipped_back`
(client loop: no reserve and no session while off, a launch two rounds after
it is flipped on, same loop and config); and two `leads::decide` tests.
Verification: `cargo test --locked --workspace`.

## Decisions

- Reasons kept, for information, rather than emptied: the lead status page
  (`web/mod.rs`, status from `needed`) and a person reading `lead_demand`
  still see what is waiting; `needed` is what says "launch". The cost is
  that an old client, which decides from the reasons, is stopped only by the
  reservation refusal; it then logs "the launch reservation was refused"
  each round without recording a launch or a death (`Loop::launch` returns
  before `set_current`). Reopen if old clients' log noise matters.
- The reservation refusal rather than refusing every claim: hand-run leads
  are documented as unaffected, and only the automatic launch reserves.

## Ruled out

- Winding down a lead already running when the setting is turned off: not
  asked for, and a lead mid-merge cut off is worse than one that finishes.
  It ends as it would have. Reopen if the owner wants the switch to stop
  running leads too.

## Left to do

Nothing for this task.
