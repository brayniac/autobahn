---
status: shipped
opened: 2026-12-15
updated: 2026-12-15
task: AB-560
branch: task/ab-560
prs: [166]
---
# Job-branch removal markers: write only on `branch -D`, before and after

Status: shipped. Follow-up to [Job warnings named another concurrent job's branch](2026-12-14-concurrent-job-branch-notes.md) (AB-193, shipped in `v0.1.27`).

## Goal

In `v0.1.27`, the informational warning `Job-branch upstreams removed during the
job that matched another autobahn job's record and that no job's cleanup
removed:` had two gaps:

1. `shared_state::forget_job_branch` wrote `<record>.removed` whenever the
   record file existed, even when the branch was already gone and no
   `git branch -D` ran. A worker in job A that deleted another kept job's
   branch by hand then went unreported if a later cleanup (such as `gc::sweep`)
   cleaned up that kept job before A ended.
2. The marker was written after `git branch -D` (when the record was removed),
   so an overlapping job whose last snapshot fell between `git branch -D` and
   the marker write reported autobahn's own cleanup on that line.

Neither gap affected `config: changed`.

## What landed

- `crates/autobahn-client/src/git.rs`: extracted `run_output` and `git_failed`
  from `run`, and added `Repo::ref_exists`, which treats exit 0 from
  `git show-ref --verify --quiet` as `Ok(true)`, exit 1 as `Ok(false)`, and
  any other exit status or failure as `Err`.
- `crates/autobahn-client/src/shared_state.rs`:
  - `delete_job_branch(repo, branch)` is the single path autobahn uses to
    delete a job branch. It returns `Ok(())` without writing a marker when
    `branch_exists` returns `Ok(false)`, and returns `Err` when `show-ref`
    fails with anything other than exit 1.
  - Otherwise it writes `<record>.removed` before `git branch --quiet -D`
    (requiring the record file to exist, and pruning markers older than seven
    days) and writes `<record>.removed` again after `git branch -D` succeeds
    (without re-checking the record, so a concurrent cleanup calling
    `forget_job_branch` cannot suppress the post-delete timestamp update).
  - If `git branch -D` fails, the marker is removed only when `branch_exists`
    confirms the branch still exists (`Ok(true)`); if the branch is already
    gone, another cleanup's marker stays.
  - `forget_job_branch` only removes the record file and writes no marker.
- `crates/autobahn-client/src/dispatch.rs` (`remove_worktree_parts`,
  `remove_worktree`), `crates/autobahn-client/src/complete.rs` (`cleanup`) and
  `crates/autobahn-client/src/supervisor.rs` (`forget_group_branch`, added by
  AB-537 in #174) call `shared_state::delete_job_branch`.
- `docs/design.md`: updated the removal-marker specification to cover the
  pre- and post-delete writes, conditional rollback, process death between
  marker and delete, and removed the AB-193 exception sentence for cleanups of
  already-gone branches.
- `CHANGELOG.md`: restored the released `0.1.27` AB-193 entry as shipped and
  added the AB-560 fix under `## Unreleased`.

## Decisions

- **Write the marker both before and after `git branch -D`.** Writing only
  after left a window for an overlapping job's last snapshot; writing only
  before left a window for a job whose first snapshot fell between the first
  marker and `branch -D` (settled by the lead on 2026-12-15). This mirrors
  `mark_job_branch_upstreams_set`, which stamps before and after the config
  writes.
- **Unconditional post-delete marker update when `marked` is true.** Because
  the pre-delete check already confirmed the record existed and this call ran
  `git branch -D` to completion, skipping the record check on the second write
  keeps a racing cleanup that runs `forget_job_branch` immediately after the
  delete from preventing the timestamp refresh.
- **Conditional rollback on `branch -D` failure.** Removing the marker only
  when `branch_exists` returns `Ok(true)` ensures a failed delete against a
  still-present branch (for example, checked out in a worktree) does not leave
  a stale marker, while a delete that loses a race to another cleanup does not
  delete the winner's valid marker.
- **Process crash between first marker and `branch -D`.** No extra cleanup is
  needed: the branch, its config and its record remain in place, and jobs that
  start later ignore the marker because it predates their first snapshot
  (`docs/design.md`).
- **Propagate non-1 `git show-ref` errors.** Treating any `show-ref` failure as
  "branch missing" could cause `complete` to report a still-existing branch as
  deleted and drop its record.

## Review findings

Review of the first attempt (`3e63525` / `e29ac41`) raised six items addressed
here:

1. Rollback in `delete_job_branch` unconditionally removed the marker on
   `branch -D` error, wiping a winning cleanup's valid marker on a race. Fixed
   by checking `matches!(branch_exists(repo, branch).await, Ok(true))`.
2. Missing post-delete marker write for a job whose first snapshot fell between
   the first marker and `branch -D`. Added.
3. `branch_exists` mapped every `show-ref` error to `false`. Replaced with
   `Repo::ref_exists` distinguishing exit 1 from other failures.
4. Missing integration tests through the real `gc::sweep` (reproducing problem
   1) and `complete`. Added
   `a_gc_sweep_after_a_worker_deletes_a_kept_branch_still_reports_it`
   (`crates/autobahn-client/tests/supervisor.rs`) and
   `complete_writes_a_removal_marker_for_a_deleted_job_branch`
   (`crates/autobahn-client/tests/complete.rs`), plus unit tests for the
   post-delete write, racing rollback, and `show-ref` error handling.
5. `CHANGELOG.md` had described the fixed snapshot window backwards (first
   instead of last) and attributed the false marker to the worker's deletion
   rather than the later cleanup; also `0.1.27` shipped on `main` in the
   meantime, so AB-560 belongs under `## Unreleased`.
6. The first version appended AB-560 onto AB-193's shipped journal file with
   an invalid status (`waiting for review`). Restored AB-193's file and opened
   this entry with an index row in `docs/journal/README.md`.

## Ruled out

- **Writing the marker only before `git branch -D`** (`3e63525`). Leaves a
  window where a job whose first snapshot falls between the marker write and
  `git branch -D` sees the branch present before and gone after with a marker
  predating its snapshot. Reopen only if `Snapshot` comparison semantics
  change so pre-snapshot markers are matched differently.

## Left to do

- Fill `prs` and `commits` when the pull request opens and lands.

## Verification

On macOS with `GIT_CONFIG_*` unset:

- `cargo fmt --all -- --check`: pass (exit 0).
- `cargo clippy --locked --workspace --all-targets -- -D warnings`: pass (exit 0).
- `cargo test -p autobahn-client --lib`: 298 passed, 0 failed, 1 ignored (34.07 s).
- `cargo test -p autobahn-client --test complete`: 9 passed, 0 failed (3.07 s),
  including `complete_writes_a_removal_marker_for_a_deleted_job_branch`.
- `cargo test -p autobahn-client --test supervisor a_gc_sweep_after_a_worker_deletes_a_kept_branch_still_reports_it -- --exact`:
  1 passed, 0 failed (6.61 s).
- `cargo test -p autobahn-client --test dispatch two_jobs_in_one_repository_do_not_report_each_others_branch -- --exact`
  and `a_worker_that_rewires_another_jobs_branch_is_still_reported`: both passed
  (5.97 s and 6.99 s).
- Mutation checks (each applied individually, seen red, and restored):
  - Writing a marker unconditionally inside `forget_job_branch` (AB-193
    behaviour) failed
    `a_gc_sweep_after_a_worker_deletes_a_kept_branch_still_reports_it`
    (`expected informational line naming task/web-1, got: []`).
  - Removing the pre-delete marker write failed
    `the_removal_marker_precedes_the_branch_delete` (`Some(false)` vs
    `Some(true)`).
  - Removing the post-delete marker write failed
    `the_removal_marker_is_updated_after_the_branch_delete` (`None` vs
    `Some(true)`).
  - Removing rollback on failed `branch -D` failed
    `a_failed_branch_delete_leaves_no_marker`.
  - Removing the `branch_exists` guard on rollback failed
    `a_branch_delete_that_fails_after_another_cleanup_leaves_the_marker`.
  - Swallowing non-1 `show-ref` errors in `branch_exists` failed
    `delete_job_branch_errors_when_show_ref_fails`.
  - Bypassing `delete_job_branch` in `complete::cleanup` failed
    `complete_writes_a_removal_marker_for_a_deleted_job_branch` (`NotFound`).
