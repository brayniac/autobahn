---
status: shipped
opened: 2026-12-14
updated: 2026-12-14
task: AB-193
branch: task/ab-193
prs: []
commits: [213a0fd]
---
# Job warnings named another concurrent job's branch

Status: shipped.

## Goal

When two dispatched jobs ran in one repository at the same time, each job's
finish warnings named the other's branch. Seen on 2026-12-13 (AB-193 task
body):

- AB-191's job: "Branch upstreams set during the job that match another
  autobahn job's record (check if you did not expect another dispatch):
  task/ab-140 -> origin refs/heads/task/ab-140".
- AB-81's job: the same line for task/ab-190.
- AB-190's job: "Job-branch upstreams removed during the job that matched
  another autobahn job's record: task/ab-81 (origin refs/heads/task/ab-81)".
- Earlier pi-local jobs on AB-82 and AB-190: the same kind for task/ab-39 and
  task/ab-82.

No worker caused these. The entries came from the other supervisor's
`add_job_worktree`, and the removals from another job's finish or `complete`.
The lines appeared on most overlapping jobs, so a lead could not use them to
spot a worker that rewired another job's branch.

## What landed

In `crates/autobahn-client/src/shared_state.rs` and `supervisor.rs`:

- `mark_job_branch_upstreams_set` adds `set <millis>` to the job-branch record.
  `add_job_worktree` calls it immediately before and after the two `git config`
  writes. `record_only_since` skips a branch stamped no earlier than the
  millisecond the job's first snapshot began.
- `forget_job_branch`, which the job cleanup, `complete` and the sweep all
  call, wrote `<record>.removed` with the time before it unlinks the record.
  `removed_since` skips a branch with a marker from during the job. AB-560
  moved the write to `delete_job_branch`, the helper that runs `git branch -D`,
  so a cleanup that deletes nothing leaves no marker and the running job sees
  the removal it came from.
- Markers older than seven days are deleted when the next marker is written.
- The two warning texts end "and that no dispatch set" and "and that no job's
  cleanup removed".

213a0fd (the AB-197 attempt) added the stamp, the first call to it and the two
repository tests. The commit after it added the second call, the removal
marker, and the docs and tests for both.

## Decisions

- The writer marks its own change. A record by itself does not say whether the
  entries were written during this job.
- Silence requires a mark from during the job. A stamp or marker from an
  earlier job says nothing about a later change.
- A removal is silent only with a marker. A missing record is not enough,
  because a worker can delete the record along with the branch.
- A worker can forge a stamp or a marker, and design.md says so. The effect is
  limited to the two informational lines: a changed value or a partial removal
  is still "config: changed". A worker runs as the same user as the
  supervisor, so a check on the file contents would not stop it.

## Ruled out

- Silencing a removal because the record file is gone (213a0fd). A worker that
  ran `git branch -D` and deleted the record got no line, where earlier
  versions gave the informational one. Reopen if the marker proves unworkable.
- Silencing every entry that has a record. A record alone carries no time, so a
  worker setting a kept job's upstream again would not be reported.
- Exempting records whose supervisor lock is live (considered in the job
  supervisors design, `docs/design.md`). Clients with other state directories
  hold locks this supervisor cannot see. Reopen if all clients of a repository
  are required to share a state directory.
- A set difference of note texts between two snapshots (the second AB-193
  attempt, 3b5d9bd, not merged). A note has no job id, so a note that recurred in a
  second dispatch was dropped.

## Left to do

- A dispatch or cleanup by a client without this change leaves no mark, and
  newer jobs report it.
- `commits` lacks the commit that carries this entry, and `prs` is empty. Fill
  both when the pull request opens.

## Verification

On macOS, with the `GIT_CONFIG_*` variables unset.

- `two_jobs_in_one_repository_do_not_report_each_others_branch` and
  `a_worker_that_rewires_another_jobs_branch_is_still_reported`
  (`crates/autobahn-client/tests/dispatch.rs`) cover the two acceptance
  criteria. The first makes the overlap happen: each worker waits for a change
  made by the other job.
- `cargo fmt --all -- --check` and
  `cargo clippy --workspace --all-targets -- -D warnings` pass, and
  `cargo test --workspace` reports 1108 passed, 0 failed.
- Each of these mutations made at least one test fail: `>=` to `>` for the
  stamp; `<` to `<=` for the marker; no second record read; no marker written;
  no marker pruning; a missing record silencing a removal; no stamp before the
  config writes; no stamp after them.

---
status: waiting for review
opened: 2026-12-14
updated: 2026-12-14
task: AB-560
branch: task/ab-560
prs: [166]
commits: [3e63525]
---
# The removal marker was written for a delete that deleted nothing

Status: in progress.

## Goal

The informational line "Job-branch upstreams removed during the job that
matched another autobahn job's record and that no job's cleanup removed" named
branches no autobahn had removed, and went quiet about the removals that did
happen (AB-556). Two defects in what AB-193 landed:

- `forget_job_branch` wrote `<record>.removed` whenever the record was there,
  whatever had become of the branch. `remove_worktree_parts` ran `git branch -D`
  only if the branch existed, so a cleanup of a branch a worker had already
  deleted removed nothing and still wrote the marker. A job running through the
  whole of it read that marker and reported nothing.
- `complete`, the finish cleanup and the sweep deleted the branch first and
  wrote the marker only later, when the record was removed. A job whose last
  snapshot fell in that window saw the entries gone and no marker.

## What landed

In `crates/autobahn-client/src/shared_state.rs`:

- `delete_job_branch(repo, branch)` is now the way autobahn deletes a job
  branch. It returns when the branch is not there, so it removes nothing and
  leaves no marker; otherwise it writes `<record>.removed`, runs
  `git branch --quiet -D`, and removes the marker again when that fails.
  `write_removal_marker` and `remove_removal_marker` are its private helpers.
- `forget_job_branch` only removes the record. It is called on paths that
  delete no branch at all, which is where the false markers came from.
- `dispatch::remove_worktree_parts` and `complete` call `delete_job_branch`
  instead of their own `show-ref` and `git branch -D`. So the branch delete and
  its marker are one call, from the sweep, a job's own finish cleanup, the
  failed-start cleanup and `complete`.

`docs/design.md`: the removal-marker bullet describes the new order and says
what a process that dies between the two leaves; the exception AB-193 wrote for
a cleanup that writes a marker for an already-gone branch is gone.

## Decisions

- A failed `git branch -D` clears its marker. The branch, its config and its
  record are all still there, so a marker left behind would keep a later
  removal of them, by a worker, off a job that is running.
- A process that dies between the marker and the delete needs no cleanup of the
  marker it left: a job that starts later ignores it, because it predates that
  job's first snapshot, and a job already running keeps its entries, since
  nothing was removed.
- `delete_job_branch` checks the branch with `git show-ref --verify --quiet
  refs/heads/<b>`, the check `remove_worktree_parts` used. `supervisor.rs` has
  its own `branch_exists` for a path; it is left alone.

## Notes for next time

- `on_next_open` in `shared_state.rs` runs after any open of the record
  directory on that thread. That is how
  `the_removal_marker_precedes_the_branch_delete` looks at the repository at the
  moment the marker goes in: it runs `git show-ref` from the hook.
- The lib tests run about 300 at a time on one machine, and the `bounded` helper
  gives a test 10 s. `a_fifo_at_info_exclude_does_not_block` takes 7.5 s on its
  own and fails on a loaded machine. Rerun it before believing the failure.
- `a_large_stdin_prompt_does_not_block_dispatch` (dispatch) and
  `a_test_returning_before_its_upload_leaves_no_supervisor`,
  `recovery_stops_an_idle_worker` (supervisor) fail on this machine at
  d6d64871 with no change at all. Each waits on a worker process, for 10 s or
  30 s. Do not read them as a regression.

## Verification

On macOS, with the `GIT_CONFIG_*` variables unset.

- `a_cleanup_that_deletes_no_branch_leaves_no_marker` is the acceptance case: a
  worker deletes another job's branch, that job's own sweep then removes its
  kept worktree and its record, and a job running through all of it reports the
  removal. It failed on the code before this change, which reported nothing.
  `the_removal_marker_precedes_the_branch_delete`,
  `a_failed_branch_delete_leaves_no_marker` and
  `removal_markers_are_written_and_pruned` cover the order, the rollback and who
  writes a marker.
- Each of these mutations made a test fail: no `branch_exists` check in
  `delete_job_branch`; the marker written after `git branch -D`; the marker left
  in place when the delete fails; and the whole of the old shape, with
  `forget_job_branch` writing the marker and `remove_worktree_parts` running its
  own `git branch -D`.
- `cargo fmt --all -- --check` and
  `cargo clippy --workspace --all-targets -- -D warnings` pass.
- `cargo test --workspace --no-fail-fast` reported 1170 passed and the three
  failures named under "Notes for next time", which fail the same way without
  this change. No repository test was added: the branch delete and its marker
  are visible in the git dir, which `crates/autobahn-client/tests/dispatch.rs`
  reads, but the case needs a worker to delete a branch by hand mid-job and a
  sweep to run at a chosen moment, and the unit tests set both up directly.
