---
status: shipped
opened: 2026-12-30
updated: 2026-12-31
task: AB-4867
branch: task/ab-4867
prs: []
---
# A suspend's own Next dispatches start the next lead

## Goal

Two stalls of one filter, found in a stall sweep (task AB-4867). After a
clean lead end, `sort_reasons`
(`crates/autobahn-client/src/leads/decide.rs`) presumes the ended session
handled every reason older than its launch, and every `ready_dispatch`
older than its end
([2026-12-29-demand-filter-session-start](2026-12-29-demand-filter-session-start.md)).
Since PR #335 that presumption lasts `[leads] stale_demand_minutes` (60)
after the end
([2026-12-30-stale-demand-expiry](2026-12-30-stale-demand-expiry.md)).

1. A task left in `review` that waits on CI: the lead accepted the attempt,
   released the task, ended clean, and no lead launched for 19 hours. This
   was on a client from before #335.
2. The suspend handoff's own "Next dispatches": lead-suspend writes the doc
   and then releases, so the server dates the listing seconds before the
   end (4 seconds in the case seen), and the end held it. The section
   meant for the next lead started none. Since #335 it starts one an hour
   later rather than never.

## What shipped

- `crates/autobahn-client/src/leads/state.rs`: `Current.launched_for` and
  `LastEnd.launched_for`, the tasks that the launch's demand reasons named,
  of any kind, sorted. Both are serde-default `Option`, so a running
  service's records load across the upgrade.
  `LastEnd::was_launched_for(task)` is true for a listed task, and for
  every task when the record does not say.
- `crates/autobahn-client/src/leads/mod.rs`: `launched_for(d)` collects
  the tasks at the launch; `launch` stores them in `current`, and both
  branches of `finish` copy them into `last_end`. The filtered-demand
  line's boundary reads "(ready_dispatch for a task it was launched for:
  its end at ...)".
- `decide.rs`: after a clean end, a `ready_dispatch` is compared with the
  end only when `was_launched_for` its task; any other `ready_dispatch` is
  compared with the launch, like every other kind. The window from #335
  is unchanged.
- `decide.rs`: such a listing, dated after the launch and before the end,
  goes to `Sorted::listed`, not `fresh`. It counts toward a launch, but,
  like an expired reason, not toward the day's last one (the reserve from
  #335). The `Reserved` line says which of the two it saw.
- `docs/design.md` ("Lead sessions in tmux"), README `[leads]`, CHANGELOG.

## Decisions

- **The rule remembers which tasks the last launch was started for, not
  which doc version the suspend wrote.** Exempting the release's own
  `handoff_path` version would exempt every lead's suspend doc, and each
  one lists a still-waiting task again. That is the loop AB-3981 measured
  (all six launches of a day on one task) and #335 bounded. Comparing the
  task with the launch's demand tells the two apart. A task the ended
  lead was not launched for is news. A task it was launched for, and
  that it lists again, is a deferral and is held as on main. The lead
  launched for the first listing is launched for that task, so its own
  listing of the task again is held.
- **Tasks of every reason kind count, not only `ready_dispatch`.** A task
  that was in `review` or `ready_aged` at the launch was in front of the
  lead too. If the lead lists it instead of dispatching it, that is
  deferral. Counting only listings would launch one more lead for an aged
  task the lead chose to leave, which
  `a_task_aged_before_the_launch_starts_no_lead_inside_the_window_after_its_clean_end`
  (`leads/tests.rs`, AB-3694 and AB-4263) rules out. The cost: a task the
  lead sent back from review and listed for the next lead waits for the
  window, as on main. Reopen if that is seen to delay work. Counting only
  `ready_dispatch` tasks is the change.
- **A record without `launched_for` counts every task as launched for.**
  The filter then behaves as on main for the first end after the upgrade.
  With an empty default, every listing at that end would count as news,
  so each project would get one extra launch.
- **A first listing does not take the day's last launch.** A review of
  the first version found that a listing the session was not launched for
  was `fresh`, and `decide()` keeps the reserve only when nothing is
  fresh. So a list that changes each session spent it: the skills have a
  lead promote up to five tasks a session and list them. With 20-minute
  sessions, a cap of 6 and an owner's answer at 20:00, two tasks listed
  alternately, three rotating, one new task each session, a growing list,
  or a second task added by the fifth lead spent the cap between 04:21 and
  05:54, and the answer got no launch that day; on main it launched at
  20:00 (the reviewer's simulation, not a test here). A separate class in
  `Sorted` was chosen over a check in `decide()` on the kind and the end,
  so the rule lives where the reasons are sorted. Tests:
  `two_tasks_listed_alternately_leave_the_last_launch_to_an_answer` and
  `a_new_task_listed_each_session_leaves_the_last_launch_to_an_answer`
  (`leads/tests.rs`), and
  `a_suspends_own_listing_leaves_the_last_launch_of_the_day_to_new_demand`
  (`decide.rs`).
- **The cost at the default cap is unchanged.** `a_task_listed_all_day_launches_once_per_window_and_an_answer_still_launches`
  (#335's simulated day) launched at 00:22, 01:43, 03:04, 04:25, 05:46
  and 20:00 UTC after this change. Those are the times #335 recorded,
  once yesterday's lead was launched for the task. That is the "listed
  before" case, and the only change to the test.
  `a_task_listed_first_today_costs_no_more_launches_than_one_listed_all_day`
  covers the first listing: the day's first lead, launched for a review,
  lists the task, and the leads launched at 00:11, 01:01 (the cooldown
  after the 00:31 end, not the window), 02:22, 03:43, 05:04, and 20:00 for
  the answer. That is 6 launches, the same count. The reserve still binds
  at the cap less one, because neither a first listing nor an expired
  reason is fresh. On main
  the second launch would come at about 01:32 instead of 01:01. That time
  is inferred from the window, not run.
- **Case 1: no `review_aged` option.** The expiry from #335 is that
  option: after a clean end, a `review` reason older than the launch is
  held for `stale_demand_minutes` and then launches a lead. It is on by
  default and set by the existing key.
  `a_review_that_waits_on_ci_after_a_clean_end_launches_after_the_window`
  (`decide.rs`) has the case's shape at the `decide()` level. `decide`
  sees only the `review` reason; the accepted attempt and the open pull
  request are not in the demand. The test holds the reason until the
  window ends and launches when it does, for a 60- and a 120-minute
  window. A review released while the session ran launches after the
  cooldown. Reopen if a project needs a review's window to differ from
  the other kinds', or needs a review waiting on CI to stop relaunching
  once per window. Neither has been seen.

## Ruled out

- **Exempting the doc version that the release's `handoff_path` names**
  (the task's suggestion): it is the loop above, since every suspend's
  doc is such a version. Not reopened.
- **Comparing `ready_dispatch` with the launch**: the same loop, which
  AB-3981 ruled out.
- **Comparing the listing with the previous doc's listing**: the client
  reads only doc versions and times (`list_docs`), not their Next
  dispatches, so it would need a server or a skill change. The launch's
  demand already holds the earlier listing. Reopen if the server ever
  returns the listed tasks per doc version.

## Known costs

- A list that changes each session launches a lead after each cooldown,
  since each listing is new, up to `max_sessions_per_day` less one. At
  the default cap of 6 that is 5 launches by about 03:00 UTC with
  20-minute sessions; at a high cap it is all of it but the last. Accepted:
  each such lead has a task it has not seen. Reopen if a project's day is
  seen spent on lists that change without dispatches.
- At a cap of 24, a task's first listing may cost one launch more a day
  than on main (19 against 18, from the reviewer's simulation), since the
  next lead comes after the cooldown rather than the window. Accepted.
- A task sent back from review that the lead then lists is a task the
  lead was launched for, so its listing is held for the window (60
  minutes) instead of the cooldown (30). The lead chose to leave it in
  this change: it is a delay, not a stall. Reopen if such a delay is seen
  to matter; counting only `ready_dispatch` tasks in `launched_for`, or
  leaving out tasks whose reason was `review`, is the change.

- A task that becomes dispatchable while the lead runs (a job returns it
  to ready), and that the lead's handoff then lists, was not a reason at
  the launch. It starts the next lead after the cooldown. That closes the
  gap AB-3981 recorded; it is a launch where main waited an hour.
- A lead that the loop did not launch (an attended one) has no record, as
  #335 noted. Its listings are judged by the last automatic lead's
  record.

## Verification

`a_launch_records_the_tasks_of_held_reasons_too` (`leads/tests.rs`)
checks that a launch records the tasks of held reasons too, not only of
those that launched it: filling `launched_for` from `Sorted::effective`
passed every other test.

`cargo test --locked -p autobahn-client --lib leads::`: 163 passed. The new
tests are `a_suspends_own_next_dispatches_launch_the_next_lead`,
`a_task_the_session_was_launched_for_and_lists_is_held_as_before` and
`a_review_that_waits_on_ci_after_a_clean_end_launches_after_the_window`
(`decide.rs`), and
`a_suspends_own_next_dispatches_start_the_next_lead_and_a_relisting_is_held`
(4 seconds between doc and release, no amendment) and
`a_task_listed_first_today_costs_no_more_launches_than_one_listed_all_day`
(`tests.rs`). `a_nudged_leads_own_dispatches_launch_the_next_lead_after_the_cooldown`
replaces the test that asserted the old hold. The suppression-line test
and the day simulation now launch their lead for the listed tasks, so
they still test the hold.
