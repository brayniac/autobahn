---
status: shipped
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
  `checked_tree`, and `supervisor::check_pushed` for an unsandboxed job.
  `finish` and `worktree_diff` take `repo_root`.
- `supervisor::check_pushed` takes the `Sup`. Its `ls-remote` is a network
  command, which runs outside the sandbox, so it never runs in a sandboxed
  job's own clone: with a bundle push in the supervisor's own repository,
  else in the shared repository (as gc's `lister`), and in the checked
  tree only for an unsandboxed job. A `no_push` job pushed nothing, so the
  check returns `NotMade` and runs no git. The other network commands
  were looked for with grep: the finish push runs from a sandboxed clone
  only on macOS, whose profile write-denies the clone's config and hooks
  (`Sup::bundle_push`); the clone setup's `fetch` runs before the worker
  starts.
- A refusal at finish is a `FinishFail::BeforePush` error with the context
  "nothing was committed or pushed; the worker's files are kept in
  <worktree>". The job fails, so step 6 of the finish keeps the worktree,
  and the fallback handoff ("The worker's output could not be pushed: ...")
  carries the error. At the side branch, the same words are in the job's
  "side branch push refused" warning. `worktree_diff` returns no diff.
- gc's `open_worktree` takes the job's spec. For a job with no sandbox the
  common directory comes from the spec's `repo_root`; for a tree with no
  spec, from the tree's `.git` (`git::linked_worktree_common_dir`, the
  `gitdir:` target's `worktrees/` parent), refused when it lies inside the
  job's own directory (the worktree's parent). Then the same check and
  pinned open, with submodule changes hidden as before
  (`Repo::without_submodule_changes`). The gc functions the supervisor
  calls (`clean_scratch`, `cache_dirs_warning`, `build_output_unsearched`
  and the three build-output searches) take the spec in place of the
  sandbox.
- gc's check of a sandboxed job's own clone (`unpushed_work`,
  `confirm_on_remote`): the clone's branches and tags count with `HEAD`,
  less those the shared repository holds under the same name at the same
  object (`own_clone_tips`; the clone setup copies the shared repository's
  tags in), and a `refs/stash` keeps the clone (`has_stash`). A loose ref
  that cannot be read keeps it too (`Repo::check_loose_refs`): `git
  for-each-ref` leaves such a ref out and exits 0. A linked
  worktree's branches and stash stay in the shared repository, so they
  are not counted there.
- `GIT_OPTIONAL_LOCKS=0` for every job-tree git command (`run_output` in
  `git.rs`), and `--no-optional-locks` named in `complete`'s status and
  `worktree remove` (`complete.rs`).
- `gc::check_work` asks the remote for a job whose spec has a sandbox when
  the local check finds only commits (no uncommitted path), as it already
  did for an attempt group's job. A push from the supervisor's own
  repository (`push_repo.rs`) does not move the clone's remote-tracking
  refs, so a pushed clone counted "1 commit(s) on no remote" and was kept
  past every retention: the new gc test failed so before this change.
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
  cannot write, for every supervisor site and for gc when the job's spec
  is there. Only gc of a directory whose spec is gone takes it from the
  tree's `.git`, refusing one inside the job's own directory; the
  registration check still applies. Reason: such a directory has nothing
  else to name the shared repository. Reopen if a job directory can lose
  its spec while its tree is still kept for an unsandboxed job.
- gc keeps an own clone that holds a branch, a tag or a stash on no remote,
  although the sandbox prompt says side branches and stashes go with the
  job. Reason: rule 5 of the cleanup in `docs/design.md` never removes work
  on no remote, and a worker that times out after `git stash` would
  otherwise lose its work with no message.
- Loose refs are checked by reading the files, not with git. Reason: on git
  2.47.3 `for-each-ref` is silent about a directory it cannot open, and
  `git refs verify` only warns and exits 0. Reopen if git gets a command
  that fails on both.
- Refs other than branches, tags and the stash (`refs/notes`,
  `refs/bisect`) are not counted in an own clone. Reason: a worker has no
  normal use for them; `docs/design.md` says so. Reopen if one does.
- A commit that only a reflog reaches is not counted as work in an own
  clone. Reason: a linked worktree's `HEAD` reflog also goes with
  `git worktree remove`, and git expires such entries itself. Written in
  `docs/design.md`. Reopen if a worker's flow leaves work only there.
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

On this Linux machine, git 2.47.3:

- `cargo test -p autobahn-client --test dispatch` for the new tests
  `a_tree_whose_git_names_another_clone_gets_no_finish_commit_there`,
  `the_job_end_removes_a_sandboxed_clones_build_output`,
  `gc_removes_a_pushed_sandboxed_clone_after_its_retention` and
  `the_sandboxed_detach_writes_no_reflog_outside_the_job`: passed. With
  the finish and the diff reverted to `Repo::open_job_tree`, the first
  failed: the job succeeded and pushed the commit it made through the
  other clone to the remote's task branch. The third failed before the
  `check_work` change, with "0 uncommitted path(s) and 1 commit(s) on no
  remote". With `job_end_cleanup`'s and
  `confirm_on_remote`'s sandbox both replaced by `None` (one run), the
  second failed with "the job end left the build output" and the third
  with "gc kept the pushed clone". Earlier runs with a 60 s job wait
  failed at the job-state assertion under a machine load of about 400;
  the new tests wait 300 s.
- `cargo test -p autobahn-client --test supervisor` for
  `sigterm_commits_no_side_branch_in_a_clone_the_trees_git_names`,
  `sigterm_stops_the_job_and_pushes_a_side_branch` and the four
  `recovery_removes_no_index_lock_*`: 6 passed.
- `cargo test -p autobahn-client --test complete`: 26 passed, with
  `a_submodule_naming_another_repository_keeps_its_index`. By hand: a
  submodule whose work tree held the decoy's file with a newer mtime had
  the decoy's index rewritten by `git status` in the superproject, and
  not by `git --no-optional-locks status`. Without a file in the
  submodule's work tree there was nothing to refresh, and neither
  rewrote it; the first version of the test asserted the opposite and
  failed.

- The review follow-up, under a machine load of about 100 to 140. New
  tests, each passing with the change and failing with its part undone
  (each mutation alone in its test; several were built together where
  they touch different tests):
  - `gc_keeps_a_sandboxed_clone_with_an_unpushed_branch_or_a_stash`
    (`tests/dispatch.rs`): with `has_stash` and `own_clone_tips` returning
    nothing, "gc removed a clone with an unpushed branch". With
    `Repo::check_loose_refs` returning Ok, "gc removed a clone with a
    truncated refs/heads/extra".
  - `gc_checks_a_linked_worktree_against_its_shared_repository`: with the
    spec ignored in `gc::open_worktree`, the first assertion failed; with
    the refusal of a repository inside the job's directory removed, the
    second failed ("bad object HEAD" in place of the refusal).
  - `recovery_of_a_sandboxed_no_push_job_lists_no_remote_from_its_clone`
    (Linux): with `check_pushed` back to `ls-remote` in the clone under
    `open_job_tree_of`, "recovery ran git's upload-pack from the clone's
    config". Its first version killed the supervisor while the worker
    ran; that recovery path reads no `HEAD` and runs no push check, so it
    passed with the mutation too, and the test now goes through a finish
    error.
  - `recovery_reads_no_head_through_a_clone_the_trees_git_names`
    (`tests/supervisor.rs`): with `worktree_head` on
    `Repo::open_job_tree`, the handoff named "The worker's last commit is"
    the other clone's commit. The same first version and fix as above.
  - `a_commit_in_a_clone_the_trees_git_names_is_not_progress`
    (`progress.rs`): with the probe on `Repo::open_job_tree`, "a commit in
    the clone counted".
  - `a_tree_whose_git_names_another_clone_gets_no_finish_commit_there` now
    asserts that the attempt has no diff and that the job's warnings say
    the build output was not searched. With `worktree_diff` on
    `Repo::open_job_tree`, the diff held `work.txt`, read through the
    other clone; the old assertion (no `DECOY-ONLY` line) had passed so,
    since the clone starts at the same commit. With the job end's
    `build_output_unsearched` warning removed, the warnings assertion
    failed.
- `extend_job_while_recovery_watches_moves_the_deadline` and
  `recovery_kills_a_dead_workers_leftover_group` failed once in a run of
  the `sigterm_` and `recovery_` supervisor tests, on 2 s waits, and
  passed alone.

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
- Two places start git in a job tree in a way the client does not pin:
  `complete`'s `git worktree remove` without `--force` runs git's own
  clean check in the tree, which looks into submodules (git sets the
  tree's own directories for it; only `--no-optional-locks` applies in
  the submodules), and `submodule_stat::may_hold_changes` runs
  `git diff-index` outside the sandbox against a submodule's index found
  from the tree's files, from a scratch repository with the `GIT_*`
  environment cleared. Each should be checked against what its caller
  must hold: no write outside the job, and no program the worker names.
