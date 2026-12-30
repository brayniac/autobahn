---
status: shipped
opened: 2026-12-30
updated: 2026-12-30
task: AB-4294
branch: task/ab-4294
prs: []
---
# The lead-usage recorder keeps a waiting lead's lease

## Goal

On 2026-12-29 an unattended lead lost its lead lease while it waited for a
background reviewer (the task cites handoffs/lead-2026-12-29, version 3). A
background subagent ends the lead's turn, so the lead calls nothing, not
`renew_lead` either, until the reviewer reports, and a review can take over
an hour. The client's background recorder of `record_lead_usage` renews the
lease as a side effect (`renew_for_usage`,
`crates/autobahn-server/src/service/leads.rs`; see
[the lead lease entry](2026-12-25-lead-lease.md)), but two things kept it
from doing so in time:

- it ran every 30 minutes (`LEAD_USAGE_INTERVAL`,
  `crates/autobahn-client/src/lead_usage.rs`), the lease's own length;
- a recording with no new message sent nothing to the server
  (`record_from_mark` skipped the call when it read no window), so it
  renewed nothing. A lead waiting on a reviewer writes no message itself.

## What shipped

- `LEAD_USAGE_INTERVAL` is 10 minutes, so one failed recording still leaves
  a renewal before the lease expires.
- The session's own recording always calls the server's
  `record_lead_usage`; with nothing new it sends no window. The server
  already accepted an empty list, stores nothing for it and renews the lease
  (`record_lead_usage_renews_the_sessions_lease` in
  `crates/autobahn-server/tests/lead_leases.rs` sends one). The client keeps
  the mark it read, as the server returns none for an empty call.
  Subagent streams still skip an empty call: the session's own call renews.
- `LeadUsageResult` gains `lease_renewed`, the server's answer for the
  session's own call, so the tool's result says it, as the skill already
  assumed.
- A call that switches from the default session to the one holding the call
  (after `/clear`, AB-179) records the default without the empty call: that
  session is no longer in use, and renewing its lease would keep it alive.
- The timer loop moved from `Mcp::start_lead_cadence`
  (`crates/autobahn-client/src/mcp.rs`) to `lead_usage::record_on_cadence`,
  which takes the interval and a callback, so a test can drive it.
- lead-resume "Keeping the lease" says what the client does and what the
  lead still does (`renew_lead` before a merge, `select_attempt` and
  `dispatch`, and on `lease_renewed: false`); the step to renew after a wait
  of over 20 minutes is gone. The section is 392 bytes, down from 414.
  autobahn-skills 0.4.29 (AB-3986 takes 0.4.28). `docs/design.md` says the
  same.

Tests, in `crates/autobahn-client/tests/lead_usage.rs`, against a server on
a manual clock:
`the_recorder_renews_a_quiet_sessions_lease_before_it_expires` (a session
with no new message, the clock moved 10 minutes six times: the lease is
renewed to each time plus 30 minutes and is held after an hour; nothing is
stored), `the_recorder_renews_nothing_after_a_take_over_or_a_release`
(after another session forces the lease over, the recorder's calls say
`lease_renewed: false` and the holder's expiry does not move; after the
session releases it, the lease stays released), and
`the_recorder_runs_well_inside_the_lease` (twice the interval is under
`LEAD_LEASE_MINUTES`). With the empty call removed, the first two fail with
`(0, false)`. Verification: `cargo test --locked -p autobahn-client`.

## Decisions

- One interval for recording and renewal, not a separate 10-minute renewal
  timer beside a 30-minute recording: a recording with nothing new is now
  one `lead_usage_mark` and one empty `record_lead_usage` after reading the
  transcript from its mark, and one timer has no second state to keep in
  step. Reopen if reading large transcripts every 10 minutes shows up as a
  cost.
- An empty `record_lead_usage` rather than `renew_lead`: the client does
  not know the lease's scope, and `renew_for_usage` renews every lease the
  session holds in the project, as the recorder did before. It needs no
  server change.
- Liveness is the client process: the recorder is a task in the MCP
  process, which exits when Claude Code closes its stdin
  (`service.waiting()` in `crates/autobahn-client/src/main.rs`), so a dead
  session's lease expires 30 minutes after its last recording. A release or
  take-over is the server's to refuse; the client keeps recording usage
  after a refused renewal, as it did.

## Ruled out

- Renewing from the client only while the transcript changes: a lead
  waiting on one long background agent may write nothing for over 30
  minutes, which is the case this task fixes. Reopen if a live client
  process is seen holding a lease for a session that has ended.

## Left to do

- After `/clear` with no later `record_lead_usage` call, the old session's
  timer keeps renewing the old session's lease while the process lives, as
  the client cannot tell the old session ended. The next call without a
  session id moves the timer (AB-179). Not seen in practice.
