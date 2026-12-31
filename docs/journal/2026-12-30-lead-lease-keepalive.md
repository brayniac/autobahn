---
status: shipped
opened: 2026-12-30
updated: 2026-12-31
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
  the latest message of its transcript or of one of its subagents' is at
  most `LEAD_QUIET_LIMIT`, 2 hours, old, by the message's own timestamp
  (`Renew::IfMessageIn`, `crates/autobahn-client/src/lead_usage.rs`). The
  transcript readers return it beside their `last`, recorded or not, so the
  check stays stateless; the subagents are now recorded before the
  session's own stream, so theirs is known when the empty call is decided.
  A message stamped after now does not count: Claude Code stamps messages
  with the clock the client reads, so a future stamp is a wrong one, and
  counting it as now would hold the lease until its date. So the value is
  not `last` but the latest message at or before now, a separate one that
  `LeadWindows::until` (`crates/autobahn-types/src/lead.rs`) keeps
  (`recent` in `record_from_mark`), so one message stamped ahead, after a
  clock step, does not hide the recent ones and let the lease lapse while
  the lead works. Past the
  bound the empty call is not sent, `lease_renewed` is false and the note
  says why; the loop goes on, and the next message starts the renewals
  again if the lease is still held. A call the lead makes always renews,
  and new messages are recorded, so renew, as before.
- `record_on_cadence` takes a clock (`now_ms` in `mcp.rs`, the server's
  manual clock in the tests) and reads `LEAD_QUIET_LIMIT` itself, so the
  bound the tests exercise is the one the MCP server runs.
- With the subagents recorded first, a server that does not answer would
  cost one retry budget per subagent (measured against a closed port with a
  3 s budget: 3.0 s with no subagents, 18.6 s with 5). A subagent call the
  server did not answer (`tracker::is_unreachable`, or an error
  `tracker::is_answered` does not call an answer, other than a result of
  the wrong shape or with no structured content, `tracker::Unstructured`)
  now stops the later subagents (`NoAnswer`, `record_one`), which are named
  in `subagent_errors`, but the session's own stream is still tried: one
  quick 502 on one subagent (not retried for `lead_usage_mark`) would
  otherwise skip the session's own row and the renewal. The call fails only
  when the session's own call is not answered either, so a dead server
  costs two retry budgets at most for each session recorded. A default
  call that switches after `/clear` (AB-179) records two sessions, the
  default and the one holding the call, so it can cost four (AB-4851). The
  next call records what was left. A
  refusal or an unreadable subagent file is still only collected in
  `subagent_errors` and does not stop the others.
- The unanswered subagent's latest message counts for the renewal when it
  is known: its messages are read from its file before `record_lead_usage`
  is sent, so a call unanswered there carries them (`NoAnswer::recent`);
  one unanswered at `lead_usage_mark` was not read and counts for nothing.
  The file shows the work whatever the server answers.
- `LeadUsageResult` gains `lease_renewed`, the server's answer for the
  session's own call, so the tool's result says it, as the skill already
  assumed.
- A call that switches from the default session to the one holding the call
  (after `/clear`, AB-179) records the default without the empty call: that
  session is no longer in use, and renewing its lease would keep it alive.
  This stops only the empty call: when the default has a message not yet
  recorded, its window is sent and the server renews its lease once, at
  most 30 minutes more, as on main, and never for a lease already lost.
- The timer loop moved from `Mcp::start_lead_cadence`
  (`crates/autobahn-client/src/mcp.rs`) to `lead_usage::record_on_cadence`,
  which takes the interval, a clock and a callback, so a test can drive
  it. A failed recording is reported and the loop goes on.
- `lease_renewed` is also false for a session that never claimed a lease,
  as on lead-resume's first `record_lead_usage`, which comes before
  `claim_lead`; its doc comment says so.
- lead-resume "Keeping the lease" says what the client does, with its
  2-hour bound, and what the lead still does: `renew_lead` before a merge,
  `select_attempt` and `dispatch`, after a long wait, and on
  `lease_renewed: false` once claimed. "After a long wait" stays because a
  background tick drops a `lease_renewed: false` result (`mcp.rs`), so
  after the machine slept or the server was away for over 30 minutes, or
  with a client older than the plugin, nothing else tells the lead. From
  its heading to "**A refused renewal", the section is 428 bytes, down from
  438 on main. autobahn-skills 0.4.29
  (AB-3986 takes 0.4.28). `docs/design.md` and the `record_lead_usage` tool
  description say the same.

Tests, in `crates/autobahn-client/tests/lead_usage.rs`, against a server on
a manual clock that the recorder also reads:

- `the_recorder_renews_a_quiet_sessions_lease_before_it_expires`: a session
  with no new message, the clock moved 10 minutes six times; the lease is
  renewed to each time plus 30 minutes and is held after an hour, and
  nothing is stored. Fails without the empty call.
- `the_recorder_renews_nothing_after_a_take_over_or_a_release`: after
  another session forces the lease over, the recorder's calls say
  `lease_renewed: false` and the holder's expiry does not move; after a
  release, the lease stays released.
- `the_recorder_runs_well_inside_the_lease`: twice the interval is under
  `LEAD_LEASE_MINUTES`.
- `a_subagents_messages_keep_the_lease_past_the_quiet_bound`: the lead's
  own message goes past the bound while a subagent writes a message every
  other 10-minute step, for two and a half hours; renewed throughout. A
  subagent's new window renews the lease by itself, so the steps between
  are the ones that need its latest message. Fails with the subagents'
  latest message at or before now (`recent`) left out.
- `a_subagents_message_in_the_future_does_not_renew`: the session's own
  message 3 hours old and a subagent's stamped 15 minutes ahead; nothing is
  renewed until its time has come. Fails with the subagent's `last` used
  in place of its `recent`.
- `a_session_quiet_past_the_bound_is_not_renewed_until_a_new_message`:
  renewed until the latest message is exactly 2 hours old, not a minute
  later even with the transcript's mtime just refreshed, renewed again after
  an appended message, expired once quiet again. It pins the bound: it fails
  with the bound at 1 hour or at 3 hours.
- `a_message_in_the_future_does_not_renew`: a recorded message stamped 15
  minutes ahead, the only one in the transcript, renews nothing until its
  time has come. Fails when a future
  stamp counts as now.
- `a_message_ahead_of_the_clock_does_not_hide_a_recent_one`: a message
  stamped 50 minutes ahead beside one 20 minutes old; renewed. Fails with
  the latest message of all compared with now.
- `an_unanswering_server_costs_two_retry_budgets_for_all_subagents`: five
  subagents against a closed port with a 2 s budget; the call ends after
  more than 3 s and under 6 s, so the session's own stream was tried after
  the first subagent. Fails when a subagent's unanswered call is only
  collected (six budgets). A server that accepts and never answers ends it
  the same way, after the tracker's 30 s connect timeout; that case is not
  in the test, for its length.
- `a_subagent_with_no_answer_still_records_the_sessions_own_stream`: of
  three subagents, the second's `lead_usage_mark` gets a 502 once; the
  session's own row is recorded and the lease renewed, the third is named
  as not tried, and the next call records the second and third, each
  window once. Fails when the unanswered call ends the recording, and when
  it does not stop the later subagents.
- `an_unanswered_subagents_messages_renew_the_lease` (AB-4851): the
  session's own message is 3 hours old, a subagent's is fresh, and that
  subagent's `record_lead_usage` gets a 502; the recorder renews the lease.
  Fails when `record_one` ignores `NoAnswer::recent`, and when
  `record_from_mark` tags the `record_lead_usage` error with `None`.
- `only_a_call_with_no_answer_is_tagged` (unit test in `lead_usage.rs`): a
  502 and a 504 are no answer; a tool error, a 404, a result of the wrong
  shape and one with no structured content are answers. Fails for the last
  one without `tracker::Unstructured`.
- `a_server_without_subagent_marks_is_refused_per_subagent` now has two
  subagents, both refused: an answered error does not stop the rest.
- `a_leads_own_call_renews_with_no_new_message`: with nothing new and a
  latest message 3 hours old, a call naming the session, a default call
  without a tool-use id and one whose call the session's transcript holds
  each renew. Fails with the lead's calls set to `Renew::No`.
- `a_switching_call_does_not_renew_the_default_sessions_lease` and
  `a_failed_recording_does_not_end_the_recorder` cover the switch and the
  loop.

That the MCP server passes the wall clock (`now_ms`) is not tested; it is
the one argument left that a test does not see.

Verification: `cargo test --locked -p autobahn-client`.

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
  a working reviewer writes messages to its own transcript. The lead chose
  2 hours in the T2 review of 311508d (finding F1). Reopen if a lead loses
  its lease while a subagent is still working.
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
  most 2 hours after the latest message in its transcripts, then expires 30
  minutes later. Without the bound a review saw it held after 12 simulated
  hours, and a held lease blocks every automatic lead of the project
  (`crates/autobahn-client/src/leads/decide.rs` waits on it) with nothing to
  tell the owner.
- An unattended lead that hangs, writing nothing: the same, so within 2.5
  hours another client can start or take over a lead again.
- The old session after `/clear`: it writes no more messages, so its
  timer stops renewing within 2 hours, even with no later call to move the
  timer (AB-179).
- A new pi session in the same client process: every call passes
  `session_id`, so `LeadCadence::follow` never stops the old session's
  timer, and the old one keeps recording while the process lives. With the
  bound, it renews the old session's lease only for 2 hours after the old
  session's latest message; a release or take-over is refused at once.

Known limits:

- A subagent whose windows the server refuses is not a sign of work: its
  error is collected and its messages do not count for the renewal. That is
  rare and fails safe, as the lease then expires as it would without the
  recorder.
- A subagent that was not tried, because an earlier one's call was not
  answered, does not count for that pass's renewal: its file is not read.
  Nor does one whose `lead_usage_mark` was not answered. If the session's
  own last message and the unanswered subagent's are past the bound, a
  later subagent's fresh message does not renew the lease that pass; the
  next pass tries it (AB-4851).

## Ruled out

- The transcripts' modification time as the sign of work (the bound as
  first written, `changed_within`, in 19f2e84): an idle interactive Claude
  Code session (2.1.358) refreshes its transcript's mtime every hour
  without writing to it. A review saw it on two sessions: mtimes exactly
  one hour apart, size and content unchanged, the latest entry hours old.
  With mtime, a lead left open holds the lease as long as its terminal is
  open. Reopen only if message timestamps prove unreliable.
- Ending the whole recording at the first subagent call the server did not
  answer (d3474d6): one quick 502 on one subagent then skipped the session's
  own row and the renewal, and a review saw two passes in a row record and
  renew nothing. Reopen if trying the session's own stream after an
  unanswered subagent is seen to cost more than the second budget.
- One retry budget for each subagent: a dead server then costs a budget per
  subagent before the session's own stream (the third review).

- Renewing from the client only while the session's own transcript
  changes: a lead waiting on one long background agent may write nothing
  for over 30 minutes, which is the case this task fixes. The bound looks
  at the subagents' transcripts too.
- Renewing for as long as the client process lives: an attended lead left
  open overnight blocks every automatic lead of the project, as above.
  Reopen if the bound is seen to cut a lease that a working session needed.

## Left to do

- Nothing for this task.
