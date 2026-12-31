---
status: shipped
opened: 2026-12-31
updated: 2026-12-31
task: AB-4705
branch: task/ab-4705
prs: []
---
# Dispatch checks that the handoff's commit was pushed to its repository

## Goal

`choose_base` in `crates/autobahn-client/src/dispatch.rs` fetched from the
remote of the handoff's repository but did not check that the handoff's
commit was on it. A handoff naming the project's repository and a commit
pushed only to another repository dispatched, and the job would then push
the other repository's history to the project's, which breaks the rule that
work is pushed only to a repository someone named (AB-192). Found by the
review of AB-188 ([handoff from another
repository](2026-12-30-handoff-from-another-repository.md)), whose fix tells
people to record a corrected handoff by hand.

## Findings

- `git fetch <remote> <sha>` cannot show the remote has the commit. Tried
  with git 2.47.3 against a local bare repository: a fetch of a commit that
  exists only in the local repository succeeds, because git skips the
  request for an object it already has. The commit is always local in the
  case at hand.
- Before this change, a handoff whose `code.branch` was deleted on the
  remote failed dispatch at the fetch: `git fetch <remote>
  +refs/heads/<b>:...` exits 128 with `couldn't find remote ref`. So the
  first legitimate case below did not work at all.
- The legitimate cases and what this checkout can see of each:
  - Branch deleted on the remote after a squash merge, from another
    checkout: the remote-tracking ref stays here (a fetch without prune
    keeps it), so it shows the commit was pushed.
  - The same, deleted from this checkout (as `complete` does with
    `git push --delete`): git deletes the remote-tracking ref and its
    reflog with it, so nothing here shows the commit was pushed.
  - Force-pushed branch fetched here before: the reflog of the
    remote-tracking ref keeps the old commit. Not fetched here before:
    nothing shows it.
  - A sandboxed job: `choose_base` runs before the sandbox exists, in the
    dispatcher's checkout, so nothing differs.
  - A `no_push` job pushes nothing, so the rule is not at stake, and its
    repository need not be a clone of the handoff's.

## Decisions

- `Repo::pushed_to` (`crates/autobahn-client/src/git.rs`) fetches the
  handoff's branch (a failure is no error), then the whole remote with
  `--no-prune`, then looks at the remote-tracking refs, then at the reflog
  of the branch's remote-tracking ref. Any of them containing the commit
  counts as pushed.
- Refuse only what no legitimate case produces: a commit not in the
  checkout after the fetch, or one whose history shares no commit with any
  branch of the remote, when the remote has branches. The error names the
  handoff, the commit and the repository, and says to push the commit to a
  branch of the repository or to record a corrected handoff
  (`handoff_fix`).
- Warn, not refuse, for a commit whose history meets the remote's branches
  (or a remote with no branches). A branch squash-merged and deleted from
  this checkout, or force-pushed before this checkout fetched it, leaves the
  same state as a commit pushed only to a fork of the repository, and the
  task asks for a warning when a legitimate case cannot be told apart. The
  warning names the handoff, the commit, the repository and how many of its
  commits are on no branch, and its fix starts with `cancel_job` (the job's
  id, or the group's for a group), as AB-188's does.
  Reopen if: a source is found that tells a deleted or force-pushed branch
  from a fork here, such as a record of what earlier jobs pushed.
- Skip the check for a `no_push` job (the dispatch's `JobOptions::no_push`
  reaches `choose_base`). An attempt group gets the check when it is made
  (`groups.rs`); `group_base` reuses the commit chosen then.

## Ruled out

- Fetching by commit id as evidence: see Findings. Reopen if: a cheap way
  to ask the remote without the local object is found (a fetch into an
  empty repository costs a clone's worth of traffic).
- Matching a squash merge by patch id of the branch's combined diff against
  the default branch's commits. Not tried: it misses a squash with a
  conflict resolution or a handoff commit older than the merged head, and
  would turn those legitimate cases into refusals.

## What shipped

Commit 73c7b55 on `task/ab-4705`: `Repo::pushed_to` and `HandoffCommit` in
`crates/autobahn-client/src/git.rs`, the check and the `Base::unpushed` note
in `choose_base` and `prepare` (`dispatch.rs`), the group's warning in
`groups.rs`, and the rule in `docs/design.md` under the AB-192 remote
rules.

Tests in `crates/autobahn-client/tests/dispatch.rs`:

- `a_handoff_commit_pushed_only_to_another_repository_is_refused`: an
  orphan commit pushed only to another bare repository, then a commit in no
  repository; both refused naming the handoff, the commit and the
  repository, the worker does not run, nothing is pushed, the task is
  `ready`; the correction then dispatches.
- `a_handoff_commit_on_no_branch_of_its_repository_gets_a_warning`: a local
  commit on top of main; the job runs, with one warning naming all three
  and `cancel_job` with the job's id.
- `a_handoff_on_a_branch_deleted_after_a_squash_merge_dispatches`: no
  warning while the remote-tracking ref is here; the warning once the
  branch is deleted from this checkout.
- `a_handoff_on_a_force_pushed_branch_dispatches`: no warning, by the
  reflog.
- `a_no_push_job_is_not_refused_for_an_unpushed_handoff_commit`.
- `a_sandboxed_job_gets_the_handoff_commit_check`: ran here with
  `AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN=1`.
- `groups::a_group_from_an_unpushed_handoff_commit`
  (`tests/supervisor/groups.rs`, commit 6c30f9d): the refusal with no group
  file and no job, and the warning with `cancel_job` and the group's id.

Mutations, each made alone, with the tests above run after it:

- The check undone (every result accepted): the refusal, warning, squash,
  sandbox and group tests fail.
- The `no_push` arm dropped: the `no_push` test fails.
- `--prune` for `--no-prune`: the squash and sandbox tests fail.
- The reflog lookup skipped: the force-push test fails.
- The branch fetch's error propagated, as before: the squash and sandbox
  tests fail.
- The group's warning dropped (`groups.rs`): the group test fails.
