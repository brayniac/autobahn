---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3981
branch: task/ab-3981
prs: []
---
# A demand reason that predates a clean end no longer stalls the project

## Goal

Stop the leads loop from filtering a demand reason forever when it arose
while the previous lead ran but before that lead's clean end.
`effective_reasons` (`crates/autobahn-client/src/leads/decide.rs`) dropped
any reason whose `since` predated the last clean end, presuming a cleanly
ended lead handled everything pending when it suspended. A suspend takes
minutes (handoff doc, lease release), so a reason arriving between the
lead's last demand check and its end was never seen yet filtered on every
later pass. Found on a watched project: an owner answered a question 48
seconds before the lead's premature clean end (the AB-3818 bug, since
fixed in PR #303), and the `owner_answered` reason was filtered for six
hours while the server kept reporting `needed: true`. Nothing was logged,
because the "demand, no launch" line fires only while the debounce
counter is nonzero (`leads/mod.rs`), and a fully filtered demand keeps it
at zero.

## What shipped

- `crates/autobahn-client/src/leads/state.rs`: `LastEnd.started_ms`
  (serde-default, so a running service's record loads across the upgrade)
  and `LastEnd::filter_from`, the filter boundary: the ended session's
  launch, falling back to `at_ms` for a record written before this
  change. Both classification paths in `leads/mod.rs` (`finish`) record
  `Current.started_ms` on the end.
- `crates/autobahn-client/src/leads/decide.rs`: after a clean end,
  `effective_reasons` keeps a reason whose `since` is at or after that
  session's launch (second precision, as before). The lead is presumed to
  have handled the demand it was launched for; demand that arose while it
  ran is not presumed handled.
- `crates/autobahn-client/src/leads/mod.rs`: when the server reports
  demand but every reason is filtered, the round pushes one `did` line —
  "no launch: all N server demand reason(s) predate the last clean-ended
  session's launch at ..." — on the first such pass and then every
  `FILTERED_DEMAND_LOG_EVERY` (60) passes, about hourly at the service's
  60 s pass, so this stall shape is visible in the service journal.
- `docs/design.md` "Lead sessions in tmux": the filter boundary, the log
  line, and the clean classification's dating.

## Decisions

- **Filter against the session's start, not a record of what the lead
  actually processed.** The task allowed either; start-time needs no
  change to the suspend path or the skills, and errs toward a relaunch
  too many, which `min_gap_minutes`, `start_after_minutes` and
  `max_sessions_per_day` already bound (`decide::decide`). Reopen if
  spurious relaunches show up in practice; the suspend path would then
  record the newest reason timestamp the lead processed.
- **A nudged lead's own `ready_dispatch` reasons now launch the next
  lead, past `min_gap_minutes`.** This supersedes part of AB-3818's clean
  classification
  ([2026-12-29-lead-release-without-suspend](2026-12-29-lead-release-without-suspend.md)):
  dating the end the second after the handoff doc kept the doc's own
  dispatches from relaunching, which relied on filtering against the end.
  A doc version is written after the session's launch, so its reasons now
  count. They are real pending work for the next session, the launch
  waits out `min_gap_minutes`, and a lead that dispatches them clears the
  reasons; the end is still dated after the doc so the gap counts from
  the session's last act. The test asserting no relaunch
  (`a_nudged_leads_own_dispatches_do_not_launch_another_lead`) now
  asserts the relaunch waits out the gap
  (`a_nudged_leads_own_dispatches_launch_the_next_lead_past_the_gap`,
  `crates/autobahn-client/src/leads/tests.rs`).
- **The filtered-demand line goes through the round's `did` lines**, like
  the other classification messages, so `run_every` logs it and the
  existing tests can assert on it; a separate `tracing` call would need a
  log capture. The counter (`Loop.filtered`) resets whenever a pass sees
  an effective reason or none at all.

## Ruled out

- **Logging the filtered state on every pass**: one line per minute per
  stalled project would drown the service journal; one per 60 passes
  surfaces the stall within the hour. Reopen if an hourly line proves too
  slow to notice.
- **Filtering `ready_dispatch` against the end while other kinds use the
  launch**: keeps AB-3818's no-self-relaunch property, but special-cases
  a server reason kind in the client and leaves the same stall shape for
  a task that becomes ready mid-session. Reopen if doc-driven relaunches
  churn (a lead that repeatedly lists dispatches it cannot start).

## Verification

`cargo test --locked -p autobahn-client`: lib 540 passed; one unrelated
process-counting test
(`tests/supervisor.rs::a_process_that_survives_the_kill_is_reported_left_running`)
failed on the loaded machine and passed when run alone, like the AB-3757
flakes noted in
[2026-12-29-lead-release-without-suspend](2026-12-29-lead-release-without-suspend.md).
The leads tests include
`a_reason_arising_while_the_lead_ran_relaunches_after_its_clean_end`,
`fully_filtered_demand_is_said_once_in_sixty_passes_not_on_each`,
`a_clean_suspend_respawns_only_for_newer_reasons` — a reason older than
the launch still does not relaunch — and
`after_a_clean_suspend_only_reasons_after_its_launch_count`, which also
covers the pre-change record's fallback to the end time).
`.autobahn/pre-handoff` clean.

## Left to do

- Nothing for this change. The alternative boundary (the newest reason
  timestamp the lead processed) stays a reopen condition above.
