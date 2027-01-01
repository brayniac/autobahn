---
status: shipped
opened: 2026-12-31
updated: 2027-01-01
task: AB-5484
branch: task/ab-5484
prs: []
---

# researcher: one task per paper and project across profiles

Follow-up of `2026-12-31-researcher-profile-noise.md` (AB-5353). That entry
recorded 77 exact duplicate pairs in the `AB` research inbox over three triage
passes, from `researcher` and `autobahn` flagging the same paper. AB-5395 was
closed as a duplicate of this task, and its scope is in the acceptance here.

## Problem

`posted` is keyed by `(paper_id, profile)` (`crates/researcher/src/db.rs`,
`FEEDBACK_SCHEMA`), so each profile that flags a paper created its own task,
even when two profiles post to the same project.

## Decision

Before `create_task` for `(paper, P)` into project `K`, `post::create`
(`crates/researcher/src/post.rs`) looks for a holder:

1. `project_holders`: another profile's `posted` row of kind `flag` for the
   paper with a `task_ref` in `K`, oldest `posted_at` first. A row is in `K`
   when its ref's key is `K`, or when its profile posts to `K` in the plan
   (`in_project`). A row whose task `match feedback` recorded with
   `source = 'missing'` is left out.
2. If no recorded holder takes the link: `unrecorded_holders`, other
   profiles' `flag` rows of the paper with a NULL `task_ref` whose profile
   posts to `K`, oldest first. Each one's task is searched for with `find`,
   as for any lost ref; a task found is recorded for that pair
   (`posted.set_task_ref`) and then holds P. This covers a first profile
   whose `create_task` succeeded but whose response was lost, and a run that
   stopped halfway. They are searched also when every recorded holder's task
   is gone and not yet recorded `missing` (test
   `a_gone_holder_does_not_hide_a_lost_create`).
3. If none is found, P is on its first attempt (`Action::Create`), and one
   of those rows was tried less than `RETRY_AFTER` (30 minutes) ago, its
   `create_task` may have timed out at the client and still commit on the
   server (`crates/researcher/docs/design-realtime.md`, "The 30-minute wait
   is there because"). P creates nothing: its row stays kind `flag` with a
   NULL `task_ref`, `Created::Waiting` is counted in `PostReport::waiting`
   and logged, and `null_refs` picks the row up as a retry 30 minutes later,
   which searches again and may create (tests
   `a_create_that_commits_late_is_waited_for`,
   `a_wait_for_a_create_that_never_commits_gives_one_task`). The wait is for
   P's first attempt only, so a row that never settles cannot block it for
   ever. A pair that waits has not completed, so it does not reset the count
   of consecutive unreachable pairs that ends a run (`run_post`): with two
   profiles per paper, creates that fail and searches that answer would
   otherwise never stop it (test
   `a_pair_that_waits_does_not_reset_the_unreachable_count`).

For the holder found, `create` adds a progress note naming P (`link_note`).
A holder whose note gets `not found` in a project the actor can see is passed
over and the next one is tried; in a project the actor cannot see, the pair
fails and nothing is created (test
`a_holder_not_found_in_a_hidden_project_fails_the_pair`). Then P's row,
already inserted with a NULL `task_ref`, becomes kind `link:<holder profile>`
(`posted.link`, a new write op in `crates/researcher/src/write.rs`) with P's
verdict and prompt hash. With no holder, P's task is created as before;
`posted.prepare` now also sets the row's kind to `flag`.

If P's verdict is strong, the holder's `posted.verdict` is weak and the holder
task has no feedback, the link row is written weak and the task is raised
through `raise`. A raise that fails leaves the link row weak, so the candidate
query's raise branch, which reads the holder's ref for a link row
(`coalesce(x.task_ref, h.task_ref)` in `CANDIDATES`), retries it. A raise
marks both rows strong. `PostReport::linked` counts every link, also when its
raise fails; that failure is counted in `raise_failed`, and an already-high or
missing task at the link in `already_high` and `missing`. `--dry-run` counts a
pair in `would_link`, not `would_create`, when it has a recorded holder or an
earlier pair of the dry run would create a task for the same paper and
project, or search for one and create it if not found; in `would_wait` when
an unrecorded holder is under 30 minutes old (the real run waits, or links if
its search finds the task); and otherwise in `would_create`.

A recovery candidate whose row another pair's link recorded earlier in the
same run is skipped (`run_post` reads the row again), so the stale candidate
list does not create a second task over it.

- Chosen: keep `task_ref` unique and record the link in `posted.kind`. The
  unique indexes `posted_task` and `feedback_task` and `task_ref_holder` stay
  as they are, so there is no schema bump and no migration.
- The second profile is named by a progress note, not by adding the label
  `research-<profile>`. `update_task`'s `labels` replaces the whole list
  (`crates/autobahn-server/src/mcp.rs`, "Replaces all of the task's labels"),
  and for a held actor a label change makes the task proposed again and is
  refused on a done or canceled task (the `update_task` description there).
  `answer` reads as the reason only a `progress` note by the actor that
  accepted or declined (`post::answer`); the posting actor is held and cannot
  accept, so its note is never the reason. A note sent again after a failed
  link write repeats on the task.

## What happens to the holder's task

- Declined, canceled or done: it keeps the paper. A second profile links to
  it and no task is created; a stronger verdict does not raise an answered
  task (test `an_answered_holder_takes_the_link_and_is_not_raised`).
- Gone (`not found` on the note, or recorded `missing` by `match feedback`):
  it does not hold the paper. At the link the second profile creates its own
  task; a link row whose holder is later recorded `missing` is taken by
  `null_refs` as a row with a NULL `task_ref`, searched for, and given a task
  of its own (test `a_missing_holder_does_not_swallow_the_flag`).
- Moved to another project by a lead: the stored ref is compared, so the old
  ref's key still matches and the holder is found.

## Answers for both profiles: not recorded

A lead's answer is recorded once, for the holder's pair. The linked pair gets
no `feedback` row, so it gets no hand label from `answered_labels`. Why not:

- The task's question names the holder's profile when two profiles post to
  the project (`PostPlan::names_profile`, `task_body`), so the answer is about
  that profile's problems. Copying it to the linked profile would label it
  with an answer to another question.
- `feedback_task` allows one row per `task_ref`; a second row would need a
  NULL `task_ref`, which is what a web-form answer looks like
  (`crates/researcher/src/db.rs`, `FEEDBACK_SCHEMA` comment).

Reopen if the shared task's question names every profile that flagged it, so
one answer is a label for each.

## Ruled out

- Migrating `posted_task` and `feedback_task` off global `task_ref`
  uniqueness: a schema bump, a table rebuild on a large database, and a
  per-pair reading of every `task_ref` join in `api.rs`, `papers.rs` and
  `portal.rs`. Reopen if a profile needs its own feedback row for a shared
  task.
- A separate link table: a join in the candidate query for what one column
  already says.
- Deferring the second profile while the holder's row has a NULL `task_ref`,
  without a bound: a row that is never settled would block it for ever. The
  search settles most cases in the same call, and the wait in step 3 is
  bounded to P's first attempt.

## Limits

- A link row has a NULL `task_ref`, so the portal and API lists that join on
  `task_ref IS NOT NULL` (`crates/researcher/src/api.rs`) do not show the
  linked pair as having a task.
- Links are not made for papers both profiles already posted before this
  change; those pairs keep two tasks.
- A profile moved in the plan from project `X` to `K` keeps its old rows with
  `X` refs. Since a row counts as in `K` when its profile posts to `K`, a
  second profile flagging such a paper into `K` links to the old task in `X`.
  The log line says that task "stands for it", not that it is in `K`, and
  the README says so.
- A create that commits on the server more than 30 minutes after its
  client gave up is not waited for, and gives a second task if the second
  profile's retry creates first. The wait covers only the pair's first
  attempt: if the first profile's retry also times out and commits after the
  second profile's retry, there are two tasks.
- A search also sets a row's `posted_at`, so a row that is only searched for
  (a retry whose pair is no longer a flag) makes another profile's new flag
  wait 30 minutes too, however old its last `create_task` is. `--dry-run`
  writes no such time and counts that flag in `would_create`.
- A renamed or merged key is matched only through the holder profile's
  project in the plan. A holder profile that is no longer in the plan, with a
  ref under a new key, is not found, and a second task is made.
- `find` for the holder's lost ref is a `search_tasks` call per unrecorded
  holder, once per run per such pair.

## Verification

- `cargo test --locked -p researcher --no-fail-fast` on Linux: every test
  binary passed except two wall-clock tests on a machine loaded by other
  jobs: `tests/autobahn.rs` `a_run_past_its_deadline_starts_no_pair_and_exits_0`
  (its 500 ms deadline passed before the first pair's `posted.prepare`) and
  `tests/write.rs` `a_serve_that_never_answers_fails_the_write_after_retry_for`
  (took 2.9 s). Run again on a quieter machine, `--test autobahn` passed
  twice (107 passed, 1 ignored) and the `write` test passed. `--test
  autobahn` on `origin/main` passed too (95 passed).
- `--lib`: 248 passed, including `a_linked_pair_is_raised_on_its_holders_task`
  (holder by key, by a renamed key through the plan, and not in another
  project) and `a_link_note_is_not_the_reason_of_an_answer`.
- New or changed tests in `tests/autobahn.rs`:
  `two_profiles_flagging_one_paper_into_one_project_share_a_task`,
  `a_stronger_second_profile_raises_the_existing_task_when_it_links`,
  `two_profiles_flagging_one_paper_into_different_projects_get_two_tasks`,
  `a_lost_create_response_of_the_first_profile_gives_one_task`,
  `a_run_stopped_halfway_gives_one_task`,
  `a_failed_raise_at_the_link_is_counted_and_retried`,
  `a_raise_at_the_link_counts_already_high_and_missing`,
  `an_answered_holder_takes_the_link_and_is_not_raised`,
  `a_missing_holder_does_not_swallow_the_flag`,
  `three_profiles_get_one_task_and_link_to_the_oldest`,
  `a_dry_run_counts_a_link_apart_from_a_create`,
  `a_renamed_project_key_gives_one_task`, and
  `recovery_does_not_take_another_pairs_task` (rewritten: the pair whose
  create never ran now links, and the other pair's stale recovery does
  nothing). In `tests/write.rs`: `posted_link_is_written_through_serve`.
- Round 3 (a machine at load ~110): `--test autobahn` 114 passed, 2 failed
  before the last fix. `failures_of_one_paper_or_project_skip_only_their_pairs`
  now expects the third profile to wait (`failed` 5, `waiting` 1 in its first
  run); `no_prepare_is_attempted_after_the_deadline` missed its 500 ms
  deadline under load and passed alone. New tests:
  `a_gone_holder_does_not_hide_a_lost_create`,
  `a_create_that_commits_late_is_waited_for`,
  `a_wait_for_a_create_that_never_commits_gives_one_task`,
  `two_strong_flags_link_without_a_raise`,
  `a_link_raises_its_holder_among_three_profiles`,
  `a_holder_of_a_profile_left_out_of_the_plan_is_matched_by_its_key`,
  `a_holder_not_found_in_a_hidden_project_fails_the_pair`,
  `a_lost_weak_create_found_by_a_strong_flag_is_raised`,
  `the_second_of_two_unrecorded_holders_takes_the_link`; the dry-run test
  now has two new flags of one paper and checks the real run agrees.
- Round 3, final: `cargo test --locked -p researcher --no-fail-fast` passed
  every binary (`--lib` 254, `--test autobahn` 116 and 1 ignored) but
  `tests/write.rs` `a_serve_that_never_answers_fails_the_write_after_retry_for`,
  a wall-clock test, which passed run alone.
- With the dry run's key set, the search of unrecorded holders after the
  recorded ones, and the wait all undone in one build, the dry-run, gone
  holder and both wait tests failed.
- Review fixes after round 3: `cargo test --locked -p researcher --lib --test
  autobahn` passed (`--lib` 254, `--test autobahn` 121 and 1 ignored). Each
  new test failed with its rule undone alone:
  `a_pair_that_waits_does_not_reset_the_unreachable_count` (a waiting pair
  resets the count),
  `a_first_attempt_does_not_wait_for_an_old_unrecorded_row` (every unrecorded
  row counts as young),
  `a_dry_run_counts_a_flag_behind_a_due_retry_as_a_link` (the retry's key is
  forgotten),
  `a_dry_run_counts_a_flag_behind_a_search_only_row_as_a_create` (the key of
  a row that is only searched for is kept) and
  `a_gone_holder_does_not_hide_the_next_recorded_one` (a gone holder ends the
  recorded search).
