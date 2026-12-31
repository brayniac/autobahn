---
status: open
opened: 2026-12-31
updated: 2026-12-31
task: AB-4850
branch: task/ab-4850
prs: []
---
# Job-tree git checks the tree's `.git`: finish, side branch, diff, HEAD reads, push check, gc

## Goal

Continue `docs/journal/2026-12-30-job-tree-git-redirects.md` (AB-2546),
whose "Left to do" named the other git commands in job trees. Its review
ran an unsandboxed worker that pointed its tree's `.git` at another clone
on the job's branch: the supervisor's finish committed
`wip(...): worker output` to that clone's branch, and the job failed only
because the remote's URL differed. The task is to check the tree, or run
under the job's sandbox, at every git command in a job tree after the
worker started, and to say what happens to the worker's work on a
refusal.

## What landed

`crates/autobahn-client/src` unless named otherwise:

- `git::open_job_tree_of(worktree, repo_root, sandbox)`: the shared
  repository's common directory from `repo_root`, `job_tree_git_dir`
  (an own clone only with a sandbox), then `Repo::open_checked_job_tree`
  under the sandbox. The open's own `core.sshCommand` read runs there
  too, where `Repo::open_job_tree` ran `rev-parse --show-toplevel` and the
  read outside any sandbox and with no check.
- Callers: `dispatch::finish` (the finish commit, and the `no_push`
  status), `supervisor::push_side_branch`, `dispatch::worktree_diff`,
  `supervisor::worktree_head` (recovery), `progress::Probe` through
  `checked_tree`, and `supervisor::check_pushed` without a bundle (its
  `ls-remote` is a network command and runs outside the sandbox, in the
  checked tree). `finish`, `worktree_diff` and `check_pushed` take
  `repo_root`.
- A refusal at finish is a `FinishFail::BeforePush` error with the context
  "nothing was committed or pushed; the worker's files are kept in
  <worktree>". The job fails, so step 6 of the finish keeps the worktree,
  and the fallback handoff ("The worker's output could not be pushed: ...")
  carries the error. At the side branch, the same words are in the job's
  "side branch push refused" warning. `worktree_diff` returns no diff.
- gc's `open_worktree` for a job with no sandbox: the common directory from
  the tree's `.git` (`git::linked_worktree_common_dir`, the `gitdir:`
  target's `worktrees/` parent), then the same check and pinned open, with
  submodule changes hidden as before (`Repo::without_submodule_changes`).
- `GIT_OPTIONAL_LOCKS=0` for every job-tree git command (`run_output` in
  `git.rs`), and `--no-optional-locks` named in `complete`'s status and
  `worktree remove` (`complete.rs`).
- `gc::build_output_unsearched`: the job end (`job_end_cleanup`) adds a
  warning when git cannot run in a kept tree, so its build output was not
  searched.

## Decisions

- A refusal fails the job and keeps the worktree, rather than copying the
  files elsewhere or committing them in a fresh tree. Reason: a failed
  job's worktree is already kept for the retention, the handoff names it
  and the machine, and the error says nothing was committed. Reopen if
  kept worktrees stop being kept for failed jobs.
- The shared repository comes from `spec.repo_root`, which the worker
  cannot write, for every supervisor site. gc derives it from the tree's
  `.git` because a job directory can have no spec; the registration check
  still applies. Reason in `docs/design.md` ("Git outside the sandbox"):
  only the repository's writers make a registration, and a worker that can
  write it is unsandboxed.
- `GIT_NO_LAZY_FETCH=1` stays for every job, and its limit is documented
  in `docs/design.md`: a partial clone with a sparse checkout loses the
  attempt diff when the worker removed a file outside the cone. Reason: gc
  and `complete` run after the job, in trees whose config the worker could
  write. Reopen if that setup is reported in use.
- `GIT_OPTIONAL_LOCKS=0` for all job-tree git, not only `complete`'s
  status. Reason: the finish's and gc's status of an unsandboxed tree look
  into submodules in the same way. `add` and `commit` still take the
  index lock; only the opportunistic refresh is skipped.
- When a sandbox cannot start, the job end says so in the job's warnings;
  gc says nothing more before the retention ends. Reason: the job's record
  is where the user looks when a tree stays; a warning on every sweep
  would repeat it hourly.

## Measured

Outcome open: the test run is not recorded yet.

## Ruled out

- Reading `HEAD` for the progress check from files instead of git.
  Reason: refs can be packed or in reftable; git with the checked
  directories reads them as git does. Reopen if the sandboxed `HEAD` read
  is too slow for the check's interval.

## Left to do

- `push_target` and `add_job_clone` open the tree with
  `Repo::open_job_tree` before the worker starts; not part of this.
- macOS: the changed sites run there by construction and were not run
  there.
