---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-4334
branch: task/ab-4334
prs: []
---
# A lead that suspended after its lease expired is reaped on the next poll

## Goal

AB-4334 (owner request, 2026-12-29) reports two effects of one incident.
An unattended lead lost its lead lease to expiry during a 46-minute code
review, because a lead waiting on a subagent makes no tracker calls. It
then finished, wrote its handoff and ended its turn, but its `release_lead`
was refused as the lease had expired. The leads service then counted the
slot occupied for over 20 minutes while a successor had demand. The task
cites the incident; the numbers are from its body, not from the tree.

The first half, keeping a waiting lead's lease, shipped in AB-4294
(`0bb54451`, [the keepalive entry](2026-12-30-lead-lease-keepalive.md)):
the client's background recorder renews it every 10 minutes while the
session's or a subagent's latest message is at most 2 hours old. What was
left is the slot, and the decision on whether the service renews too.

## What was found

`Loop::watch` (`crates/autobahn-client/src/leads/mod.rs`) already exits a
session on the first poll that sees it idle at its prompt after it
released its lease, and reaps it on the poll after `/exit` ends the CLI
(`an_idle_lead_is_wound_down_and_a_released_one_is_exited` in
`crates/autobahn-client/src/leads/tests.rs`). Its only sign of a clean end
was the release (`released_by`). A lead whose release was refused never
showed one, so it was handled as a lead that had not suspended. It was
wound down after `idle_minutes` (30) idle at its prompt and killed
`suspend_grace_minutes` (15) after the suspend instruction, as a death,
because its repeated release was refused as well. That is the window the
task saw.

## What shipped

- `watch`: a session that is idle at its prompt, converted its
  reservation and did not release its lease, and whose lease expired with
  nobody holding it since (`lease_expired_at`: `lead_lease` is empty and
  `last_end` is an expiry of this session), is checked for a
  `handoffs/lead-*` doc version written during the session
  (`handoff_written`, the AB-3818 check). With one written at or after the
  expiry (both server times, whole seconds), the client types `/exit` on
  that poll and records `Current.lost_lease_exit_ms`
  (`crates/autobahn-client/src/leads/state.rs`, serde-default). From then
  on the released branch follows it: the pane's end is reaped on the next
  poll, and a session still running `suspend_grace_minutes` after the
  `/exit` is killed. While the server reports a lease past its expiry that
  its sweep has not cleared (`expired_lease`), nothing is concluded:
  `last_end` is then still the end before it, which can be an older expiry
  of this session.
- `watch`: if `lead_lease` names the session again after that `/exit`,
  `lost_lease_exit_ms` and `exit_sent_ms` are cleared and it is watched
  as a lead again.
- `finish`: such a session is classified as a release is. It is clean
  when its exit status is 0 (or it was killed), the doc was written and
  its usage recorded. So is a converted session whose lease expired and
  that wrote its doc at or after the expiry but whose CLI ended before a
  poll typed `/exit`. Its end is dated the second after the doc, its last
  act, as for a lead that suspended only when nudged, so `min_gap_minutes`
  and the `ready_dispatch` filter count from there.
- `docs/design.md`, "Lead sessions in tmux": the watch bullet and the
  clean classification.

Tests in `crates/autobahn-client/src/leads/tests.rs`:

- `a_released_lead_is_reaped_on_the_next_poll_and_succeeded` and
  `a_lead_whose_lease_expired_is_reaped_on_its_suspend_doc_and_succeeded`
  share `a_clean_end_is_reaped_on_the_next_poll`: a lead busy for 40
  minutes, whose lease expires in the second case, while a review arrives.
  It suspends and sits at its prompt. `/exit` is typed on the first poll
  that sees it idle, with no wind-down. The dead pane is reaped on the next
  poll and classified clean, and the review launches the successor once
  `min_gap_minutes` has passed (`relaunched_after_the_cooldown`). Before
  the change, the second case fails: nothing is typed.
- `an_idle_lead_with_a_lost_lease_and_no_doc_keeps_the_idle_rule_and_the_grace`:
  no doc, so the suspend instruction after `idle_minutes` and a kill as a
  death `suspend_grace_minutes` later.
- `a_wound_down_lead_with_a_lost_lease_is_exited_on_its_doc`: the same lead
  writes its doc when told to, and is exited on it and ended clean.
- `a_lead_holding_its_lease_is_not_exited_on_a_doc_alone`: a doc and an
  idle prompt with the lease held is left to the idle rule.
- `a_lost_lease_lead_still_running_after_exit_is_killed_after_the_grace`:
  `/exit` typed once, a kill 15 minutes later, still clean.

Round 2 (a review found that round 1 typed `/exit` into a lead still at
work, after a takeover or on a doc written early in the day):

- `a_doc_written_before_the_expiry_does_not_exit_the_lead`: a doc, an
  hour of work, the lease expires, an idle prompt with a background agent:
  nothing typed.
- `a_lead_taken_over_is_not_exited_on_the_other_sessions_doc`: another
  session holds the lease and writes a doc: nothing typed, and the CLI's
  later exit with status 0 is a death.
- `a_failed_demand_read_does_not_exit_a_lead_with_a_doc` and
  `a_failed_doc_list_does_not_exit_a_lead_whose_lease_expired`: a failed
  read is not taken as an expiry or as a doc.
- `an_unconverted_session_is_not_exited_on_a_doc`: an expired reservation
  and a doc: nothing typed, and the convert kill is a death.
- `a_lead_that_reclaims_after_exit_is_watched_again`: 20 busy minutes after
  the reclaim, the session is still there.
- `an_exit_before_the_poll_with_a_doc_after_the_expiry_is_clean` and
  `..._before_the_expiry_is_a_death`: the CLI exits 0 before any poll.
- `a_restart_between_exit_and_reap_still_ends_clean`: a new loop after the
  `/exit`, with the server down for one round.

Round 3 (the review of round 2 typed `/exit` into a working lead in the up
to 60 seconds before the sweep records an expiry, when `last_end` was an
older expiry of the same session):

- `a_second_expiry_not_swept_yet_does_not_exit_the_lead`: an expiry, a
  reclaim, a doc written while the lease is held, a second expiry.
- `another_sessions_expiry_not_swept_yet_does_not_exit_the_lead`: another
  session claimed after the expiry, wrote its doc and let its lease run
  out.

Verification:

- `cargo test --locked -p autobahn-client --lib leads::`: 200 passed. With
  the new branch of `watch` disabled, three of the new tests fail (the
  lost-lease reap, the wound-down lead exited on its doc, the kill after
  `/exit`).
- `cargo test --locked --workspace --no-fail-fast`, on a machine at load
  average about 100: the leads tests and the rest passed, and 17 tests
  outside the leads code failed in `tests/dispatch.rs`,
  `tests/sandbox_run.rs`, `tests/supervisor.rs` and researcher's
  `tests/write.rs`. Run again alone, 13 passed. Four failed again:
  `exit_status_and_signals_pass_through` (exit 143 where 9 was expected),
  `a_serve_that_never_answers_fails_the_write_after_retry_for` (a time
  bound, 2.36 s), `a_supervisor_stuck_in_finishing_is_killed_at_its_limit`
  and `only_known_engines_are_stopped_while_the_job_runs`. This change
  does not touch their code. They were not run on the base commit.
- `.autobahn/pre-handoff`: ok.

Round 2 verification:

- `cargo test --locked -p autobahn-client --lib leads::`: 209 passed.
- Ten mutants of `mod.rs`, each run against the leads tests, and each
  killed by a new test: a failed demand read taken as an expiry; a failed
  `list_docs` taken as a doc; the `converted` condition dropped, in
  `watch` and in `finish`; `finish` with every session suspended; the
  reclaim rule removed; the `finish` expiry rule removed; the doc's
  expiry bound removed, in `watch` and in `finish`; a lease held by
  another session taken as not held.

Round 3 verification:

- `cargo test --locked -p autobahn-client --lib leads::`: 211 passed. With
  the `expired_lease` condition removed, both new tests fail.

## Decisions

- **The leads service does not renew the lead lease.** The recorder AB-4294
  added already renews while a turn waits, and it runs in the session's own
  MCP process, so it stops when the service reaps or kills the session. It
  is bounded by the session's message activity, which a review required
  (renewing for as long as the process lives held an idle lead's lease
  without limit; see the keepalive entry's Ruled out). A service renewal
  would need the same bound, so it would read the same transcripts and
  reach the same answer. It would also be a second renewer whose stop on
  reap, kill and suspend-grace kill must be kept in step with the loop.
  The server would accept it: `renew_lead` checks the session id and the
  person, not the token (`held_by`,
  `crates/autobahn-server/src/service/leads.rs`), so the session's own
  release would not be refused as a holder mismatch. That is not why it
  was left out. Reopen if a lead loses its lease while its transcripts
  show work inside the recorder's bound, or if the service launches a lead
  CLI that does not run the client's recorder.
- **The expired-lease end needs the doc, the idle prompt, an expiry of
  this session's lease that nobody holds since, and a doc not older than
  the expiry.** The doc is the AB-3818 ground truth for a suspend. An idle
  prompt is where a suspended lead ends up, and it is what `/exit` needs.
  A session that holds its lease is not exited on the doc alone: a lead
  waiting on a background subagent sits at its prompt, and its lease is
  what says it is still at work. AB-3818 assumes the running lead is the
  only writer of lead handoff docs during its session; that does not hold
  after a takeover, when the other session writes them too, so a lead
  taken over falls back to the idle rule. A doc from before the expiry
  says nothing about a suspend: a lead may write the day's doc early and
  work on. Round 1 used "lost" (expired or taken over) and any doc of the
  session; the review reproduced both faults. Reopen if a lead is seen
  holding its lease at its prompt after writing its suspend doc, or if a
  taken-over lead is seen holding its slot after it suspended.
  One limit stays: a lead that writes a doc after the expiry and then waits
  at its prompt for a background agent is exited, and that agent's
  unreported findings are lost. A released session is treated the same way,
  and no signal tells the two apart; a lead that lost its lease is told to
  write its handoff and stop.
- **Recorded usage is not a sign of a suspend.** Since AB-4294 the
  recorder writes a usage mark for any lead that runs about 10 minutes, so
  the mark is required for a clean end but says nothing about whether the
  lead suspended. Reopen if the recorder stops marking running sessions.
- **Clean, not a death.** The lead did suspend: it wrote the doc and
  recorded its usage, and only the release failed, because of the lease.
  Counting a death would move a working lead towards the keeps-dying
  question. Reopen if a lead classified clean this way is found not to
  have suspended (its doc lists no state for the next lead).

## Ruled out

- A longer lease: it only moves the threshold, since reviews run past an
  hour (the task). Reopen if the recorder's renewal is removed.
- Telling leads to renew between review chunks: it relies on prompt
  compliance and fails on the longest reviews (the task). Reopen if the
  recorder cannot run in some lead CLI.
- Reaping an idle session on the doc alone, whatever the lease says: see
  Decisions. Reopen if the server gains a signal that a lead ended its
  last turn on a suspend (for example a release accepted after expiry).

## Left to do

- Nothing for this task.
