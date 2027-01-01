---
status: shipped
opened: 2026-12-30
updated: 2027-01-01
task: AB-4263
branch: task/ab-4263
prs: []
---
# The lead-demand filter's suppression expires an hour after a clean end

## Goal

Stop the leads loop from suppressing a demand reason forever because a
clean-ended lead is presumed to have handled it. After AB-3981
([2026-12-29-demand-filter-session-start](2026-12-29-demand-filter-session-start.md))
`effective_reasons` (`crates/autobahn-client/src/leads/decide.rs`) held back
a reason older than the last clean session's launch, and a `ready_dispatch`
older than its end, with no time limit. Three stalls were seen (task
AB-4263): an `owner_answered` reason a lead carried out without calling
`apply_answer`; a review that entered before a lead's launch and that lead
never reviewed (about 18 hours with no launch); and a suspending lead whose
handoff doc dated all 8 of the project's `ready_dispatch` reasons seconds
before its release (1 hour 46 minutes, with 7 ready tasks and 1 review
waiting). The filter itself stays: without it the service launches lead
after lead for a reason a lead deferred on purpose.

## What shipped

- `crates/autobahn-client/src/config.rs`: `[leads] stale_demand_minutes`
  (`LeadsConfig::stale_demand`, default
  `DEFAULT_LEADS_STALE_DEMAND_MINUTES` = 60).
- `crates/autobahn-client/src/leads/decide.rs`: `sort_reasons` sorts the
  reasons into `fresh` (no clean end, or newer than the AB-3981 boundary),
  `held` (older, inside the window) and `expired` (older, past the
  window), with `expires_ms` = the clean end plus the window, for every
  kind of reason, `ready_dispatch` included. `effective_reasons` and
  `next_count` count fresh and expired ones. `decide` makes no launch for
  expired reasons alone when it would take the day's last launch under
  `max_sessions_per_day` (a cap of 1 keeps no reserve).
- `crates/autobahn-client/src/leads/mod.rs`: the fully-filtered line ends
  "; suppressed, expires at T"; a launch whose reasons include expired ones
  ends its "launched session" line with "; the suppression of N demand
  reason(s) the clean-ended session S was presumed to have handled expired
  at T" (", beside newer ones" when fresh reasons came with them).
- The keeps-dying notice: `current_notices` removes it when the project's
  death count is under 3 (`leads reset`, or the owner's reset), and leaves
  it out while the project has a session on record (`current`), keeping
  the file so a death of that session still finds it. `leads reset`
  (`leads/cli.rs`) removes it as well.
- `docs/design.md` "Lead sessions in tmux", README `[leads]`, CHANGELOG.

## Decisions

- **The window counts from the clean end, the same for every kind.** The
  task asked for that; it also needs no new state: `last_end` already
  holds `at_ms`. A lead launched at expiry that defers the reason again
  ends clean and opens a new window, so the bound is one launch per
  window plus session, not a burst.
- **A launch for expired reasons alone leaves the day's last launch to new
  demand.** The cost check showed why it is needed. With the defaults one
  task waiting all day launches a lead every 81 minutes (60 minutes of
  window, one debounce pass, a 20-minute session):
  `a_task_listed_all_day_launches_once_per_window_and_an_answer_still_launches`
  (`crates/autobahn-client/src/leads/tests.rs`) launched at 00:22, 01:43,
  03:04, 04:25 and 05:46 UTC and then held. That is one launch per window,
  as the task allowed, not worse. Without the reserve, the same spacing
  would reach the cap of 6 at about 07:07 (inferred from the spacing, not
  run), and an owner's answer later that day would wait for the next UTC
  day, which is the failure AB-3981 recorded (an answer waiting 9 hours).
  With it, the answer at 20:00 launched the sixth at once (the expired
  listing beside it is already past `start_after_minutes` and the
  debounce). So, while every lead ends clean and nothing else takes it, a
  waiting task costs at most `max_sessions_per_day` less one (5) launches
  a day and an answer gets the sixth; see Known costs for when it does
  not.
- **The reserve's wait is logged as the filtered line is**: on its first
  pass and then once in `FILTERED_DEMAND_LOG_EVERY` (60) passes, as
  `Verdict::Reserved` (`decide.rs`), pushed to the round's lines in
  `leads/mod.rs`. Logged on each pass it was 1,013 equal lines at `info`
  in the simulated day, from 07:07 to midnight (T2 review of 65efa93),
  the repetition AB-3981 ruled out. The loop also writes
  `leads/<KEY>/reserve` (`state::Reserve`, until the next UTC midnight),
  and `leads` names it in the project's row while no session runs.
  AB-4676 amended both: see the next decision.
- **The reserve record and its log counter last while the reserve binds
  (AB-4676).** They were removed at any other verdict, so a restart (whose first
  pass waits on the debounce) wrote a new record with a new "since", and a
  reserve that alternated with another gate's wait was logged on every reserved
  pass (30 lines in 60 passes). `decide::reserve_binds` (no fresh reason, one
  launch left of a cap over 1) is now checked apart from the verdict: another
  gate's wait leaves the record and the counter as they are while it holds, and
  both go once it does not (the demand went, a fresh reason came, a launch, a
  new UTC day). `decide` uses the same function, so the two cannot disagree.
  Both also go when the project's leads are turned off on the server: it still
  lists the reasons, but new demand would launch nothing (found by the review of
  b8ac8894, `the_reserve_goes_when_the_server_turns_leads_off`). The row in
  `leads` is shown only while `[leads]` is on and the project is listed, enabled
  and not disabled by the owner: the launch pass skips every other project, so
  it never removes their record, which stayed until midnight
  (`crates/autobahn-client/src/leads/cli.rs`).
- **A window past chrono's range does not expire** (AB-4676): the filtered
  line said "suppressed, expires at 9223372036854775807" with a huge
  `stale_demand_minutes`; it now says "suppressed, does not expire".
- **After a lead that did not end clean, every reason is fresh**, and may
  take the day's last launch: a dead lead did not handle its demand, so a
  retry is right. Unchanged from AB-3981.
- **`scaled` saturates** (`decide.rs`): someone who wants "never expire"
  sets a huge `stale_demand_minutes`, and the unchecked multiplication
  wrapped to a window that had already ended, expiring every reason at
  once. The window's end (`expires_ms`) is a saturating addition too.
- **The keeps-dying notice is hidden, not removed, while a session runs.**
  Removing it would lose it if that session dies with the count still at
  3 and the question still open, since the question is asked only once.

## Ruled out

- **Removing the filter**: AB-3981's simulation spent all six launches of
  a day on one waiting task. Not reopened.
- **Backing off per reason (doubling the window each time a reason
  relaunches)**: tighter, but needs a record per reason, and the reserve
  already bounds the cost. Reopen if expired-reason launches are seen to
  crowd out real work on a project with several waiting tasks.
- **A separate daily cap for expired-reason launches**: a second limit to
  configure; the reserve inside the one cap gives the same guarantee.
  Reopen if one launch kept back is too few for a project's new demand.

## Known costs

- A task that waits on purpose (gated on another task) now starts up to
  5 leads a day where it started none. Each lead sees it and ends; the
  window and the reserve bound it.
- With `max_sessions_per_day = 1` an expired reason may take the only
  launch, and a later answer waits for the next day.
- With `max_sessions_per_day = 2` one launch for expired reasons makes the
  reserve bind, and expired reasons launch nothing more until midnight
  UTC.
- **A lead that dies can spend the reserve.** After an unclean end every
  reason is fresh, so the retry launches for the same waiting task. In
  the T2 review's simulation the fifth lead exited 1 and the sixth launch
  went at 06:37 for that task; an answer later that day waited for the
  next UTC day.
- **Other fresh demand that comes first takes the reserve**, by design:
  the reserve is for new demand of any kind, not for answers alone.
- **An attended lead's end does not move the window.** The loop records
  `last_end` only for the sessions it launched, so a hand-run lead that
  handles or defers a reason leaves the window where the last automatic
  lead put it.

## Verification

Second round, after the T2 review of 65efa93: see the end of this
section.

`cargo test --locked -p autobahn-client --lib leads::`: 146 passed, among
them
`a_held_back_reason_suppresses_a_launch_inside_the_window_and_not_after`
and `expired_reasons_alone_leave_the_last_launch_of_the_day_to_new_demand`
(`decide.rs`),
`a_task_listed_all_day_launches_once_per_window_and_an_answer_still_launches`,
`the_suppression_line_names_its_expiry_and_the_launch_says_it_expired` and
`reset_or_a_running_session_clears_the_keeps_dying_notice_from_the_listing`
(`tests.rs`). The tests that asserted a filtered reason never relaunches
now assert it does not inside the window and does after it
(`held_then_relaunched`). `cargo test --locked -p autobahn-client` on a
machine at load average 325 to 400: lib 636 passed; `tests/leads.rs` and
`tests/notices.rs` passed; wall-clock tests in `tests/dispatch.rs` and
`tests/supervisor.rs` failed, and which ones failed changed between runs (2,
then 1 of 190 in dispatch; 3 of 301 in supervisor), none of them in code
this change touches. Not compared with main on a quiet machine.
`.autobahn/pre-handoff` clean.

Second round (8f5c321): `cargo test --locked -p autobahn-client --lib
--test leads --test notices`: lib 637 passed and 1 failed,
`a_launch_at_the_floor_holds_the_next_for_the_settle_time`, a wall-clock
test (a 2.1 s sleep) that passed when run alone; leads 3 and notices 11
passed. Each new or extended test fails when its part is undone, run as
mutations of `leads::` (7 of 7 caught): the reserve line on every pass,
the reserve never recorded for `leads`, ", beside newer ones" dropped
and inverted (the day simulation); `leads reset` not removing the
notice (the reset test, reading the notices before any listing); the loop
ignoring `stale_demand_minutes`
(`the_loop_expires_the_suppression_after_the_configured_window`, a
15-minute window); `scaled` unchecked
(`a_huge_stale_demand_window_never_expires`).

AB-4676 (2027-01-01): `cargo test --locked -p autobahn-client --lib --
leads` passed, with the new tests
`the_reserve_row_is_not_shown_for_a_project_the_launch_pass_skips`,
`a_restart_keeps_the_reserve_since`,
`the_reserve_line_keeps_its_hourly_count_across_other_waits` and
`a_huge_window_is_logged_as_not_expiring` (`tests.rs`). Each caught its
mutation, run by hand: the row's `[leads]`/listed/disabled gate removed;
the row shown while a session runs; the record's midnight expiry not
applied (`state::ProjectDir::reserve`); the `until` a day late; the
record removed at every other verdict (restart and alternation tests);
the log counter not reset once the reserve stops binding; the old
"expires at" text. Added after the review of b8ac8894:
`the_reserve_goes_when_the_server_turns_leads_off`, which fails without
the check of the server's setting, and
`the_reserve_binds_only_with_one_launch_left` (`decide.rs`).

## Left to do

- Nothing for this change. The reopen conditions above stand.
