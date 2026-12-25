---
status: shipped
opened: 2026-12-25
updated: 2026-12-25
task: AB-2510
branch: task/ab-2510
prs: []
commits: [0a40c61, 2144e5c, eb8c58c]
---
# A lead lease per project: claim_lead, renew_lead, release_lead

## Goal

Stop two lead sessions on one project from both reviewing, merging and
dispatching. Automatic leads launched by the client (AB-2513) need a shared
lock that a hand-run lead also respects. Design: AB project doc
`design/lead-sessions-in-tmux` (version 8), section 2 ("At most one lead per
project"), section 4 (clean suspend reads the release) and section 7
("Matching", the launch reservation).

## What changed

- Migration `0028_lead_leases.sql`: table `lead_leases`, one row per
  (project, scope), scope `''` for the whole project. The row holds the live
  holder (actor, session, client, `reserved`, since, expiry) and the last
  release (actor, session, time, handoff path and version).
- `crates/autobahn-server/src/service/leads.rs`: `claim_lead` (with
  `client`, `force`, `reserve`), `renew_lead`, `release_lead`,
  `lead_lease` (read, for AB-2511) and `sweep_expired_lead_leases`;
  `renew_for_usage`, called from `record_lead_usage` in
  `service/accounting.rs`. `check_client_capable` is the empty hook for
  AB-2531.
- MCP tools `claim_lead`, `renew_lead`, `release_lead` (`src/mcp.rs`); HTTP
  `POST /api/projects/{key}/lead/{claim,renew,release}` (`src/api.rs`).
- Events `lead_claimed`, `lead_released`, `lead_expired`, `lead_forced`,
  added to `CATCH_UP_KINDS` (`service/attention.rs`).
- The 60 s sweep loop in `src/main.rs` also sweeps lead leases.
- `merge_project` deletes the source's lead lease rows
  (`service/merge.rs`).
- docs/design.md "Lead leases" and the merge table.

## Decisions

- Scope stored as `''`, not NULL, so `(project_id, scope)` is the primary
  key; the API shows it as absent. Reason: SQLite treats NULLs as distinct
  in a unique key.
- One row per (project, scope) carrying both the holder and the last
  release, rather than a lease table plus a release table. `lead_demand`
  reads both in one row.
- "Same session" is the same session id and the same user, not the same
  actor: the client's service token takes the reservation and the lead's
  Claude Code token converts it (design section 7). Reopen if one user's
  agents need to be kept apart.
- A force takeover records only `lead_forced` (with `forced_over`), not
  also `lead_claimed`.
- `reserve` needs `client`: a reservation is a launching client's, and
  AB-2531's capability check is on `client`.
- A reservation is not renewed (`renew_lead` refuses it,
  `record_lead_usage` skips it), so a failed launch frees the project
  within 5 minutes.
- Releasing a reservation does not overwrite the last release: the last
  release is the last lead's handoff, which `lead_demand` and the clean
  suspend check (design section 4) read.
- A repeated `release_lead` by the session that released returns the stored
  release, so an interrupted call can be repeated.
- Held actors and job workers cannot claim: a lead needs a trusted actor.
- Renewals record no event, as `lease_renewed` is left out of `catch_up`.

## Ruled out

- Reusing the `tasks` lease columns with a pseudo-task per project: a lease
  per scope and the last release do not fit a task row, and a pseudo-task
  would show in every task list. Reopen if leases are needed on other
  objects too.

## Verification

`cargo test -p autobahn-server --test lead_leases`: 11 tests, all pass
(claim and refusal naming holder and client, force with `forced_over`,
renewal by the loser refused, 30-minute expiry, `record_lead_usage`
renewal, last release, reservation conversion and 5-minute expiry, scoped
and unscoped independence, held actor refused, and the MCP tools and HTTP
routes through a real server). `cargo test -p
autobahn-server` passes.

## Left to do

- AB-2511: `lead_demand` returns `lead_lease` and `last_release` (the
  `lead_lease` service read is there for it).
- AB-2531: the capability check in `check_client_capable`.
- AB-2512: skills call `claim_lead` in lead-resume step 0 and
  `release_lead` last in lead-suspend.
- No autobahn-client tool wraps these calls yet; a lead calls the server's
  tools.
