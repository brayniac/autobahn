---
status: shipped
opened: 2026-12-30
updated: 2026-12-30
task: AB-2546
branch: task/ab-2546
prs: []
---
# Job-tree git checks the tree's `.git`: S9 recovery, branch cleanup, complete, gc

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

A review of the first version (c976d11, 00fb317) found that git, run with
`-C <tree>` after the check, resolved the tree's `.git` a second time and
could reach another repository the check never saw. It also found gc
running git with no sandbox in sandboxed jobs' own clones, whose config can
name a program git starts. Both are fixed here (8577b46).

## What landed

`crates/autobahn-client/src/git.rs` unless named otherwise:

- `job_tree_git_dir` reads files, not git, and returns the work tree, git
  directory and common directory it checked (`JobTreeDirs`). It refuses a
  worktree path that is itself a symlink. Directories above it may be
  symlinks, since only the final path is canonicalized through its parent.
  It accepts two layouts and refuses anything else:
  - a job's own clone (`.git` a directory, not a symlink, with no
    `commondir`), only when the caller says the job has a sandbox;
  - a linked worktree of the shared repository: `.git` is a regular file,
    opened with `O_NOFOLLOW`, read as git reads it (only trailing newlines
    and carriage returns stripped; a file over 4096 bytes or with another
    line refused). Its `gitdir:` path resolves to a directory directly in
    `<common dir>/worktrees` whose own `gitdir` file names this `.git`
    back.
- `Repo::open_checked_job_tree` runs every git command with `GIT_DIR`,
  `GIT_WORK_TREE` and, for a linked worktree, `GIT_COMMON_DIR` set to the
  checked directories. git then does not read the tree's `.git`, a
  `commondir` file or `core.worktree` again. The commands run hooks-off with
  `JOB_TREE_CONFIG`, as `open_job_tree` runs them, and under the job's
  sandbox when it has one. That includes the open's own `core.sshCommand`
  read.
- Every git command in a job tree (`job_tree` in `RunOpts`) runs with
  `GIT_NO_LAZY_FETCH=1`, so a promisor remote that a clone's config names
  is not asked for a missing object.
- S9 recovery calls `remove_leftover_index_lock`: the check, then
  `<git dir>/index.lock` removed without following a symlink, with no git.
  When the check refuses, nothing is removed and the job gets the warning
  "recovery did not look for a leftover index.lock: ...".
- Branch cleanup calls `detach_job_head`: the check, then `update-ref` in
  `open_checked_job_tree`, under the job's sandbox when it has one. A
  refusal keeps the local branch, with the existing "the local branch ...
  is kept" warning.
- `complete` (`registered_job_tree` in `complete.rs`) runs its status read
  and the detached-HEAD read (`rev-parse HEAD`) only in a checked linked
  worktree, through `open_checked_job_tree`. A job's own clone is refused
  at once.
- gc (`open_worktree` in `crates/autobahn-client/src/gc.rs`), for a job
  whose spec has a sandbox, requires an own clone and runs each command
  through `open_checked_job_tree` under that sandbox: status for the cargo
  cache directories, `check-ignore`, `ls-files`, the rule-5 status and
  `rev-list`, and `confirm_on_remote`'s `rev-parse`. `clean_scratch` and
  `cache_dirs_warning` take the job's sandbox. The job end and the sweep
  pass it.
- What gc does when it cannot sandbox: an own clone with no sandbox given
  (its `spec.json` is gone) runs no git. Its work is unknown, so the tree
  is kept, and its build output is not searched. If the sandbox directory
  or its ruleset is gone, `sandbox-run` fails, and so does each command.
  The result is the same: the tree is kept and the cache cleaning is
  skipped.
- The `in_finishing_git` test hook (debug builds only) still asks git where
  `index.lock` goes: it stands in for the dead owner's git, which ran
  wherever the tree's `.git` pointed.

## Decisions

- File checks, not the sandbox, for S9 and `complete`. Reason: in
  `complete` the job may be gone, and with it `spec.json` and the ruleset
  that `sandbox-run` reads. A tree `git worktree list` names is a linked
  worktree, and a sandboxed job's tree is an own clone, never one of them.
  For S9, a path printed by git under the sandbox is still a path the
  supervisor then removes outside it.
- git runs with the checked directories set, not with `-C <tree>` after
  the check. Reason: the review showed git reads `.git`, the `gitdir`
  path and `core.worktree` differently from a check that reads them first,
  in four ways, each made only inside the job directory.
- Branch cleanup uses both the check and the sandbox. It is the one site
  that has to run git: `update-ref` writes the reflog and takes the ref's
  lock. An own clone's config is the worker's on Linux (Landlock cannot
  re-deny it, see `docs/journal/2026-12-26-bundle-push-linux.md`).
- An own clone is accepted only for a job whose spec has a sandbox.
  Reason: an unsandboxed job's tree is a linked worktree, so a `.git`
  directory there is one the worker made.
- A symlink named `index.lock` is removed too. `remove_file` unlinks the
  link and not its target, and git treats a link as a held lock.
- No check that the linked worktree's registration is the job's own. The
  check takes any directory in `<common>/worktrees` whose `gitdir` names
  this tree back. Reason: only `git worktree` and the shared repository's
  writers make those entries. A worker that can write the shared
  repository is unsandboxed and can run git there itself.
- gc keeps a tree it cannot run sandboxed git in, rather than running git
  in it unsandboxed. The previous behaviour for an own clone with no spec
  (status outside a profile) is gone. Reason: its config is the worker's.

## Measured

On this Linux machine, git 2.47.3:

- `cargo test -p autobahn-client --lib git::tests`: 6 passed. Each of the
  four rewrites in `REWRITES` (`.git` a directory whose config sets
  `core.worktree`; a `gitdir:` path with a trailing space; a second line;
  the worktree path a symlink to the decoy) makes plain `git rev-parse
  HEAD` in the tree print the decoy's HEAD, which the test asserts. Each is
  then refused by `detach_job_head` and `remove_leftover_index_lock`, and
  the decoy's HEAD and `index.lock` are left as they were.
  `job_tree_git_starts_no_promisor_upload_pack`: plain `git rev-list` of a
  missing object ran the configured upload-pack; job-tree git did not.
- `cargo test -p autobahn-client --test complete`: 25 passed, with the
  trailing-space and second-line rewrites and the detached-HEAD read. With
  the HEAD read reverted to `Repo::open_job_tree`, the last failed: the
  warning named the decoy's HEAD ("has commits that are not in the default
  branch").
- `cargo test -p autobahn-client --test supervisor recovery_`: the four S9
  tests (plain redirect, trailing space, second line, symlinked worktree)
  passed, and so did `recovery_kills_the_dead_owners_git_in_flight`.
- `cargo test -p autobahn-client --test dispatch gc_`: 4 passed, among them
  `gc_runs_no_filter_of_a_sandboxed_clone_outside_its_sandbox`. The test
  asserts that the worker could not write the marker's directory, and that
  plain `git status` in the clone runs the filter. With the sandbox in
  `open_worktree` dropped, the test failed at the job end ("the job's end
  ran the clone's filter").

## Ruled out

- Running S9's `rev-parse` under `GitSandbox` and removing the printed
  path. Reason: the path comes from worker-written state and is removed
  outside the sandbox. Reopen if the removal itself moves into the sandbox.
- Writing HEAD directly for the detach. Reason: git's `update-ref` takes
  the lock and writes the reflog, and it runs under the sandbox for the
  tree that has one. Reopen if `sandbox-run` cannot run at job end.
- Running git with `-C <tree>` after the check and trusting it to resolve
  the same directory. Reason: it reads `.git` and `core.worktree` again;
  see Decisions.

## Left to do

- Other git commands in job trees do not have this check yet; tracked in
  AB-4850.
- macOS: the changed sites are `finishing_args` (via
  `git::remove_leftover_index_lock`), `forget_group_branch` (via
  `git::detach_job_head`), `complete.rs`'s `registered_job_tree`, and gc's
  `open_worktree` with its callers `clean_scratch`, `cache_dirs_warning`,
  `unpushed_work` and `confirm_on_remote`. They run on macOS by
  construction and were not run there.
