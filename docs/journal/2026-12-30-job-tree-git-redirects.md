---
status: shipped
opened: 2026-12-30
updated: 2026-12-30
task: AB-2546
branch: task/ab-2546
prs: []
---
# No outside git follows a job tree's rewritten `.git`: S9 recovery, branch cleanup, complete

## Goal

The AB-2518 review (`docs/journal/2026-12-26-sandboxed-dispatch-linux.md`)
found three git commands that the supervisor or `complete` ran outside any
sandbox in a tree a worker can write:

- S9 recovery ran `git rev-parse --git-path index.lock` in the job's tree
  and removed the file it named (`finishing_args`,
  `crates/autobahn-client/src/supervisor.rs`).
- Branch cleanup ran `git update-ref --no-deref HEAD` there
  (`forget_group_branch`, same file).
- `complete` ran `git status` in another job's worktree
  (`remove_clean_worktree`, `crates/autobahn-client/src/complete.rs`).

With a `.git` file the worker rewrote to name another repository, the worst
case was removing a file named `index.lock`, or detaching HEAD, in a
repository the user can write. The task is to run them sandboxed or replace
them with file operations that cannot follow the redirect.

## What landed

`crates/autobahn-client/src/git.rs` unless named otherwise:

- `job_tree_git_dir` finds a job tree's git directory by reading files, not
  by git. It accepts two layouts and refuses anything else: a job's own
  clone (`.git` a directory, not a symlink, with no `commondir`, which
  would point git at another repository), and a linked worktree of the
  shared repository (`.git` a regular file, opened with `O_NOFOLLOW`, whose
  `gitdir:` line resolves to a directory directly in
  `<common dir>/worktrees` whose own `gitdir` file names this `.git` back).
- S9 recovery (`finishing_args`) removes `<git dir>/index.lock` from that
  directory and runs no git in the tree. When the check refuses, it removes
  nothing and records the warning "recovery did not look for a leftover
  index.lock: ...".
- Branch cleanup calls `detach_job_head`: the same check, then
  `Repo::open_job_tree_for`, which runs the open's own two git commands
  (`rev-parse --show-toplevel`, the `core.sshCommand` read) and every later
  one under the job's sandbox when it has one. A refusal keeps the local
  branch, with the existing "the local branch ... is kept" warning.
- `complete` (`registered_job_tree` in `complete.rs`) runs git in a job
  worktree only once the check passes, for the status read and for the
  detached-HEAD read (`rev-parse HEAD`, a fourth site of the same kind). A
  job's own clone is refused at once. Before this change `complete` ran
  `status` in it, and then `git worktree remove` failed on it anyway.
- The `in_finishing_git` test hook (debug builds only) still asks git where
  `index.lock` goes: it stands in for the dead owner's git, which ran
  wherever the tree's `.git` pointed.

## Decisions

- File checks, not the sandbox, for S9 and `complete`. Reason: in
  `complete` the job may be gone, and with it `spec.json` and the ruleset
  that `sandbox-run` reads. A tree `git worktree list` names is a linked
  worktree, and a sandboxed job's tree is an own clone, never one of them.
  For S9, a path printed by git under the sandbox is still a path the
  supervisor then removes outside it. Finding the directory from files
  that only `git worktree add` and the shared repository write leaves the
  worker nothing to redirect.
- Branch cleanup uses both the check and the sandbox. It is the one site
  that has to run git: `update-ref` writes the reflog and takes the ref's
  lock. Reason for both: an unsandboxed job's linked worktree has no
  sandbox to run under, and an own clone's config is the worker's on Linux
  (Landlock cannot re-deny it, see
  `docs/journal/2026-12-26-bundle-push-linux.md`).
- A symlink named `index.lock` is removed too. `remove_file` unlinks the
  link and not its target, and git treats a link as a held lock.
- No check that the linked worktree's registration is the job's own. The
  check takes any directory in `<common>/worktrees` whose `gitdir` names
  this tree back. Reason: only `git worktree` and the shared repository's
  writers make those entries. A worker that can write the shared
  repository is unsandboxed and can run git there itself.

## Measured

On this Linux machine, git 2.47.3:

- `cargo test -p autobahn-client --lib git::tests`: 3 passed, among them
  the new `the_job_tree_git_dir_is_the_registered_one_or_none` and
  `the_detach_moves_only_the_registered_worktrees_head`. Control: with the
  check in `detach_job_head` removed, the second failed with `Ok(true)`
  (the decoy clone's HEAD was detached).
- `cargo test -p autobahn-client --test complete`: 22 passed, with the new
  `a_job_worktree_whose_git_file_was_redirected_runs_no_git`. Control:
  with `complete.rs` from 005ace5c it failed. The warning read "was kept:
  it has uncommitted changes", the decoy's status.
- `cargo test -p autobahn-client --test supervisor` with the new
  `recovery_removes_no_index_lock_a_redirected_git_file_names` and
  `recovery_kills_the_dead_owners_git_in_flight`: 2 passed. Control: with
  `supervisor.rs` from 005ace5c the new test failed, with the warning
  "recovery removed a leftover <tmp>/decoy/.git/index.lock".

## Ruled out

- Running S9's `rev-parse` under `GitSandbox` and removing the printed
  path. Reason: the path comes from worker-written state and is removed
  outside the sandbox. Reopen if the removal itself moves into the sandbox.
- Writing HEAD directly for the detach. Reason: git's `update-ref` takes
  the lock and writes the reflog, and it runs under the sandbox for the
  tree that has one. Reopen if `sandbox-run` cannot run at job end.

## Left to do

- Other unsandboxed git in job trees, outside this task's three sites and
  not changed here: `Repo::open_job_tree`'s own `rev-parse --show-toplevel`
  and `core.sshCommand` read at every caller that adds the sandbox
  afterwards with `for_job`; the progress check's `HEAD` read
  (`progress.rs`) and the job's `HEAD` read at recovery (`supervisor.rs`,
  `Repo::open_job_tree(worktree).await.ok()?.head()`); `push_target` at
  spawn; `gc.rs`'s toplevel check. All of them run hooks-off with
  `JOB_TREE_CONFIG`. Moving the callers that have a sandbox to
  `open_job_tree_for` is mechanical.
- macOS: the changed sites are `finishing_args`, `forget_group_branch` (via
  `git::detach_job_head`) and `complete.rs`'s `registered_job_tree`. They
  run on macOS by construction and were not run there.
