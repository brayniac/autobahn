---
status: shipped
opened: 2026-12-07
updated: 2026-12-07
task: AB-92
branch: task/ab-92
prs: []
commits: [9c3fa13]
---
# Concurrent dispatches: write the job branch's record before the branch

Follows [2026-11-30-concurrent-dispatch-warnings](2026-11-30-concurrent-dispatch-warnings.md)
(AB-35).

## Goal

On 2026-12-03 three jobs dispatched together from one repository each ended
with "Shared repository state changed while the worker ran: config: changed"
or upstream lines about the other two (AB-92 task body). Nothing was wrong:
each job's supervisor sets and later removes its own
`branch.<job branch>.{remote,merge}` in the shared `.git/config`. The goal was
to stop those warnings without weakening the AB-35 check that an upstream
appearing on a branch that existed before the job is a change.

## Cause

`prepare` in `crates/autobahn-client/src/supervisor.rs` ran `git worktree add
-b <branch>` and only then `register_job_branch`, which writes the record file,
followed by the two `git config` calls. A concurrent job's snapshot taken
between the `worktree add` and the record write saw the new local branch with
no record. When the upstream appeared later, `changes_since` classed it as
planted on a preexisting branch and reported "config: changed". This was found
by reading the code; the 2026-12-03 runs were not reproduced.

Removal had the opposite problem. `removed_branches` required the record file
to be gone, but cleanup (`dispatch::remove_worktree_parts` then
`forget_job_branch`, in `supervisor.rs`'s `remove_job_worktree` and in
`gc.rs`) runs `git branch -D`, which deletes the branch and its config
section, before removing the record. A snapshot between the two saw the keys
gone and the record still present, and reported "config: changed".

## What landed

In 9c3fa13:

- `add_job_worktree` (`supervisor.rs`) writes the record, then runs `git
  worktree add -b`, then sets `remote` and `merge`. `prepare` calls it.
- `failed_start_cleanup` removes the record when no worktree exists, so a
  failed `worktree add` does not leave it behind. Changed after review (on
  the PR branch): it removes the record only when no local branch of that
  name exists, and `add_job_worktree` refuses before writing the record if
  the branch already exists. Two tasks whose handoffs name the same branch
  get the same local name (`dispatch.rs`, the `show-ref` check adds `-<id>`
  only for a branch that exists at dispatch), so the unconditional removal
  deleted a running job's record when a second job's start failed on its
  branch. Test `a_failed_start_on_another_jobs_branch_keeps_its_record`.
- `Snapshot::changes_since` (`shared_state.rs`) reports a new record-only key
  as a change only when its branch was a local branch with no record file in
  the earlier snapshot (`Snapshot::existed_unrecorded`).
  `record_only_since` lists the rest.
- `removed_branches` counts a recorded branch as removed when none of its
  keys remain and its local branch is gone. The record file may remain.

## Decisions

- Owner decision, 2026-12-07: keep the AB-35 protection and close the race,
  rather than drop the preexisting-branch check.

- A branch created between `add_job_worktree`'s check and its `worktree
  add` keeps the record the job wrote, so that branch is treated as a job
  branch until something removes the record. Removing it instead would
  delete another job's record in the two-jobs case. The window is a few git
  commands long.

## Ruled out

- Dropping the preexisting-branch check, the approach of 2e921f6. A worker
  could write a record for a user branch such as `feature-x`, set its
  upstream, and get only the informational line. Declined by the owner.
  Reopen if job branches can be created by something that cannot write the
  record first.
- Treating a removal with the local branch still present as informational.
  No cleanup path removes the config and keeps the branch, so that state is
  still "config: changed" (case b of
  `a_complete_removal_is_informational_and_a_partial_one_is_a_change`).

## Verification

Tests added or changed in 9c3fa13:

- `supervisor::tests::the_record_is_written_before_the_branch_and_removed_after_a_failed_add`
- `shared_state::tests::a_job_branch_created_with_its_record_is_informational`
- `shared_state::tests::another_jobs_upstream_set_and_removed_during_a_job_is_not_a_change`
  (also checks that `core.hooksPath` and `remote.origin.url` changes still warn)
- `a_complete_removal_is_informational_and_a_partial_one_is_a_change`, case d
  (config and branch removed, record kept) now informational.

Mutations, each run against `cargo test -p autobahn-client --lib --locked --
shared_state supervisor::tests::the_record`, each failing the named test:

- `register_job_branch` moved after `worktree add`: the supervisor test.
- `existed_unrecorded` reduced to `heads.contains`: `a_job_branch_created_with_its_record_is_informational`.
- `preexisting` dropped from `changes_since`: `a_record_for_a_branch_that_existed_is_a_change`.
- The `heads` condition dropped from `removed_branches`: `a_complete_removal_...`.
- The record-file condition put back in `removed_branches`: the two-jobs test and `a_complete_removal_...`.
- The `forget_job_branch` call removed from `failed_start_cleanup`: the supervisor test.
- The branch-exists guard on that call removed: `a_failed_start_on_another_jobs_branch_keeps_its_record`.
- The branch-exists check in `add_job_worktree` removed: the same test (its `mine` case).

`cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked
-- -D warnings` and `cargo test --workspace --all-targets --locked` passed on
9c3fa13 (2026-12-07, macOS, one run).

## Left to do

Nothing for AB-92.

## AB-142 follow-up

- `complete` now forgets the job-branch record of each local branch it deletes.
- `commit_all` refuses while `sequencer` exists, because picks remain; git
  removes it when the last pick is committed. Reopen if git ever leaves
  `sequencer` after a finished sequence.
- A stopped `git am` and a stopped `git rebase --apply` both use
  `rebase-apply`. They are told apart by `applying` versus `rebasing`, checked
  on git 2.54 only.
