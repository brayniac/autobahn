---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-5865
branch: task/ab-5865
prs: []
---
# Job-tree git checks: the registered git directory, and `complete`'s clean check

## Goal

Finish what `docs/journal/2026-12-31-job-tree-git-checks-rest.md`
(AB-4850) left for jobs whose worker runs without a sandbox:
`git::job_tree_git_dir` should cover what git follows from a linked
worktree's registered git directory (`<common>/worktrees/<name>`), and
the two places that entry's "Left to do" named, `complete`'s
`git worktree remove` and `submodule_stat::may_hold_changes`, should use
the check or have a recorded reason not to.

## What landed

`crates/autobahn-client/src` unless named otherwise:

- `git::check_registered_dir`, called by `job_tree_git_dir` for a linked
  worktree once the `gitdir` back-reference matches. It requires
  `<gd>/commondir` to be a regular file naming the shared repository's
  common directory, read and resolved as git reads it, and refuses any
  symlink, hard link (a regular file with more than one link), FIFO or
  device in the registered directory. A `HEAD` symlink whose text is a
  branch's full name passes (`is_branch_link`), and so does a Unix
  socket. Names ending in `.lock` are not checked, and `modules` is
  checked itself but not walked. An entry that is gone when the walk reads
  it is skipped. The walk stops with a refusal after 100,000 entries. In a
  repository with the reftable format, it also covers a
  `reftable/tables.list` with a `/` in a line, which git joins to that
  directory. Every caller of `job_tree_git_dir` for a linked worktree gets
  it: `open_job_tree_of` (finish, side branch, diff, `HEAD` reads, push
  check), gc's `open_worktree`, `complete`'s `registered_job_tree`,
  `detach_job_head` and `remove_leftover_index_lock`.
- `complete` (`remove_clean_worktree` in `complete.rs`): the status in
  the checked directories is the clean check, and `git worktree remove`
  runs with `--force`, so git no longer runs a status of its own in the
  tree. That status started from the tree's `.git` with none of the
  checked directories and none of `JOB_TREE_CONFIG`. A clean tree with a
  submodule checked out is still kept, as git kept it without `--force`:
  `checked_out_submodule` applies git's rule (a `modules` directory in
  the registered directory, or a gitlink in the index whose directory
  has a `.git`). With `--force`, git would remove that submodule's git
  directory along with the tree. It runs before the status, so that the
  status is the last step before the removal. The warning is "... was
  kept: ... which removing the worktree would remove". One `--force` still
  keeps a locked worktree.
- `Repo::gitlinks` returns paths with git's own bytes, not text. A
  submodule at a path that is not UTF-8 is then found by
  `checked_out_submodule` and by `gc::changed_submodules`.
- `Repo::job_tree_dirs` returns a checked tree's directories.

## Decisions

- One check in `job_tree_git_dir` rather than one per site. Reason: all the
  sites that run git in an unsandboxed job's tree already go through it,
  and pinning `GIT_COMMON_DIR` alone does not stop git from reading
  `commondir` (see Measured). Reopen if a site opens a linked job tree
  some other way.
- Links in the registered directory are refused outright, not resolved
  and checked, except `HEAD` as the next item says. Reason: `git
  worktree add` makes no other link there, and git writes through them (see
  Measured). A hard-linked copy of the repository (`cp -al`) made while a
  job runs gives the files there a second link, so the job's tree is
  refused until the copy is gone; this limit is accepted, since a hard
  link does not say where its other name is. Reopen if a git version or a
  supported setup puts other links there.
- A `HEAD` symlink is accepted when its text is `refs/heads/` and a name
  that `git check-ref-format` allows. Reason: with
  `core.preferSymlinkRefs`, `git worktree add` and `git switch` make
  `HEAD` such a link, and git takes its text as the branch's name without
  following it. git does follow a link whose text is not a valid name
  (see Measured), so any other text is refused.
- A Unix socket is accepted. Reason: git's fsmonitor daemon (macOS, and
  Linux from git 2.55) keeps `fsmonitor--daemon.ipc` there, and job-tree
  git does not connect to it: every command in a job's tree goes through
  `run_output` with `JOB_TREE_CONFIG`, whose `core.fsmonitor=false` is
  also in the environment of the git a status starts in a submodule.
  `complete`'s `git worktree remove --force` runs in the shared repository
  without that config, and does not read the tree's index, so it asks no
  fsmonitor (see Measured). Reopen if a site runs git in a job's tree
  without `JOB_TREE_CONFIG`.
- `.lock` names are skipped. Reason: git takes a lock with `O_EXCL`, so a
  lock that is already there, of any kind, holds git off and is not
  written through. S9 recovery removes a leftover `index.lock` without
  following it (AB-2546), and refusing the tree there would stop that
  recovery.
- `modules` is not walked. Reason: git reaches a submodule's git
  directory only through the submodule's `.git` file in the work tree,
  which the worker writes in any case, and a submodule's objects can be
  many. Reopen if a job-tree git command reads `modules` directly.
- The shared repository's own files are not checked. Reason: as AB-2546
  decided, a worker that can write the shared repository runs unsandboxed
  and can run git there itself. Reopen if unsandboxed workers lose write
  access to the shared repository.
- `complete` uses `--force` and checks submodules itself, rather than
  keeping git's clean check. Reason: that check is a second status, run
  without the checked directories, the hooks-off setting or the job-tree
  config. The first status already decides whether the tree is clean. What
  remains: a file that a process still running in the tree writes after
  that status is deleted with the tree. git's own second status, which ran
  later, used to shorten that time.
- `submodule_stat::may_hold_changes` is left as it is. Reason: its one
  caller, `gc::changed_submodules`, runs only for a job whose spec has a
  sandbox (`gc::unpushed_work`), so it never runs for an unsandboxed
  worker's tree, which is the scope here. What it does there: it reads
  files (the submodule's `.git`, index, `HEAD`, loose refs,
  `packed-refs`), opened non-blocking and size-capped, and runs one
  `git diff-index --cached --quiet --no-ext-diff --no-textconv` in a
  scratch bare repository of its own. That command gets
  `GIT_INDEX_FILE`, the submodule's objects as an alternate, and
  `GIT_OPTIONAL_LOCKS=0`. It reads the scratch repository's config, not
  the submodule's, runs no hook, and writes nothing outside the scratch
  directory, so no checked directory is needed. Reopen if it gets a
  caller for an unsandboxed tree, or starts writing to the submodule's
  index.

## Measured

On this Linux machine, git 2.47.3, by hand first, in a shared
repository with a linked worktree and a second repository, with git run
with `GIT_DIR`, `GIT_COMMON_DIR` and `GIT_WORK_TREE` set to the checked
directories:

- `commondir` naming the second repository: `--git-common-dir` printed
  the shared repository, but `HEAD`'s branch was read in the second
  repository. A commit there created that branch in the second
  repository, together with its reflog.
- `index` a symlink to the second repository's index: status showed that
  index, and `add` and `commit` rewrote it.
- `logs` or `logs/HEAD` a symlink, or `logs/HEAD` a hard link, to the
  second repository's reflog: the commit appended to it.
- `HEAD` a symlink to the second repository's `HEAD`: git refused the
  directory ("not a git repository").
- `HEAD` a symlink with the text `refs/heads/<branch>`, as `git switch`
  made it with `core.preferSymlinkRefs`: git read and committed to that
  branch of the shared repository, also with a file at that path in the
  registered directory, which it did not read. Detaching replaced the link
  with a file.
- `HEAD` a symlink with the text `refs/heads/../` and a path up to the
  second repository's branch: git followed it and read that branch's
  commit; a commit failed ("could not parse HEAD").
- `git worktree remove --force` under `strace`, with a socket in the
  registered directory and `core.fsmonitor` naming a program in the shared
  config: it opened no index, connected to no socket and started no
  program, and it removed the socket with the directory.

Tests, each failing on the code before this change:

- `git::tests::the_registered_git_dir_reaches_no_other_repository` (lib)
  makes each of the five changes above to a tree that passed the check.
  It shows that git with those checked directories reaches the second
  repository, then asserts that `job_tree_git_dir` refuses the tree. It
  also covers a missing `commondir`, a `commondir` with an absolute path
  to the right directory (accepted) and a symlinked `index.lock`
  (accepted).
- `tests/complete.rs`:
  `the_clean_check_runs_no_fsmonitor_of_the_registered_directory` (an
  fsmonitor named in the registered directory's `config.worktree` is not
  started, and the clean tree is removed) and
  `a_registered_directory_naming_another_repository_is_kept` (the tree
  is kept with "does not name", and the other repository's fsmonitor is
  not started).
- `git::tests`, for what passes and what does not:
  `the_registered_git_dir_may_hold_a_socket_and_no_fifo`,
  `a_symlinked_head_passes_only_as_a_branch_name`,
  `the_walk_skips_what_is_gone_and_stops_at_its_cap` and
  `a_reftable_worktree_names_only_its_own_tables` (skipped on a git before
  2.45, which cannot make such a repository).
- Submodules: in `tests/complete.rs`,
  `a_nested_repository_at_a_path_that_is_not_utf8_is_kept` and
  `a_deinitialised_submodules_repository_is_kept`; in `gc::tests`,
  `a_changed_submodule_at_a_path_that_is_not_utf8_counts`.

Tests of the layouts that must still pass:
`git::tests::a_worktree_with_a_submodule_passes_the_check`,
`the_job_tree_git_dir_is_the_registered_one_or_none` (an ordinary
worktree and a sandboxed own clone), and
`a_clean_job_worktree_with_a_submodule_is_kept` in `tests/complete.rs`.

Runs of the first version, under a machine load of about 100 to 190:

- `cargo test --locked -p autobahn-client --lib -- git::tests`: 9 passed.
  With the `check_registered_dir` call commented out, the new test failed
  with "the check accepted ["commondir", "index symlink", "logs symlink",
  "reflog symlink", "reflog hard link"]", after each case had reached the
  second repository.
- `cargo test --locked -p autobahn-client --test complete`: 29 passed.
  With `--force` dropped from `remove_clean_worktree`, the fsmonitor test
  failed ("complete started the fsmonitor"). With the check call also
  commented out, the `commondir` test failed ("complete started the other
  repository's fsmonitor").
- rack-ci ran the full suite on 0bdfb806 and passed.

Runs after the review's fixes:

- `cargo test --locked -p autobahn-client --lib -- git::tests gc::tests`:
  17 passed. `--test complete`: 31 passed.
- `gc_counts_a_change_inside_a_submodule_of_a_sandboxed_job`
  (`tests/dispatch.rs`) and
  `gc_keeps_a_worktree_with_a_change_inside_a_submodule`
  (`tests/supervisor.rs`): passed.
- A temporary test, not committed: a job whose worker bound a socket named
  `fsmonitor--daemon.ipc` in the registered directory finished as
  succeeded.
- With each fix undone, its test failed: the socket, the `HEAD` link (never
  accepted, accepted with any text, and accepted under another name), the
  FIFO, an entry gone before its `lstat` and a directory gone before it is
  listed, the registered directory itself gone, the entry cap, the
  `tables.list` check, `gitlinks` decoding paths as text (both the
  `complete` and the gc test), and the `modules` test of
  `checked_out_submodule`.

## Left to do

- macOS: the check runs there by construction and was not run there.
