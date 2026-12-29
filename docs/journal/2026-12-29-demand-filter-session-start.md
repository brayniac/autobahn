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
  session's launch (second precision, as before), and a `ready_dispatch`
  reason only if it is at or after the session's end. The lead is presumed
  to have handled the demand it was launched for; demand that arose while
  it ran is not presumed handled.
- `crates/autobahn-client/src/leads/mod.rs`: when the server reports
  demand but every reason is filtered, the round pushes one `did` line:
  "no launch: all N server demand reason(s) predate the last clean-ended
  session's launch at ... (ready_dispatch: its end at ...)", or "end at ..."
  alone for a record without `started_ms`. It comes on the first such pass
  and then every `FILTERED_DEMAND_LOG_EVERY` (60) passes, about hourly at
  the service's 60 s pass, so this stall shape is visible in the service
  journal.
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
- **`ready_dispatch` is filtered against the session's end, every other
  reason against its start.** The server dates `ready_dispatch` from the
  newest version of the handoff doc, and each lead writes a new version
  that lists a still-waiting task again. Filtering it by the start
  relaunched a lead for the same task until the daily cap: a review
  simulation with one waiting task took all six launches of the day in
  about 3.3 hours, and an owner's answer then waited 9 hours. So AB-3818's
  decision stands: a lead's own Next dispatches do not launch another lead
  (`a_nudged_leads_own_dispatches_do_not_launch_another_lead`,
  `a_leads_repeated_listing_of_a_waiting_task_launches_nothing_but_an_answer_does`,
  `crates/autobahn-client/src/leads/tests.rs`). Changing that is AB-3694's
  subject. The gap that remains: a listed task that becomes dispatchable
  while the lead runs, or before its release, is filtered. The next lead
  launched for another reason dispatches it, or a later update to the task
  counts as new. AB-3694 closes the gap for a project with
  `ready_aged = true` in client.toml: the task counts through `ready_aged`,
  dated from its crossing of the threshold and filtered by the launch, so
  one that crosses while a lead runs starts the next lead; without the
  opt-in the gap stays.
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
- **Filtering `ready_dispatch` by the start**: see the decision above; the
  daily cap is spent on one waiting task. Reopen if AB-3694 changes how
  the server dates the reason.
- **Recording what the lead last saw**: more exact, but it needs a server
  or skill change. Reopen if the remaining gap above is seen in practice.

## Known costs

- A task in review that a lead picks up and releases unmerged moves its
  `updated_at` and causes one more launch. Reopen if sessions are seen
  repeating on it.
- The boundary compares the client's clock with server times, so a client
  clock that runs ahead by S drops reasons from the first S of a session.
- A lead that rewrites its handoff doc after a release that named it dates
  its listing after the end, so it launches another lead. `lead-suspend`
  releases last.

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
