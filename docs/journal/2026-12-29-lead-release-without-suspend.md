---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3818
branch: task/ab-3818
prs: []
---
# A released lead lease with no suspend handoff is not exited

## Goal

Close a gap in the design of unattended lead sessions. The design
(`plugins/autobahn-skills/skills/lead-resume/references/unattended.md`)
assumes `release_lead` happens only after lead-suspend, and nothing
enforced it: a lead that released its lease without writing the suspend
doc would have been `/exit`ed by the client, and the state only the doc
carries (jobs in flight and what to check in their reviews, held task
leases, answers not yet applied) would have been lost with the CLI.
AB-3818 asks the client to refuse the exit until the doc exists, and the
skills to say so.

The task was reported from an incident that the session transcripts and
the service journal did not bear out: every lead that released its lease
had suspended and named its doc, and one other session died without
releasing. No lead is known to have released without a doc.
This change is hardening, not the fix of an observed failure.

## What shipped

Commits d1543f9 (client enforcement), 8459c8b (docs and skills) and the
review-fix commit after them on this branch.

- `crates/autobahn-client/src/leads/mod.rs`: before typing `/exit` into a
  released session, `watch` requires the suspend handoff: the release
  named a `handoff_path` (`handed_off`), or `Loop::handoff_written` finds
  a `handoffs/lead-YYYY-MM-DD` doc version written at or after the
  session's start. Otherwise it types the suspend instruction (the
  idle-wind-down text) once, and kills the session
  `suspend_grace_minutes` after the nudge if the doc never appears, the
  kill reason naming the missing doc (it reaches the service journal via
  the round's `did` lines and the "died (...)" classification line). After
  the nudge, the twice-the-grace deadline for a session that is never idle
  counts from the nudge rather than the release, so a lead nudged late is
  not killed while it writes the doc. The clean classification in `finish`
  falls back to the same doc check, so a lead that suspends only when
  nudged still ends clean; its clean end is dated the second after the
  doc (or the release, if later), because the server dates the doc's
  `ready_dispatch` reasons from the doc version and a reason of the end's
  own second counts (`effective_reasons` in
  `crates/autobahn-client/src/leads/decide.rs`). The filtering half of
  this is superseded: AB-3981 filters demand against the session's
  launch, so the doc's own dispatches relaunch past `min_gap_minutes`;
  the dating stays, for the gap
  ([2026-12-29-demand-filter-session-start](2026-12-29-demand-filter-session-start.md)).
- `crates/autobahn-client/src/leads/server.rs`:
  `LeadServer::lead_handoffs` over `list_docs`, filtered by a client copy
  of the server's `is_lead_handoff_path`
  (`crates/autobahn-server/src/service/lead_demand.rs`).
- `crates/autobahn-client/src/leads/state.rs`: `Current.suspend_nudge_ms`
  (serde-default, so a running service's state files load across the
  upgrade); `crates/autobahn-client/src/leads/cli.rs`: `leads list` marks
  the session "released its lease with no handoffs/lead-* doc written,
  nudged to suspend at ...".
- Skills (au 0.4.23): unattended.md ("When to stop") and lead-suspend
  (step 5) state that releasing before the doc is an error the client
  enforces, and that in-flight dispatched jobs belong in the doc's "Jobs
  running" section; `crates/autobahn-client/tests/skill.rs` asserts the
  statements.
- docs/design.md "Lead sessions in tmux": the watch bullet and the clean
  classification.

## Decisions

- **The doc is the ground truth, read with `list_docs`, not only
  `release_lead`'s `handoff_path`.** The stored path is self-reported,
  and a repeated `release_lead` returns the stored release without
  updating it (`crates/autobahn-server/src/service/leads.rs`,
  `release_lead`), so a lead nudged after an empty release could never
  turn the demand's view green. `list_docs` also makes the check
  client-only: it works against the deployed 0.1.36 server, which already
  serves it. The demand's `handoff_path` is kept as the fast path (no
  extra call when the lead suspended properly).
- **The doc check runs only when the pane is idle or the nudge was
  already sent**, so a released-but-busy session does not cost a
  `list_docs` per round; the pre-existing twice-the-grace kill still
  bounds that state (`watch` in `crates/autobahn-client/src/leads/mod.rs`).
- **A `list_docs` failure skips the pass** (logged), like the loop's
  other server errors; the grace countdown starts only at the nudge, so a
  flaky server cannot shorten it. But a failure that lasts twice the grace
  past the release (or the nudge) ends the session with a reason saying
  the check failed, so a released session cannot hold the project
  forever.
- **A nudged-then-suspended end is clean, not a death**: the suspend did
  happen (doc written, usage recorded), and counting it a death would
  march a recovering lead toward the keeps-dying owner question.
- **The doc check accepts any `handoffs/lead-*` version written during
  the session**, not one by this session's actor specifically:
  `list_docs` names only the current version's author, and on an
  unattended client the running lead is the only writer of lead handoffs
  during its session. The task allowed the looser "this day, by this
  actor" form.

## Ruled out

- **A server-side refusal (or advisory) at `release_lead` time**: the
  deployed server is 0.1.36 and the task wants the fix to work against
  it; a server check is a separate follow-up if wanted. Reopen when a
  server release can assume clients pass `handoff_path` and the fleet is
  on it.
- **Treating `last_release.handoff_path` alone as the check**: see
  Decisions; it cannot see a doc written after the release.

## Verification

- `cargo test --locked -p autobahn-client --lib leads::`: 86 passed, among
  them
  `a_release_with_no_suspend_handoff_is_nudged_not_exited_and_exits_once_the_doc_exists`,
  `a_nudged_lead_that_never_writes_the_doc_is_killed_after_the_grace`
  (the kill line names `handoffs/lead-*`),
  `a_release_that_names_no_doc_but_wrote_one_is_exited_and_clean`,
  `a_lead_handoff_from_before_the_session_does_not_count_as_its_suspend_doc`,
  `a_lead_nudged_late_is_not_killed_while_it_writes_the_doc`,
  `a_busy_nudged_lead_that_never_writes_the_doc_is_killed_after_the_grace`,
  `a_released_lead_whose_doc_check_keeps_failing_is_killed_after_twice_the_grace`,
  `a_nudged_leads_own_dispatches_do_not_launch_another_lead` and
  `the_leads_listing_shows_a_nudged_session`. Each of the review-fix
  tests was seen to fail with its fix reverted.
- `cargo test --locked --no-fail-fast -p autobahn-client` on a heavily
  loaded machine: two tests outside this change failed.
  `a_dispatched_worker_gets_no_notices_and_consumes_none` passed when run
  alone; `a_process_that_exits_after_the_last_scan_is_not_reported_left_running`
  also failed alone, and can count processes of other checkouts' test runs
  (AB-3757).

## Left to do

- A server-side advisory or refusal at `release_lead` when no
  `handoff_path` is passed (see Ruled out).
