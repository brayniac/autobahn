---
status: shipped
opened: 2026-12-31
updated: 2027-01-01
task: AB-4879
branch: task/ab-4879
prs: []
---
# A periodic stuck-state scan that files what it finds

## Goal

On 2026-12-30 a stall sweep found six separate wedges in one afternoon,
each found by hand (AB-4879's body lists them). The owner asked for the
service to detect such states itself, unwedge what it safely can, and file
the rest. AB-4879 named seven detectors and asked first for the four that
read only tracker state: 1 (demand nobody acts on), 2 (ready work with no
demand), 6 (a finished job whose task nobody touched) and 7 (a group
waiting on its lead). It also asked for a design note covering where the
scan runs, the response ladder, and the threshold and silence settings.

## What shipped

- Design note: [docs/stuck-scan.md](../stuck-scan.md).
- `crates/autobahn-server/migrations/0036_stuck_scan.sql`: four tables.
  `stuck_findings` has at most one open row per (project, detector,
  subject), and `quiet` for a finding filed without a push.
  `stuck_silences` holds the per-project silences. `stuck_scans` keeps the
  newest 100 scans, with `failed`, the projects whose detectors failed.
  `stuck_scanned_projects` names the projects a scan has finished once.
- `crates/autobahn-server/src/service/stuck.rs`: `Service::stuck_scan`
  with four detectors, `demand_unserved`, `ready_undemanded`,
  `attempt_untouched` and `group_idle`. The module also holds
  `stuck_report`, `stuck_report_admin`, `stuck_silence`, `StuckConfig`
  (defaults 120, 360, 720 and 30 minutes) and `format_report`.
  `clients.rs` gains `capable_client_alive`, and `system_actor` and
  `check_text` become `pub(crate)`. `notifications.rs` gains
  `queue_lead_alert_linked`, a `lead_alert` with its own link, and
  `queue_lead_alert_in`, the same inside the caller's transaction.
  `merge.rs` carries the source's silences to the destination.
- `autobahn-server serve` takes `--stuck-scan-minutes` (default 5, 0 off)
  and `--stuck-threshold DETECTOR=MINUTES`, and runs the scan on its own
  interval (`main.rs`). A new command, `autobahn-server stuck`, prints the
  report.
- MCP `stuck_findings` and `stuck_silence` (`mcp.rs`), and
  `GET /api/stuck` (`api.rs`).
- The event kinds `stuck_found`, `stuck_cleared`, `stuck_silenced` and
  `stuck_unsilenced` are in `catch_up` (`CATCH_UP_KINDS`, `attention.rs`)
  and have summaries (`event_summary.rs`).
- `docs/design.md` MCP tools table row; CHANGELOG.

Tests, in `crates/autobahn-server/tests/stuck.rs` (63). Each detector has
a test with the stuck shape, checked one minute before and at its
threshold:

- `demand_unserved_files_demand_no_lead_has_acted_on_for_two_hours`
- `ready_undemanded_files_ready_work_no_demand_reports`
- `attempt_untouched_files_a_finished_job_nobody_reviewed`
- `group_idle_files_an_open_group_with_no_job_and_no_activity`

Each also has tests with the healthy shapes next to it, one condition of
the detector's query each, so that removing the condition fails a test:

- `demand_unserved_is_quiet_while_a_lead_runs_or_no_client_is_alive`
- `a_lead_detector_does_not_run_with_leads_off`
- `ready_undemanded_is_not_filed_while_other_demand_or_a_lead_runs`
- `ready_undemanded_leaves_out_what_is_not_waiting_ready_work` (proposed,
  held, `needs-owner`, backlog, a running group, a group that ended
  recently; it asserts that WEB has no demand, so no other demand hides a
  check)
- `attempt_untouched_waits_for_the_lead_and_counts_from_its_end`
- `attempt_untouched_reads_either_order_of_release_and_record`,
  `attempt_untouched_is_quiet_while_the_same_token_holds_a_second_job`,
  `only_the_job_s_own_release_ends_its_own_events`,
  `an_attempt_with_no_event_is_placed_by_its_time`,
  `an_earlier_job_s_release_does_not_end_the_next_job_s_events`,
  `only_the_job_s_own_claim_starts_its_own_events`,
  `a_claim_after_the_attempt_is_not_the_job_s`
- `group_idle_waits_for_a_running_lead`,
  `group_idle_finds_a_claimed_slot_whose_task_is_unheld_12_hours`
- `attempt_untouched_is_quiet_once_reviewed_or_touched` (send-back by
  another actor, by the job's own token after its release and by another
  actor after a lapsed lease; blocked, canceled, done, a review row alone)
- `attempt_untouched_reads_the_newest_attempt_and_ignores_the_sweep`
- `attempt_untouched_is_quiet_while_its_group_runs`
- `group_idle_is_quiet_while_a_slot_is_claimed` (the task's lease has
  lapsed, so only the claimed-slot check keeps it quiet)
- `group_idle_is_quiet_while_its_task_is_held_or_moving`

Pushes, failures, silences and the report:

- `ready_undemanded_two_lead_cycles_push_once`
- `each_detector_pushes_once_across_three_lead_sessions`,
  `attempt_untouched_is_pushed_once_across_lead_sessions`,
  `attempt_untouched_waits_for_leads_three_thresholds_at_most`,
  `demand_unserved_is_pushed_once_across_lead_sessions_and_refiled_when_it_restarts`,
  `a_lease_expired_but_not_swept_counts_as_the_lead_s_end`
- `a_failed_mark_does_not_push_again`, `a_cleared_finding_is_not_pushed`,
  `a_push_that_was_never_queued_does_not_make_a_refiling_quiet`,
  `claiming_and_releasing_a_ready_task_restarts_its_count`,
  `the_same_since_under_another_detector_is_pushed`,
  `a_project_s_first_successful_scan_files_quietly`
- `the_first_scan_files_quietly_in_one_event`
- `the_same_shape_seen_again_is_not_pushed_again`
- `a_merged_project_s_finding_is_not_pushed_again`
- `a_lost_push_is_sent_by_the_next_scan`
- `a_failing_project_is_counted_and_the_scan_goes_on`
- `a_backlog_finished_one_by_one_is_pushed_once`,
  `demand_unserved_is_pushed_once_while_each_lead_rewrites_its_handoff`,
  `a_handoff_naming_an_old_task_is_filed_two_hours_after_it_was_written`,
  `demand_after_all_of_it_was_served_is_pushed_whatever_its_task_s_age`,
  `demand_unserved_waits_for_leads_without_a_cap`,
  `demand_seen_again_after_a_silence_is_quiet_up_to_its_filing`
- `merged_demand_is_not_pushed_again`,
  `merged_demand_is_not_pushed_again_down_a_chain_of_merges`,
  `a_merge_while_both_projects_have_open_demand_pushes_nothing`,
  `a_merge_after_the_demand_restarted_pushes_only_what_is_new`,
  `a_merge_keeps_the_destination_s_own_silence`
- `a_shape_the_first_scan_filed_quietly_stays_quiet_when_seen_again`,
  `a_silence_a_lead_or_a_claim_during_the_scan_is_honored`,
  `a_topic_lead_s_lease_holds_nothing_back`,
  `group_idle_waits_for_leads_three_thresholds_at_most`
- `a_silenced_detector_is_honored_per_project` (with the control-character
  refusal) and `a_silence_the_scan_finds_clears_as_silenced`
- `a_held_actor_or_a_job_worker_cannot_silence`
- `the_report_shows_the_last_scan_to_those_who_see_the_project`
- `a_paused_project_has_its_findings_cleared`
- Two threshold tests, and `http::stuck_over_mcp_and_http`.

The `stuck_events` helper fails any test that finds a stuck event on a
task.

Verification is recorded under Verification below.

## Decisions

- **The server detects and files; the client is left to act.** The server
  has all the tracker state the four detectors need. It has no view of
  tmux or processes, and every fix for these shapes changes a task, a
  group or a lead session. A person or a lead has to choose which of those
  to make. The client's own sessions are where a self-heal is the
  service's own act. `docs/stuck-scan.md` has the ladder.
- **Filing is a `stuck_findings` row per finding, one `stuck_found` event
  per project per scan, and one `lead_alert` push per project for the
  findings not pushed yet.** The row and the cleared event follow the
  pattern of `lead_alerts` (`check_lead_alerts`, `clients.rs`). The first
  version wrote one event per finding, on its task: the first scan on a
  server with many old tasks would fill the project brief's 20 recent
  events with them. One event per project per scan names the first ten
  findings and counts the rest. The attention feed was not used, because a
  new attention kind changes the output of `attention` that every client
  reads. Reopen when the attention-feed blocked-kind task lands; it is the
  intended surface.
- **Each stuck shape is pushed once**, with the exceptions that
  `docs/stuck-scan.md` lists ("What is pushed again, and what is not
  pushed"). Each push reaches the owner's
  phone. The review of the first version found that `ready_undemanded`
  read "not evaluated now" (a lead runs, other demand exists) as "gone", so
  each lead session cleared every finding and filed it again with a push.
  A detector now reports each matching subject with whether it may be
  filed now; an open finding stays while its subject matches. The review
  of round 3 found the same repeat in `attempt_untouched` and
  `demand_unserved`, whose `since` moved with the last lead's end (three
  sessions, four pushes). The rule since round 4: whether a subject
  matches depends only on the subject, and `since` comes from the subject
  and never moves when a lead starts or ends; whether it may be filed now
  depends on leads, clients and time. A finding whose detector, subject
  and `since` match a cleared one that was pushed or quiet is filed quiet,
  as is everything a project's first successful scan files. The push is
  sent from the table (open, not quiet, no notification), in one
  transaction with the mark, so a push lost to an error goes with the next
  scan and a failed mark does not push twice. A shape on the same subject
  with a later `since` is a new shape and is pushed.
- **`demand_unserved` restarts only with demand that began after the open
  finding was filed.** Its `since` is the oldest reason's, so it moves later
  each time one is served. The review of round 5 finished six waiting tasks one
  at a time and got six pushes: progress set off the alarm. The owner was told
  of everything that waited at the filing, so the finding stays open and quiet
  until the oldest reason left is later than its `found_at`, also while that
  reason is younger than the threshold. This replaces the rule of round 4 that
  any later `since` past the threshold is filed anew.
- **The scan dates a `ready_dispatch` reason from its task's `updated_at`.**
  `lead_demand` uses the later of that and the handoff doc, which each lead
  writes anew: four lead sessions naming one waiting task gave four pushes.
  `lead_demand` itself is unchanged, because clients compare its dates with a
  lead's end. The scan files only once that answer is past the threshold too, or
  a doc written outside a lead lease would be filed at once when it names an old
  task.
- **Demand of a merged project counts as told of.** The subject of
  `demand_unserved` is the project, so a merge made it a new subject and pushed
  it again. A cleared finding of any project merged into this one, through a
  chain too, now counts when its `since` is the same. The same `since` alone was
  not enough: with the oldest reason served just before the merge or the
  silence, the next one has another `since` and was pushed again. So a finding
  cleared for another reason than `resolved` also counts for demand that began
  by its `found_at`, and the quiet finding keeps that `found_at`, so that demand
  which began later is still pushed.
- **The push links to `/activity`.** The inbox shows no findings, and the
  activity page lists the `stuck_found` events, as catch-up kinds. A web
  view of the findings themselves is left to do.
- **A failing project does not stop the scan.** It is logged and counted
  in `failed`, which the report shows, and the scan row is always written.
- **A non-admin sees the last scan's times and the open findings it can
  see, not the counts over every customer's projects.**
- **`demand_unserved` is filed only while a capable client is alive.**
  Otherwise `check_lead_alerts` already raises its no-capable-client
  alert, and filing the same thing twice would be noise; an open finding
  stays. The server cannot read a client's daily cap, so a project that has
  used its day's launches is filed. That is still demand nobody served.
- **`demand_unserved` defaults to 120 minutes.** The client holds back
  demand left over from a clean lead end for `stale_demand_minutes`
  (default 60, `DEFAULT_LEADS_STALE_DEMAND_MINUTES`,
  `crates/autobahn-client/src/config.rs`) and waits `min_gap_minutes`
  (default 30) between launches; at 60 the scan filed every such hold.
- **`demand_unserved` matches from the oldest reason and is filed a full
  threshold after the last lead's end.** A lead that ran and ended clean
  may have deferred the reason on purpose (AB-3981, AB-4263), so the scan
  waits a threshold after that end. The wait is a filing rule, not the
  finding's `since`, so a running lead does not clear an open finding.
  A project that always has some demand does not hold one finding for good:
  demand that began after the filing is filed anew once it is the oldest
  (decided by the lead after the reviews of rounds 3 and 5).
- **A lead's end includes an expiry the sweep has not cleared.** The scan
  reads `expired_lease.expires_at` with the recorded ends, so a scan
  between a lease's expiry and its sweep does not read the lead as long
  gone. Sweeping first was ruled out: the scan changes no lead lease.
- **`ready_undemanded` reads demand without `ready_aged`.** The opt-in
  lives in client.toml, which the server does not see. Where `ready_aged`
  works, the lead it starts dispatches the task, asks about it or moves it
  to backlog, and each of those changes `updated_at`. So the detector
  finds nothing there, as AB-4879 expects.
- **`attempt_untouched` dates "touched" from the attempt's own
  `attempt_recorded` event id, not its time.** The first version
  compared times. With `>` it missed an edit in the same millisecond, and
  with `>=` it counted the task's creation in the same millisecond. The
  test clock showed both. The time is the fallback for an attempt with no
  such event, such as a backfill.
- **`attempt_untouched` leaves out only the job's own events.** The first
  version left out every event by the attempt's actor, so where a lead and
  a worker share a token a send-back was not seen. Now the job's own events
  run from its last `task_claimed` before the attempt to its first
  `task_released` after that claim; after it, any actor's event is a touch.
  A supervisor releases before it records the attempt, so the release may
  be on either side of the attempt (round 3 read only a release after it,
  and so saw no touch by a shared token). Events with no actor (lease
  sweeps) never are. A job whose lease ran out has no release, and then
  only another actor's event counts.
- **`attempt_untouched` waits for the lead and defaults to 12 hours.** A
  review here often takes more than 3 hours, and an attended lead without a
  lease on the task leaves no other sign. It is not filed while the lead
  lease is held, nor until 12 hours after the last lead's end. Once the
  attempt is 36 hours old (three thresholds; decided by the lead after round
  3's review) it is filed as soon as no lead holds the lease, so leads that
  keep coming and going without touching it do not hide it. `group_idle`
  waits the same way.
- **A claimed group slot whose task has been unheld for 12 hours is not
  running.** Round 3's `group_idle` never found a group whose slot's job
  died without the client ending the slot (decided by the lead).
- **Only the unscoped lead lease holds filing back.** A scoped (topic)
  lease leads one topic, not the project's queue. Reopen if topic leads
  come to work a project's reviews.
- **Blocked tasks are left out of `attempt_untouched`.** A blocked task
  waits on purpose. A parked experiment, for example, has an attempt and
  can wait for hours.
- **Thresholds are set per server; silences are set per project.** That
  matches the task ("threshold in config with a default, and a way to
  silence one per project"). Reopen if a project needs a different
  threshold, not just none.
- **A task claimed while the scan runs is not filed.** The write transaction
  reads the leases of the matched tasks again, as it does the silences and the
  lead lease; it is one query by id. The rest of what matched is not read again
  (a task finished in that moment, or demand whose only task was claimed then).
  The next scan clears such a finding. Reopen if a push for finished work is
  seen.
- **A silence carried by a merge covers the whole destination.** Silences are
  per project, so the source's turns the detector off for the destination's own
  tasks too. This is documented (`docs/stuck-scan.md`, `docs/design.md`), not
  reported by the merge.
- **`attempt_untouched` materializes the attempt's event and the job's
  release.** SQLite computed both again for each later event of a task. See
  Verification for the times.
- **The scan's events go on the project, never on a task.** The first
  version attached an event to a task when no live lease held it, checked
  in the same transaction. With one event per project per scan there is
  no task to attach it to, and the standing rule holds without the check.

## Ruled out

- **Server-side self-heal for detector 6**, such as moving the task to
  `review` or releasing it. That is a state change a lead or a person
  should choose, and the AB-3841 tasks needed different fixes. Reopen if
  the filings show one response is always right.
- **Running the scan in the one-minute sweep loop.** Its interval is fixed,
  and the scan's should be configurable. It got its own interval.
- **One finding per project for `ready_undemanded`.** Per-task findings
  clear one by one and name the task. The event and the push are still
  one per project.
- **Per-project thresholds.** The lead's answer for round 2: thresholds
  stay per server. Reopen if a project needs a different threshold, not
  just none.

## Verification

Round 7 (the review of round 6's head, c8ecfb60, found the opposite fault): a
finding cleared by a silence, a merge, a pause or leads off counted as "told
of" for good, so an old task named weeks later was never pushed, and it kept
newer demand quiet too. `told_before` now leaves such a finding out once a
later quiet finding was cleared as `resolved`. The new test,
`demand_after_a_silence_or_leads_off_is_pushed_once_the_old_was_served`, fails
without that condition. What is left is in `docs/stuck-scan.md`, "What is
pushed again, and what is not pushed". Reopen it if an owner misses demand
after a silence.

Round 6 (the review of round 5's head, 30ecc1f6, found three more repeats in
`demand_unserved`: six pushes for a backlog finished by hand, four for four
lead sessions, two across a merge). `cargo test --locked -p autobahn-server
--test stuck`: 63 passed. `cargo clippy --locked -p autobahn-server
--all-targets -- -D warnings` and `cargo fmt --all -- --check` are clean.

Each fix and each condition below was undone alone, with a switch in one build,
and the tests run without the three slowest ones. The unchanged control passed
all 60; every mutation failed a test:

| Undone | Failing test |
| --- | --- |
| `demand_unserved` restarts on any later since | `a_backlog_finished_one_by_one_is_pushed_once`, `demand_unserved_is_pushed_once_across_lead_sessions_and_refiled_when_it_restarts` |
| demand younger than the threshold does not keep the finding | `a_backlog_finished_one_by_one_is_pushed_once` |
| demand never restarts | `a_merge_after_the_demand_restarted_pushes_only_what_is_new`, `demand_seen_again_after_a_silence_is_quiet_up_to_its_filing`, `demand_unserved_is_pushed_once_across_lead_sessions_and_refiled_when_it_restarts` |
| `lead_demand`'s own `oldest_since` | `a_handoff_naming_an_old_task_is_filed_two_hours_after_it_was_written`, `demand_unserved_is_pushed_once_while_each_lead_rewrites_its_handoff` |
| no wait for that answer to pass the threshold | `a_handoff_naming_an_old_task_is_filed_two_hours_after_it_was_written` |
| `demand_unserved` capped at 3 thresholds | `demand_unserved_waits_for_leads_without_a_cap` |
| merged projects not counted | `a_merge_after_the_demand_restarted_pushes_only_what_is_new`, `a_merge_while_both_projects_have_open_demand_pushes_nothing`, `merged_demand_is_not_pushed_again`, `merged_demand_is_not_pushed_again_down_a_chain_of_merges` |
| only directly merged projects counted | `merged_demand_is_not_pushed_again_down_a_chain_of_merges` |
| only the same since counted | `demand_seen_again_after_a_silence_is_quiet_up_to_its_filing`, `merged_demand_is_not_pushed_again` |
| a quiet finding gets a new `found_at` | `a_merge_after_the_demand_restarted_pushes_only_what_is_new`, `demand_seen_again_after_a_silence_is_quiet_up_to_its_filing` |
| a `resolved` finding covers later demand | `demand_after_all_of_it_was_served_is_pushed_whatever_its_task_s_age` |
| quiet rows not counted as told of | `a_shape_the_first_scan_filed_quietly_stays_quiet_when_seen_again` |
| claim boundary: none | `an_earlier_job_s_release_does_not_end_the_next_job_s_events` |
| claim boundary: any event kind | `a_claim_after_the_attempt_is_not_the_job_s`, `attempt_untouched_is_quiet_once_reviewed_or_touched`, `only_the_job_s_own_claim_starts_its_own_events` |
| claim boundary: any actor | `only_the_job_s_own_claim_starts_its_own_events` |
| claim boundary: claims after the record | `a_claim_after_the_attempt_is_not_the_job_s` |
| a scoped lease holds filing back | `a_topic_lead_s_lease_holds_nothing_back` |
| silences, lead lease or task leases not read again (three mutations) | `a_silence_a_lead_or_a_claim_during_the_scan_is_honored` |
| `group_idle` with no cap | `group_idle_waits_for_leads_three_thresholds_at_most` |
| a merge overwrites the destination's silence | `a_merge_keeps_the_destination_s_own_silence` |

The race test needs no hook in the scan: a second connection holds the write
lock with the change uncommitted, so the scan reads the state before it and then
waits. It gives the reads one second. On a machine too slow for that the scan
reads the change at first, and the test passes while testing less.

The `attempt_untouched` query was timed before and after in SQLite 3.46.1
(Python's, not the server's bundled one), in memory, over 20,000 tasks in 20
projects with one unreviewed attempt and 50 events each (1,000,000 events), for
one project (1,000 attempts). Both gave the same rows. CPU seconds, typical of 5
runs each (wall times varied with a load over 100):

| Events after the attempt | Before | After |
| --- | --- | --- |
| 48, by the job's own actor, with no release | 1.53 | 0.12 |
| one, by the lease sweep | 0.009 | 0.064 |

`AS MATERIALIZED` on the inner query alone gave 0.80 and 0.012. The second step,
the job's release, was kept as well because it bounds the slow case; the fast
case cost 55 ms more per 1,000 unreviewed attempts there. The reviewer timed
both through sqlx with the server's SQLite (3.54.1, unoptimized build, best of
7, loaded machine): 10.37 s before and 0.57 s after in the slow case, 0.02 s
and 0.80 s in the fast one. That is acceptable for a scan every 5 minutes.

Round 5 (the review of round 4's head, e364e82b, reproduced repeats and
false pushes through the real `Service`). Each reproduced item has a test
in `crates/autobahn-server/tests/stuck.rs`, and
`each_detector_pushes_once_across_three_lead_sessions` builds each
detector's shape, runs three lead sessions (start, lapse, wait past the
threshold) with a scan every 5 minutes of test time, and counts one push.
`cargo test --locked -p autobahn-server --test stuck`: 45 passed.

A script undid each fix alone in `stuck.rs` and ran that command; every
mutation failed a test (the tests named are the ones that failed):

| Undone | Failing test |
| --- | --- |
| `attempt_untouched` since from the last lead's end | `attempt_untouched_is_pushed_once_across_lead_sessions`, `attempt_untouched_waits_for_leads_three_thresholds_at_most`, `each_detector_pushes_once_across_three_lead_sessions` |
| `demand_unserved` since from the last lead's end, matched only with no lead | `demand_unserved_is_pushed_once_across_lead_sessions_and_refiled_when_it_restarts`, `each_detector_pushes_once_across_three_lead_sessions` |
| no clear-and-refile on a later since | `demand_unserved_is_pushed_once_across_lead_sessions_and_refiled_when_it_restarts` |
| an unswept expiry not counted as the lead's end | `a_lease_expired_but_not_swept_counts_as_the_lead_s_end` |
| the job's release read only after the record | `attempt_untouched_is_quiet_once_reviewed_or_touched` |
| the mark in a second transaction | `a_failed_mark_does_not_push_again` |
| "first" over the whole server | `a_project_s_first_successful_scan_files_quietly` |
| the first scan files only what may be filed | `a_project_s_first_successful_scan_files_quietly` |
| `group_idle` ignores the lead | `group_idle_waits_for_a_running_lead` |
| no dead claimed slot | `group_idle_finds_a_claimed_slot_whose_task_is_unheld_12_hours` |
| no 3-threshold cap | `attempt_untouched_waits_for_leads_three_thresholds_at_most` |
| `again` counts an unpushed row | `a_push_that_was_never_queued_does_not_make_a_refiling_quiet` |
| N1, no unheld check in `attempt_untouched` | `attempt_untouched_is_quiet_while_the_same_token_holds_a_second_job` |
| N12, `again` ignores since | `claiming_and_releasing_a_ready_task_restarts_its_count` |
| N13, `again` ignores the detector | `the_same_since_under_another_detector_is_pushed` |
| N16, the push reads cleared findings | `a_cleared_finding_is_not_pushed` |
| N23, the silences not filtered by customer | `the_report_shows_the_last_scan_to_those_who_see_the_project` |
| N26, a release by any actor ends the job's events | `only_the_job_s_own_release_ends_its_own_events` |
| N28, no time fallback for an attempt with no event | `an_attempt_with_no_event_is_placed_by_its_time` |

Round 3 (the review of round 2 found 21 of 37 mutations surviving). There
is no `cargo mutants` on the worker's machine, so a script applied 40
hand-made mutations to `stuck.rs`, one at a time, and ran
`cargo test --locked -p autobahn-server --test stuck` for each: one for
each condition of the four detector queries, each `may_raise` test, the
quiet and push rules, the failure count, the clearing reasons, the admin
counts and the silence refusals. 34 were killed, one did not build. Five
survived the first pass: the leads-off check (the test's other demand hid
it), a null-actor event and a lapsed job's send-back in
`attempt_untouched`, the worker refusal (the held-actor check refused the
worker too), and the scan's own `silenced` reason. Each got a test, and
a second pass killed all five.

`cargo test --locked -p autobahn-server --test stuck`: 28 passed. The
workspace run is in the handoff of the round that ran it.

Round 1, as recorded then:

`cargo test --locked -p autobahn-server --lib --test memory_schema --test
stuck`: 140, 14 and 15 passed.

`cargo test --locked --workspace --no-fail-fast` ran at a load average of
100 to 165. It found two failures of this branch's own: the count in
`event_summary::tests::every_recorded_kind_has_its_summary`, and the
rollback list in `memory_schema.rs`, which lacked its migration. Both are
fixed, and the run above passed after the fixes. Every other autobahn-server
test passed.

The run also failed tests in crates this branch does not change, and those
failures were not compared with main:

- autobahn-client `tests/dispatch.rs`: three sandboxed `gc_*` tests. A
  different pair failed in an earlier run.
- autobahn-client `tests/supervisor.rs`: 2 of 319.
- autobahn-client `tests/sandbox_run.rs`:
  `exit_status_and_signals_pass_through`, which passed when run alone.
- researcher `tests/write.rs`:
  `a_serve_that_never_answers_fails_the_write_after_retry_for`, a wall-clock
  budget ("took 2.68s"), which failed when run alone as well.

## Left to do

- Detectors 3 (inert lead session), 4 (a listed session whose process is
  gone) and 5 (a stale operator notice) in the client's leads loop, with
  their self-heals, as `docs/stuck-scan.md` "Left for the client"
  describes. Not started; follow-up tasks are to be filed by the lead.
- Show the findings in the web UI, and move them to the attention feed
  once its blocked-on-person or blocked-on-machine kind exists.
