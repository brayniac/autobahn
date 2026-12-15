---
status: shipped
opened: 2026-08-02
updated: 2026-08-02
task: AB-197
branch: task/ab-197
prs: []
commits: []
---
# Two jobs in one repository, and neither names the other's branch

Status: shipped.

## Goal

A user reported that a job's `job finished` event said nothing was wrong while
the finish text described two changes: `branch.task/web-2.remote (fork)` was
set, and `branch.task/web-2.merge (refs/heads/task/web-2)` was removed. Another
job, WEB-2, was running in the same repository: its dispatch set those two
entries, and its cleanup removed them. Neither line is a change the worker
made, and the two are one fact seen from two snapshots.

The same report from the two sides: WEB-1's second snapshot read WEB-2's
entries as new, and WEB-2's second snapshot read WEB-1's cleanup as a removal.
So the fix had to be silent in both directions, and AB-193 owns the separate
question of why the event and the text are two different reads.

## What landed

- A job-branch record file gains a third line, `set <millisecond>`, written by
  a new `shared_state::mark_job_branch_upstreams_set`.
  `supervisor::add_job_worktree` calls it after `git worktree add -b` and
  before the two `git config` writes, so a record that carries a stamp
  describes entries that are there or are about to be, never ones already
  removed. `register_job_branch` still writes an unstamped record, because it
  runs before the branch exists.
- `Snapshot` records the millisecond `take` began, read before any I/O, and
  which record files were present at the last read (`records_at_end`).
- `record_only_since` skips a record-only entry whose branch's record was
  stamped at or after that millisecond: the dispatch that wrote it started
  during this job.
- `removed_since` drops a job branch whose record is gone from the final read.
  Only a job's own cleanup, `complete` or a sweep removes a record, and they
  take the branch and its config first and the record last, so a gone record
  says the other job's cleanup finished. A removal caught while the record is
  still there stays on the informational line.
- The two warning texts now say whose write they think they are: a removal of
  an already-cleaned-up branch is "cleanup that finished during this job", and
  a planted record is "one a worker or an older autobahn wrote".
- Two repository-level integration tests, five new `shared_state` unit tests,
  three rewritten ones, and a stamp assertion added to the supervisor's
  spawn-cleanup test. The older `overlapping_jobs_do_not_report_each_others_branch_config`
  now says in its doc comment why its filter on the word "config" never covered
  these warnings. `docs/design.md` (the shared-state section and the note
  superseding the one-per-supervisor paragraph), CHANGELOG.

## Decisions

- The stamp is the dispatch saying *I wrote these entries now*, rather than the
  record saying *this branch is a job's*. A record cannot carry the first
  meaning: `register_job_branch` writes it before the branch and the config,
  and `dispatch.rs`'s `remove_worktree_parts` deletes the branch and its config
  but keeps the record, so a kept job's record and a finished dispatch's
  leftover record are indistinguishable from a live one.
- The removal half is decided by the record being *gone*, not stamped. A
  stamp cannot help there: WEB-2's record carries a stamp throughout its job,
  so "stamped during my window" would say its removal was a supervisor's write
  rather than a worker's `git branch -D`. What separates the two is whether the
  record survived, which is the order cleanup writes in.
- An unstamped record exempts nothing beyond the informational line, as
  before: a record a worker wrote, or one an autobahn predating the stamp
  wrote, leaves its entries reported. The parser reads a third line as a stamp
  only when it says `set` and a number.
- The same-process memory map still wins over a record, so a worker cannot
  change the two values of a branch this process created. `classify_entry` is
  unchanged in that part.
- The suppression is per entry, not per `task/` prefix, and not per *any*
  change: `a_worker_that_rewires_another_jobs_branch_is_still_reported` keeps
  the case where a job's worker sends another job's branch elsewhere by hand.

## Ruled out

- Silencing a removal because the branch *has* a record, which is what the
  first attempt here did. It fixes WEB-2's side and it silences a worker that
  deletes a job branch and its config and leaves the record file, a change the
  job should see. The version shipped asks the opposite question, whether the
  record is *gone*, which only a finished cleanup answers: dropping that rule
  fails both
  `a_cleaned_up_job_is_silent_and_a_half_cleaned_one_is_informational` and the
  repository test's removal half (see Verification).
- Comparing the record's *values* to order the two jobs. WEB-1's own record
  exempts its own values for as long as it lives, and neither record says who
  wrote the config entry last; the branch name in the other job's warning is
  WEB-2's, which WEB-1 has no record of either way.
- Suppressing every `branch.*` change during a job, or everything under
  `task/`. Both silence a user's or a worker's hand-written upstream on a job
  branch, which is the whole point of the rule the design section states: a
  worker can write config, so no config fact is ever silenced.
- Making the report a diff against the previous report rather than against a
  spawn-time snapshot: the two snapshots are what `complete` compares, and the
  report would still need a rule for who wrote what in between.
- Waiting on AB-193 to make the event and the text agree. That fixes where a
  warning is read, not that this one was never a change.

## Verification

On macOS with git 2.54.0, `GIT_CONFIG_*` unset, `TMPDIR` the job's:

- `cargo test -p autobahn-client --lib` passes 274 tests, including the new
  `shared_state` cases
  `a_stamp_written_during_the_window_marks_the_branch_as_another_jobs_dispatch`,
  `another_processes_stamped_dispatch_is_silent`,
  `a_stamp_from_before_the_job_does_not_excuse_new_entries`,
  `a_stamp_does_not_excuse_a_value_the_dispatch_did_not_write`,
  `a_record_line_that_is_not_a_stamp_is_read_as_no_stamp`,
  `an_unstamped_record_is_the_informational_line_only`, the rewritten
  `a_cleaned_up_job_is_silent_and_a_half_cleaned_one_is_informational` and the
  stamp assertion added to
  `the_record_is_written_before_the_branch_and_removed_after_a_failed_add`.
- `cargo test -p autobahn-client --test dispatch -- two_jobs_in_one_repository
  a_worker_that_rewires` passes both tests, run three times in a row: the
  overlap is made certain by each worker waiting on the other job (the first
  on the other's `branch.task/web-2.*` entries appearing, the second on the
  first job's record file disappearing), so it is not a timing test.
- `cargo fmt --all -- --check` and
  `cargo clippy --workspace --all-targets -- -D warnings` pass with no
  output, and `cargo test --workspace` reports 1015 passed, 0 failed at the
  base 2f59df1. The branch was then rebased onto origin/main (eight commits,
  to 8d2f35c), and the same three commands there report 1104 passed, 0 failed.

Mutations, each with the test it breaks:

- `add_job_worktree` not calling `mark_job_branch_upstreams_set`:
  `two_jobs_in_one_repository_do_not_report_each_others_branch` fails on
  WEB-1's warning naming `task/web-2`, and
  `the_record_is_written_before_the_branch_and_removed_after_a_failed_add`
  fails on the record having no stamp.
- `written_by_its_dispatch` always false: the same repository test fails.
- Any stamp silencing whatever its millisecond:
  `a_stamp_from_before_the_job_does_not_excuse_new_entries` fails.
- Dropping the `records_at_end` rule from `removed_since`:
  `a_cleaned_up_job_is_silent_and_a_half_cleaned_one_is_informational` fails,
  and so does the repository test (WEB-2's half, the removal).
- `parse_record` reading any third line as a stamp:
  `a_record_line_that_is_not_a_stamp_is_read_as_no_stamp` fails.
- `written_by_its_dispatch` treating *any* record as the other job's:
  `a_worker_planted_record_is_reported_on_its_own_line` fails.

## Left to do

- A worker can write the `set` line itself, and then its own entries go
  unreported to the job that planted them. The stamp is not a defence against a
  worker — it is autobahn's dispatch saying what it wrote, and only
  `supervisor::add_job_worktree` says it. `docs/design.md` says so.
- Two dispatches in one repository still race in the same `.git/config`, and a
  record read twice around the config read can describe entries of which only
  one read saw the change. That window is older than this change (the record
  union has it) and no test covers it; a real fix is one read of both, or
  keeping a job's branch config out of the shared file altogether.
- A `--once` sweep or a concurrent `complete --all` that deletes a running
  job's kept branch mid-job still does it, and now adds nothing to that job's
  report. `complete`'s own removal of a kept job's branch and record is still
  reported (the removal half of
  `a_cleaned_up_job_is_silent_and_a_half_cleaned_one_is_informational`).
- The file is dated as the task brief dated the day; the work landed on
  2026-12-14, which is where its index row sits. `commits` is empty because
  the commit that lands this entry cannot cite itself: fill it, and `prs`,
  when the pull request opens.
