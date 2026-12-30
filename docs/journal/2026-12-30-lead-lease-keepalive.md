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
  `crates/autobahn-server/tests/lead_leases.rs` sends one), and returns the
  session's current mark (`crates/autobahn-server/src/service/accounting.rs`),
  which the client keeps. Subagent streams still skip an empty call: the
  session's own call renews.
- The background recorder renews a session with no new message only while
  its transcript or one of its subagents' changed within `LEAD_QUIET_LIMIT`,
  2 hours, by file modification time (`changed_within`,
  `crates/autobahn-client/src/lead_usage.rs`). Past that its empty call is
  not sent, `lease_renewed` is false and the note says why; the loop goes
  on, and the next change starts the renewals again. A call the lead makes
  always renews, and new messages are recorded, so renew, as before.
- `LeadUsageResult` gains `lease_renewed`, the server's answer for the
  session's own call, so the tool's result says it, as the skill already
  assumed.
- A call that switches from the default session to the one holding the call
  (after `/clear`, AB-179) records the default without the empty call: that
  session is no longer in use, and renewing its lease would keep it alive.
- The timer loop moved from `Mcp::start_lead_cadence`
  (`crates/autobahn-client/src/mcp.rs`) to `lead_usage::record_on_cadence`,
  which takes the interval, the quiet bound and a callback, so a test can
  drive it. A failed recording is reported and the loop goes on.
- `lease_renewed` is also false for a session that never claimed a lease,
  as on lead-resume's first `record_lead_usage`, which comes before
  `claim_lead`; its doc comment says so.
- lead-resume "Keeping the lease" says what the client does, with its
  2-hour bound, and what the lead still does: `renew_lead` before a merge,
  `select_attempt` and `dispatch`, after a long wait, and on
  `lease_renewed: false` once claimed. "After a long wait" stays because a
  background tick drops a `lease_renewed: false` result (`mcp.rs`), so
  after the machine slept or the server was away for over 30 minutes, or
  with a client older than the plugin, nothing else tells the lead. The
  section is 508 bytes, down from 511 on main. autobahn-skills 0.4.29
  (AB-3986 takes 0.4.28). `docs/design.md` and the `record_lead_usage` tool
  description say the same.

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
`(0, false)`. For the bound:
`a_changing_subagent_transcript_keeps_the_lease_past_the_quiet_bound` (the
session's own transcript older than the bound, a subagent's touched at each
step, two and a half hours on the server's clock: renewed throughout) and
`a_session_quiet_past_the_bound_is_not_renewed_until_it_changes` (not
renewed, renewed again after a change, and expired once quiet again).
`a_switching_call_does_not_renew_the_default_sessions_lease` and
`a_failed_recording_does_not_end_the_recorder` cover the switch and the
loop. Each of the four fails with its part of the change undone (the
subagents left out of the bound, the bound always met, the switch renewing
the default, the loop returning on an error). Verification:
`cargo test --locked -p autobahn-client`.

## Decisions

- One interval for recording and renewal, not a separate 10-minute renewal
  timer beside a 30-minute recording: one timer has no second state to keep
  in step. The cost is three times what it was: each tick reads the whole
  session transcript (`read_with` reads every line; the mark only filters)
  and every subagent transcript whole, with one `lead_usage_mark` call per
  stream and one empty `record_lead_usage`. Skipping a subagent file not
  changed since the last tick was left out to keep the change small. Reopen
  if reading large transcripts every 10 minutes shows up as a cost.
- The bound is on the session's activity, not its age: the case this task
  fixes is a lead whose own transcript is still while a subagent works, and
  a working reviewer writes its own transcript. The lead chose 2 hours in
  the T2 review of 311508d (finding F1). Reopen if a lead loses its lease
  while a subagent is still working.
- An empty `record_lead_usage` rather than `renew_lead`: the client does
  not know the lease's scope, and `renew_for_usage` renews every lease the
  session holds in the project, as the recorder did before. It needs no
  server change.
- Liveness is the client process and the bound: the recorder is a task in
  the MCP process, which exits when Claude Code closes its stdin
  (`service.waiting()` in `crates/autobahn-client/src/main.rs`), so a dead
  session's lease expires 30 minutes after its last recording, and a live
  process stops renewing a session idle for 2 hours. A release or
  take-over is the server's to refuse; the client keeps recording usage
  after a refused renewal, as it did.

What the bound means:

- An attended lead whose terminal is left open: its lease is renewed for at
  most 2 hours after the last change to its transcripts, then expires 30
  minutes later. Without the bound a review saw it held after 12 simulated
  hours, and a held lease blocks every automatic lead of the project
  (`crates/autobahn-client/src/leads/decide.rs` waits on it) with nothing to
  tell the owner.
- An unattended lead that hangs, writing nothing: the same, so within 2.5
  hours another client can start or take over a lead again.
- The old session after `/clear`: its transcript no longer changes, so its
  timer stops renewing within 2 hours, even with no later call to move the
  timer (AB-179).
- A new pi session in the same client process: every call passes
  `session_id`, so `LeadCadence::follow` never stops the old session's
  timer, and the old one keeps recording while the process lives. With the
  bound, it renews the old session's lease only for 2 hours after the old
  transcript last changed; a release or take-over is refused at once.

## Ruled out

- Renewing from the client only while the session's own transcript
  changes: a lead waiting on one long background agent may write nothing
  for over 30 minutes, which is the case this task fixes. The bound looks
  at the subagents' transcripts too.
- Renewing for as long as the client process lives: an attended lead left
  open overnight blocks every automatic lead of the project, as above.
  Reopen if the bound is seen to cut a lease that a working session needed.

## Left to do

- Nothing for this task.
