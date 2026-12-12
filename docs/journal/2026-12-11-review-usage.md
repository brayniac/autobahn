---
status: shipped
opened: 2026-12-11
updated: 2026-12-11
task: AB-181
branch: task/ab-181
prs: []
commits: [e44804c, 199d820, 111f3f6, 568cc9f, d91d499, 276f661, d8e2388]
---
# Review usage that is hard to omit, and subagents in lead usage

## Goal

On 2026-12-11 `project_usage` showed review usage on 2 of 27 reviews, all
in one project (task AB-181's body). Four causes, from the task:

1. `review_attempt`'s `usage` was optional, and the delegate skill's step
   telling the lead to call `subagent_usage` and pass the result was
   skipped on every review recorded that day.
2. Some reviews have no attempt (a re-review after the lead's own fixes, a
   release PR's pre-merge review, an infra pin PR), so no usage was
   recorded for them anywhere.
3. One reviewer agent reviews several rounds through `SendMessage`, and
   `subagent_usage` returns the whole transcript, so passing it on every
   round counts earlier rounds again.
4. `record_lead_usage` read only the session's own transcript. Confirmed in
   `crates/autobahn-client/src/lead_usage.rs` before this change:
   `find_session_transcript` returns only `<session id>.jsonl`, and
   `LeadWindows::feed` in `crates/autobahn-types/src/lead.rs` skipped
   `isSidechain: true` lines. The 2026-12-10 entry
   ([2026-12-10-lead-usage.md](2026-12-10-lead-usage.md)) ruled subagents
   out on purpose, to avoid counting a reviewer on its review and again as
   lead usage; its reopen condition was "if reviews stop recording their
   own usage", which cause 1 meets.

## What changed

- `crates/autobahn-types/src/lead.rs`: `LeadWindows::subagent` reads a
  subagent transcript (every line `isSidechain: true`; checked on a
  2.1.x transcript in the dispatching profile on 2026-12-11).
  `NewLeadUsage` and `LeadMark` gain `agent_id`; `LeadMark` gains
  `review_mark`; `ReviewUsageWindow`; `sum_windows`.
- Migration `0016_subagent_usage.sql`: `lead_usage.agent_id` (in the
  unique index), and `reviews.usage_session_id`, `usage_agent_id`,
  `usage_started_at`, `usage_ended_at`.
- Server: `stream_mark` in `crates/autobahn-server/src/service/accounting.rs`
  keeps one mark per (session, agent): for a subagent, the later of its
  latest lead window and its latest review window. `review_attempt` in
  `crates/autobahn-server/src/service/training.rs` accepts `usage_window`
  and `usage_omitted`, refuses a window at or before the agent's previous
  review, refuses while an agent lead window ends after the window's end,
  and deletes the agent's lead windows inside it in the same transaction.
- Client: `record_lead_usage` records each
  `<session>/subagents/agent-*.jsonl` after its own mark
  (`subagent_transcripts`, `record_stream`). A new client tool
  `review_attempt` (`crates/autobahn-client/src/review_usage.rs`) takes
  `reviewer_agent_id` and computes the usage since the agent's
  `review_mark`.
- Skills (autobahn-skills 0.4.11), docs/design.md ("Review usage",
  "Lead-session usage"), CHANGELOG.
- After review (276f661): the client's MCP instructions
  (`crates/autobahn-client/src/mcp.rs`, `DISPATCH_GUIDANCE`) and the
  unreviewed-jobs notice (`crates/autobahn-client/src/notices.rs`) point at
  the client's `review_attempt` with `reviewer_agent_id`, and name the
  server tool only for a reviewer that is not a Claude Code subagent. The
  server's straddle refusal for both stream kinds ends with
  `autobahn_types::lead::MARK_STRADDLE`, which `lead_usage.rs` matches; it
  matched only "overlaps session" before, so a subagent's race was never
  retried. The client refuses a subagent mark without `agent_id` (a server
  older than 0016) in both `record_lead_usage` (as a `subagent_errors`
  entry) and `review_attempt`. The server refuses `usage_window` from a held
  actor.

## Decisions

- Change item 1 option: a client `review_attempt` rather than making the
  server's `usage` required. The server tool is also used by reviewers
  that are not Claude Code subagents (Codex, a person), which cannot supply
  a transcript. The client refuses a call with none of
  `reviewer_agent_id`, `usage` or `no_usage_reason`, so omitting usage takes
  a typed reason, kept in the `attempt_reviewed` event as `usage_omitted`.
  The server's tool still accepts a review with no usage. Reopen (make the
  server refuse it) if reviews keep arriving through the server tool
  without usage.
- The per-agent mark lives on the server, as the lead-session marks do,
  not in a client file. Two machines or two client processes then agree on
  it, and the review and the lead recording that race for the same messages
  are settled in one transaction.
- A message is counted once, on the review if a review covers it, else as
  lead usage. A review takes the agent's messages after its previous review,
  whether or not the 30-minute lead timer recorded them first; it deletes
  those lead windows. This breaks the AB-151 rule that rows are never
  replaced, for subagent rows only. The alternative, a review taking only
  what the lead timer had not yet recorded, would give a review only the
  part of its round after the last timer tick: reviews take tens of minutes
  and the timer fires every 30, so most reviews would lose part of their
  usage to lead usage.
- No lead window can start before an agent's last review and end after it:
  the agent's lead mark includes its review windows, so lead windows
  recorded after a review start after it, and a review deletes every lead
  window after the previous review that ends within it. The server still
  refuses a review window that a lead window ends after (a lead recording
  that read the transcript after the review did), and the client reads
  again.
- A review whose agent has no message after its review mark is refused by
  the client, not recorded with zero usage: it means the wrong agent id, or
  a review already recorded.
- The `review_attempt` DELETE of an agent's lead windows is not filtered
  by project, on purpose. The marks are per (session, agent) across
  projects, so a message is counted once across projects; filtering the
  delete by project would leave a lead window the timer recorded under
  another project alongside the review that covers the same messages,
  counting them twice. The usage moves to the review's project, which is
  the project of the task reviewed. Reopen if lead usage must stay in the
  project it was first recorded for; that needs a per-project mark.
- A held actor passes `usage_window` like any actor, but its review is
  refused when the window would delete lead windows of the agent (AB-182,
  `review_attempt` in `crates/autobahn-server/src/service/training.rs`).
  A held actor cannot record lead usage (`refuse_held_project_write` in
  `record_lead_usage`), so it cannot remove any. Skipping the DELETE for a
  held actor instead would count those messages on both the review and
  the lead windows. A held lead's own session has no lead windows, since
  its `record_lead_usage` is refused, so the refusal fires only when a
  trusted actor recorded that session's agent. The first version refused
  `usage_window` from a held actor outright, so a held lead could not use
  the client tool with `reviewer_agent_id`. Reopen if held leads hit the
  refusal in practice; skipping the DELETE and accepting the double count
  is the alternative.
- Back-fill (item 3): by lead usage, not by adding usage to existing
  reviews. A past review records no agent id, so matching a transcript to a
  review would rest on the agent's `description` in `agent-*.meta.json`
  ("Review AB-178 change"), which is free text. Lead usage needs no
  matching: calling `record_lead_usage` with a past session's
  `session_id` reads that session's subagents with no mark and records them
  all, attributed to tasks by the lease-interval rule. The cost is that
  past reviews keep `with_usage = 0` and their reviewers' usage appears as
  (attributed) lead usage. The back-fill is not run by this change: the
  client refuses `record_lead_usage` in a dispatched worker, and writing to
  the production tracker is the lead's call. The sessions behind the 2
  reviews that already have usage would count those 2 reviewers twice;
  skip those sessions, or accept the double count.

## Ruled out

- A client fallback that resends a held actor's refused review with
  `usage` and no `usage_window` (f8671b2, removed in AB-182). A review
  without a window stores no `usage_ended_at`, so the agent's review mark
  never moves and every held review counts the transcript from the start:
  a review of 10 tokens, a retry recording a duplicate 10, then a second
  round of 410, so 430 tokens over 3 reviews for 410 real tokens.
- Making `usage` required on the server's `review_attempt`: see Decisions.
- Keeping the per-agent mark in a client state file: two processes could
  disagree, and the race with lead recording could not be settled in one
  transaction.
- Treating a subagent as its own `session_id` in `lead_usage` instead of
  adding `agent_id`: `project_usage.lead.sessions` would count every
  subagent as a session, and the "recorded by another user" check is per
  session.

## Limits

- Only Claude Code subagents on the machine the lead runs on. A reviewer
  agent started by another session or machine needs `reviewer_session_id`
  or `usage`.
- A review recorded through the server tool directly, without a window,
  does not move the agent's marks, so its reviewer is also counted as lead
  usage.
- If a `review_attempt` call's response is lost and the tracker client
  resends it, the resend is refused as overlapping the agent's last review,
  the client reads again, finds no new message and returns an error, though
  the review was recorded. The error says to check `list_attempts` for a
  review already recorded and to use `no_usage_reason` only if there is
  none; following `no_usage_reason` first would record a second review of
  the same attempt.
- A subagent of a subagent: I don't know where Claude Code writes its
  transcript. Only files directly in `<session>/subagents/` are read.
- Each recording makes two server calls per subagent with new messages
  and one per subagent without (the mark). 20 subagent transcripts were
  under the one lead session in this repository's profile directory on
  2026-12-11.

## Verification

- New tests:
  - `a_second_review_by_the_same_agent_gets_only_the_usage_after_the_first`
    and `lead_usage_counts_subagents_except_windows_recorded_on_a_review`
    in `crates/autobahn-client/tests/review_usage.rs` (end to end, real
    server, temp profile).
  - `a_review_window_takes_the_agents_lead_windows_and_moves_its_mark` in
    `crates/autobahn-server/tests/lead_usage.rs`.
  - `a_subagent_transcript_counts_its_sidechain_lines` in
    `crates/autobahn-types/src/lead.rs`.
- Mutations, each applied alone and reverted (on 199d820):
  - Review reads from no mark (`since = None`) fails the second-review
    test.
  - `record_lead_usage` skips subagents fails the lead-usage test.
  - The review keeps the lead windows it covers (`AND 0` in the DELETE)
    fails the lead-usage test.
  - The agent's mark ignores review windows fails the lead-usage test.
  - `LeadWindows::subagent` skips sidechain lines fails both client tests
    and the types test.
  - No refusal of a lead window ending after the review window, no refusal
    of a window overlapping the previous review, and the session's own mark
    counting agent rows each fail the server test.
- After review, new tests, each mutation applied alone and reverted (on
  276f661):
  - `a_subagent_recording_that_races_another_reads_again_from_the_new_mark`
    (`crates/autobahn-client/tests/lead_usage.rs`): `STRADDLE` set back to
    "overlaps session" fails it.
  - `a_server_without_subagent_marks_is_refused_per_subagent` (same file;
    emulates a pre-0016 server by removing `agent_id` from the
    `lead_usage_mark` request): removing the `refuse_old_server` call in
    `record_from_mark` fails it.
  - `a_held_actor_cannot_pass_a_usage_window`
    (`crates/autobahn-server/tests/lead_usage.rs`): `if false &&` on the
    held check in `review_attempt` fails it.
