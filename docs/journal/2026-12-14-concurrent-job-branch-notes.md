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
  call, writes `<record>.removed` with the time before it unlinks the record.
  `removed_since` skips a branch with a marker from during the job.
- Markers older than seven days are deleted when the next record is removed.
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

- A job whose last snapshot falls between another cleanup's `git branch -D`
  and its marker reports that removal on the informational line. Writing the
  marker before `branch -D` at the cleanup call sites would close the gap.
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
